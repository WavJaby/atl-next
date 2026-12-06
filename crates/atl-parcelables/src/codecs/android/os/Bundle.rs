// SPDX-License-Identifier: MIT
//! android.os.Bundle: os/Bundle.java writeToParcel -> BaseBundle.writeToParcelInner (BaseBundle.java:1838-1882) / Bundle(Parcel) -> BaseBundle.readFromParcelInner (BaseBundle.java:1889-1945).
//! Wire: int32 length; 0 is the empty Bundle and nothing more. Else int32 magic (BUNDLE_MAGIC 'BNDL', or BUNDLE_MAGIC_NATIVE 'BNDN' when native code parcelled it, BaseBundle.java:60-61), `length` bytes of body (the ArrayMap of entries), int32 mHasIntent (writeBoolean: 0 or 1).
//! The body is kept as a sub-Parcel: BaseBundle.writeToParcelInner appends mParcelledData (`parcel.appendFrom(mParcelledData, 0, length)`), readFromParcelInner appends the range into a scratch parcel, so a body holds its binder and file descriptor objects
//! as AOSP's Bundles do (androidx puts a binder in broadcast extras). The codec copies the range with `append_from` (Parcel::appendFrom: bytes and object table entries, descriptors dup'd) and writes it back the same way: byte- and object-exact, never parsed.
//! Descriptors are not refused here. AOSP refuses them where it takes a Bundle from an app (`hasFileDescriptors()` in ActivityManagerService / BroadcastController: [`Bundle::has_file_descriptors`]); the services do the same at those call sites.
//! `entries` / `put_all` need the body as bytes and refuse (counted) a body with objects (Parcel::marshal, patches/aosp/frameworks/native/0003); `Bundle` has no `PartialEq`: a body with objects has no bytes to compare.

use std::sync::{Mutex, MutexGuard};

use binder::StatusCode;
use binder::binder_impl::Parcel;

use crate::parcel::*;
use crate::parts::*;

/// BaseBundle.BUNDLE_MAGIC and BUNDLE_MAGIC_NATIVE (BaseBundle.java:60-61): the reader takes either, the writer writes back the one it read.
pub const BUNDLE_MAGIC: i32 = 0x4C44_4E42;
const BUNDLE_MAGIC_NATIVE: i32 = 0x4C44_4E44;

/// android.os.Bundle as its parcelled form. `Default` is the empty Bundle: length 0 and nothing else.
#[derive(Debug, Clone, Default)]
pub struct Bundle {
    /// BUNDLE_MAGIC or BUNDLE_MAGIC_NATIVE; 0 when the body is empty.
    magic: i32,
    /// The map's bytes and object table, as read; data size a multiple of 4; size 0 = the empty Bundle.
    body: Body,
    /// mHasIntent. Java writes 0 or 1 only, so the codec refuses any other value.
    has_intent: bool,
}

/// A body Parcel behind a lock: a Parcel is `Send` but not `Sync` (its cursor is mutable state), and the generated AIDL stubs' async traits need every `&` argument to be `Sync`.
/// The codec only reads a body (`get_data_size`, `marshal`, `append_from` out of it); the lock serialises those. Notification keeps its whole parcelled range the same way.
#[derive(Debug, Default)]
pub(crate) struct Body(Mutex<Parcel>);

impl Body {
    pub(crate) fn new(parcel: Parcel) -> Self {
        Body(Mutex::new(parcel))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Parcel> {
        // a poisoned lock still guards a whole Parcel: no body code panics half-way through a call
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Clone for Body {
    fn clone(&self) -> Self {
        Body::new(self.lock().clone())
    }
}

impl Part for Bundle {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let body = self.body.lock();
        let length = body.get_data_size();
        if length == 0 {
            return w_i32(p, 0);
        }
        if !matches!(self.magic, BUNDLE_MAGIC | BUNDLE_MAGIC_NATIVE) || length % 4 != 0 {
            return Err(StatusCode::BAD_VALUE);
        }
        w_i32(p, length)?;
        w_i32(p, self.magic)?;
        p.append_from(&*body, 0, length)?;
        w_bool(p, self.has_intent)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let length = r_i32(p)?;
        if length < 0 {
            return Err(crate::refuse("android.os.Bundle (length)"));
        }
        Bundle::read_after_length(p, length)
    }
}

/// Parcel.writeBundle: -1 for null, else the Bundle's own writeToParcel.
pub fn w_bundle(p: &mut In<'_>, v: &Option<Bundle>) -> Result<()> {
    match v {
        None => w_null(p),
        Some(b) => b.write(p),
    }
}

/// Parcel.readBundle: a negative length is null (Parcel.java readBundle: `if (length < 0) return null`), else the Bundle.
pub fn r_bundle(p: &In<'_>) -> Result<Option<Bundle>> {
    let length = r_i32(p)?;
    if length < 0 {
        return Ok(None);
    }
    Bundle::read_after_length(p, length).map(Some)
}

/// A Bundle value of the kinds a service makes or merges (Parcel.writeValue's VAL_STRING, VAL_INTEGER, VAL_LONG, VAL_FLOAT, VAL_BOOLEAN, VAL_NULL, VAL_PARCELABLE); Float = manifest `<meta-data>` (Property.toBundle putFloat).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    String(Option<String>),
    Int(i32),
    Long(i64),
    Float(f32),
    Bool(bool),
    Null,
    /// writeParcelable's class name and the object's writeToParcel bytes, which must hold no binder or file descriptor (the body is bytes, see `entries`). Parcel.writeValue length-prefixes it (isLengthPrefixed, Parcel.java:5107-5120).
    Parcelable {
        class: String,
        body: Vec<u8>,
    },
    /// String[] (VAL_STRINGARRAY, writeStringArray: int32 count, -1 = null, then writeString each); not length-prefixed.
    StringArray(Option<Vec<Option<String>>>),
    /// int[] (VAL_INTARRAY, writeIntArray: int32 count, -1 = null, then the ints); not length-prefixed.
    IntArray(Option<Vec<i32>>),
    /// Parcelable[] (VAL_PARCELABLEARRAY, writeParcelableArray: int32 count, then per item its class name and writeToParcel bytes); length-prefixed like Parcelable (isLengthPrefixed,
    /// Parcel.java:5107-5120). Write only (a read is refused).
    ParcelableArray {
        class: String,
        bodies: Vec<Vec<u8>>,
    },
}

/// `v`'s writeToParcel bytes. Refused (counted) when it writes a binder or file descriptor.
fn marshal_part<T: Part>(v: &T) -> Result<Vec<u8>> {
    let mut parcel = Parcel::new();
    v.write(&mut parcel.borrowed())?;
    parcel.marshal().map_err(|e| {
        if e == StatusCode::INVALID_OPERATION {
            crate::refuse(
                "android.os.Bundle (a Parcelable value with binder or file descriptor objects)",
            )
        } else {
            e
        }
    })
}

impl Value {
    /// `v` as a Parcelable value of `class`: its writeToParcel bytes.
    pub fn parcelable<T: Part>(class: &str, v: &T) -> Result<Value> {
        Ok(Value::Parcelable {
            class: class.to_owned(),
            body: marshal_part(v)?,
        })
    }

    /// The reverse of [`Value::parcelable`] (Bundle.getParcelable(key, clazz)): `T` read from the body when this is a Parcelable of `class`; None for another value or class.
    pub fn as_parcelable<T: Part>(&self, class: &str) -> Result<Option<T>> {
        match self {
            Value::Parcelable { class: c, body } if c == class => {
                let parcel = Parcel::unmarshal(body)?;
                T::read(parcel.borrowed_ref()).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// `items` as a Parcelable[] of `class` (Bundle.putParcelableArray).
    pub fn parcelable_array<T: Part>(class: &str, items: &[T]) -> Result<Value> {
        Ok(Value::ParcelableArray {
            class: class.to_owned(),
            bodies: items.iter().map(marshal_part).collect::<Result<_>>()?,
        })
    }
}

/// Parcel.java VAL_* type codes (Parcel.java:317-350).
const VAL_NULL: i32 = -1;
const VAL_STRING: i32 = 0;
const VAL_INTEGER: i32 = 1;
const VAL_MAP: i32 = 2;
const VAL_BUNDLE: i32 = 3;
const VAL_PARCELABLE: i32 = 4;
const VAL_SHORT: i32 = 5;
const VAL_LONG: i32 = 6;
const VAL_FLOAT: i32 = 7;
const VAL_DOUBLE: i32 = 8;
const VAL_BOOLEAN: i32 = 9;
const VAL_CHARSEQUENCE: i32 = 10;
const VAL_LIST: i32 = 11;
const VAL_SPARSEARRAY: i32 = 12;
const VAL_BYTEARRAY: i32 = 13;
const VAL_STRINGARRAY: i32 = 14;
const VAL_PARCELABLEARRAY: i32 = 16;
const VAL_OBJECTARRAY: i32 = 17;
const VAL_INTARRAY: i32 = 18;
const VAL_LONGARRAY: i32 = 19;
const VAL_BYTE: i32 = 20;
const VAL_SERIALIZABLE: i32 = 21;
const VAL_BOOLEANARRAY: i32 = 23;
const VAL_CHARSEQUENCEARRAY: i32 = 24;
const VAL_DOUBLEARRAY: i32 = 28;
const VAL_CHAR: i32 = 29;
const VAL_FLOATARRAY: i32 = 32;

/// String.hashCode: the order of an ArrayMap's entries, which Parcel.readArrayMap appends in the order written (Parcel.java:5688-5689, `sorted`).
fn java_hash(s: &str) -> i32 {
    s.encode_utf16()
        .fold(0i32, |h, c| h.wrapping_mul(31).wrapping_add(i32::from(c)))
}

/// A little-endian cursor over a body (the codec runs on little-endian hosts only, as `write` above hands the words to the parcel in native order).
struct Words<'a>(&'a [u8]);

impl Words<'_> {
    fn i32(&mut self) -> Result<i32> {
        let (w, rest) = self
            .0
            .split_first_chunk::<4>()
            .ok_or(StatusCode::NOT_ENOUGH_DATA)?;
        self.0 = rest;
        Ok(i32::from_ne_bytes(*w))
    }

    fn i64(&mut self) -> Result<i64> {
        let (w, rest) = self
            .0
            .split_first_chunk::<8>()
            .ok_or(StatusCode::NOT_ENOUGH_DATA)?;
        self.0 = rest;
        Ok(i64::from_ne_bytes(*w))
    }

    /// Parcel.writeString (writeString16): int32 UTF-16 unit count (-1 = null), the units and a NUL unit, padded to 4 bytes.
    fn string(&mut self) -> Result<Option<String>> {
        let n = self.i32()?;
        if n == -1 {
            return Ok(None);
        }
        let n =
            usize::try_from(n).map_err(|_| crate::refuse("android.os.Bundle (string length)"))?;
        let bytes = (n + 1) * 2;
        let padded = bytes.next_multiple_of(4);
        if self.0.len() < padded {
            return Err(StatusCode::NOT_ENOUGH_DATA);
        }
        let units: Vec<u16> = self.0[..n * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_ne_bytes(*c))
            .collect();
        self.0 = &self.0[padded..];
        String::from_utf16(&units)
            .map(Some)
            .map_err(|_| crate::refuse("android.os.Bundle (string encoding)"))
    }

    /// An array's int32 count: -1 = null, another negative is refused.
    fn count(&mut self) -> Result<Option<usize>> {
        match self.i32()? {
            -1 => Ok(None),
            n => usize::try_from(n)
                .map(Some)
                .map_err(|_| crate::refuse("android.os.Bundle (array length)")),
        }
    }
}

fn put_count(out: &mut Vec<u8>, n: Option<usize>) {
    let n = n.map_or(-1, |n| i32::try_from(n).unwrap_or(i32::MAX));
    out.extend_from_slice(&n.to_ne_bytes());
}

fn put_string(out: &mut Vec<u8>, s: &Option<String>) {
    let Some(s) = s else {
        out.extend_from_slice(&(-1i32).to_ne_bytes());
        return;
    };
    let units: Vec<u16> = s.encode_utf16().collect();
    // a Java String is far below i32::MAX units; a longer one cannot be a Bundle key or value
    out.extend_from_slice(&i32::try_from(units.len()).unwrap_or(i32::MAX).to_ne_bytes());
    for u in &units {
        out.extend_from_slice(&u.to_ne_bytes());
    }
    out.extend_from_slice(&[0, 0]);
    out.resize(out.len().next_multiple_of(4), 0);
}

impl Bundle {
    /// The rest of a Bundle whose `length` (a non-negative int32) was read: BaseBundle.readFromParcelInner(Parcel, length).
    fn read_after_length(p: &In<'_>, length: i32) -> Result<Bundle> {
        if length == 0 {
            return Ok(Bundle::default());
        }
        if length % 4 != 0 {
            return Err(crate::refuse("android.os.Bundle (length)"));
        }
        let magic = r_i32(p)?;
        if magic != BUNDLE_MAGIC && magic != BUNDLE_MAGIC_NATIVE {
            return Err(crate::refuse("android.os.Bundle (magic)"));
        }
        // the body's range with its object table entries (descriptors dup'd), then skipped in the source
        let start = p.get_data_position();
        let mut body = Parcel::new();
        body.append_from(p, start, length)?;
        p.set_data_position_checked(start + length)?;
        let has_intent = match r_i32(p)? {
            0 => false,
            1 => true,
            _ => return Err(crate::refuse("android.os.Bundle.mHasIntent")),
        };
        Ok(Bundle {
            magic,
            body: Body::new(body),
            has_intent,
        })
    }

    /// Bundle.hasFileDescriptors (Bundle.java:431-440): the parcelled data holds a file descriptor object. AOSP checks it before it takes a Bundle from an app, see the module doc.
    pub fn has_file_descriptors(&self) -> bool {
        self.body.lock().has_file_descriptors()
    }

    /// The body's bytes. A body with binder or file descriptor objects has none (Parcel::marshal refuses it): refused and counted.
    fn body_bytes(&self) -> Result<Vec<u8>> {
        self.body.lock().marshal().map_err(|e| {
            if e == StatusCode::INVALID_OPERATION {
                crate::refuse(
                    "android.os.Bundle (entries of a body with binder or file descriptor objects)",
                )
            } else {
                e
            }
        })
    }

    /// A body parcel of `bytes`: object-free, written as words in native order (the codec runs on little-endian hosts only, see `Words`).
    fn parcel_of(bytes: &[u8]) -> Parcel {
        let mut body = Parcel::new();
        for w in bytes.as_chunks::<4>().0 {
            body.write(&i32::from_ne_bytes(*w))
                .expect("writing an int to a new Parcel");
        }
        body
    }

    /// The entries of the map body, in order. A value of a kind outside [`Value`] (a nested Bundle, an array, a Parcelable...) is refused and counted: its length is not known without a codec for it.
    pub fn entries(&self) -> Result<Vec<(String, Value)>> {
        if self.body.lock().get_data_size() == 0 {
            return Ok(Vec::new());
        }
        let bytes = self.body_bytes()?;
        let mut w = Words(&bytes);
        let n = w.i32()?;
        (0..n.max(0))
            .map(|_| {
                let key = w
                    .string()?
                    .ok_or_else(|| crate::refuse("android.os.Bundle (null key)"))?;
                let value = match w.i32()? {
                    VAL_NULL => Value::Null,
                    VAL_STRING => Value::String(w.string()?),
                    VAL_INTEGER => Value::Int(w.i32()?),
                    VAL_LONG => Value::Long(w.i64()?),
                    // writeFloat: the IEEE bits in one word
                    VAL_FLOAT => Value::Float(f32::from_bits(w.i32()? as u32)),
                    VAL_BOOLEAN => Value::Bool(w.i32()? != 0),
                    VAL_PARCELABLE => {
                        let length = usize::try_from(w.i32()?)
                            .map_err(|_| crate::refuse("android.os.Bundle (parcelable length)"))?;
                        let (Some(object), rest) = (w.0.get(..length), w.0.get(length..)) else {
                            return Err(StatusCode::NOT_ENOUGH_DATA);
                        };
                        w.0 = rest.unwrap_or_default();
                        let mut o = Words(object);
                        let class = o.string()?.ok_or_else(|| {
                            crate::refuse("android.os.Bundle (null parcelable class)")
                        })?;
                        Value::Parcelable {
                            class,
                            body: o.0.to_vec(),
                        }
                    }
                    VAL_STRINGARRAY => Value::StringArray(match w.count()? {
                        None => None,
                        Some(n) => Some((0..n).map(|_| w.string()).collect::<Result<_>>()?),
                    }),
                    VAL_INTARRAY => Value::IntArray(match w.count()? {
                        None => None,
                        Some(n) => Some((0..n).map(|_| w.i32()).collect::<Result<_>>()?),
                    }),
                    _ => return Err(crate::refuse("android.os.Bundle (value type)")),
                };
                Ok((key, value))
            })
            .collect()
    }

    /// A Bundle of `entries` (later ones replace earlier ones of the same key, as Bundle.put* do), written as Java writes it: sorted by key hash.
    pub fn from_entries(entries: impl IntoIterator<Item = (String, Value)>) -> Bundle {
        let mut map: Vec<(String, Value)> = Vec::new();
        for (k, v) in entries {
            match map.iter_mut().find(|(have, _)| *have == k) {
                Some(slot) => slot.1 = v,
                None => map.push((k, v)),
            }
        }
        map.sort_by_key(|(k, _)| java_hash(k));
        if map.is_empty() {
            return Bundle::default();
        }
        let mut body = Vec::new();
        body.extend_from_slice(&i32::try_from(map.len()).unwrap_or(i32::MAX).to_ne_bytes());
        for (k, v) in &map {
            put_string(&mut body, &Some(k.clone()));
            let tag = |t: i32| t.to_ne_bytes();
            match v {
                Value::Null => body.extend_from_slice(&tag(VAL_NULL)),
                Value::String(s) => {
                    body.extend_from_slice(&tag(VAL_STRING));
                    put_string(&mut body, s);
                }
                Value::Int(i) => {
                    body.extend_from_slice(&tag(VAL_INTEGER));
                    body.extend_from_slice(&i.to_ne_bytes());
                }
                Value::Long(l) => {
                    body.extend_from_slice(&tag(VAL_LONG));
                    body.extend_from_slice(&l.to_ne_bytes());
                }
                Value::Float(f) => {
                    body.extend_from_slice(&tag(VAL_FLOAT));
                    body.extend_from_slice(&f.to_ne_bytes());
                }
                Value::Bool(b) => {
                    body.extend_from_slice(&tag(VAL_BOOLEAN));
                    body.extend_from_slice(&i32::from(*b).to_ne_bytes());
                }
                Value::Parcelable {
                    class,
                    body: object,
                } => {
                    body.extend_from_slice(&tag(VAL_PARCELABLE));
                    let mut prefixed = Vec::new();
                    put_string(&mut prefixed, &Some(class.clone()));
                    prefixed.extend_from_slice(object);
                    body.extend_from_slice(
                        &i32::try_from(prefixed.len())
                            .unwrap_or(i32::MAX)
                            .to_ne_bytes(),
                    );
                    body.extend_from_slice(&prefixed);
                }
                Value::StringArray(a) => {
                    body.extend_from_slice(&tag(VAL_STRINGARRAY));
                    put_count(&mut body, a.as_ref().map(Vec::len));
                    for s in a.iter().flatten() {
                        put_string(&mut body, s);
                    }
                }
                Value::IntArray(a) => {
                    body.extend_from_slice(&tag(VAL_INTARRAY));
                    put_count(&mut body, a.as_ref().map(Vec::len));
                    for i in a.iter().flatten() {
                        body.extend_from_slice(&i.to_ne_bytes());
                    }
                }
                Value::ParcelableArray { class, bodies } => {
                    body.extend_from_slice(&tag(VAL_PARCELABLEARRAY));
                    let mut prefixed = Vec::new();
                    put_count(&mut prefixed, Some(bodies.len()));
                    for object in bodies {
                        put_string(&mut prefixed, &Some(class.clone()));
                        prefixed.extend_from_slice(object);
                    }
                    body.extend_from_slice(
                        &i32::try_from(prefixed.len())
                            .unwrap_or(i32::MAX)
                            .to_ne_bytes(),
                    );
                    body.extend_from_slice(&prefixed);
                }
            }
        }
        Bundle {
            magic: BUNDLE_MAGIC,
            body: Body::new(Bundle::parcel_of(&body)),
            has_intent: false,
        }
    }

    /// A Bundle of string entries (Bundle.putString per pair).
    pub fn from_strings(pairs: &[(&str, &str)]) -> Bundle {
        Bundle::from_entries(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), Value::String(Some((*v).to_owned())))),
        )
    }

    /// Bundle.putAll: `other`'s entries replace this one's of the same key; mHasIntent stays this one's (BaseBundle.putAll copies only the map). Refuses (counted) a Bundle with a value kind
    /// outside [`Value`], or with binder or file descriptor objects; this one is then unchanged.
    pub fn put_all(&mut self, other: &Bundle) -> Result<()> {
        let has_intent = self.has_intent;
        let merged = Bundle::from_entries(self.entries()?.into_iter().chain(other.entries()?));
        *self = Bundle {
            has_intent,
            ..merged
        };
        Ok(())
    }

    /// Bundle.put*: `value` under `key`, replacing an entry of that key; mHasIntent kept. Refused as [`Bundle::put_all`].
    pub fn put(&mut self, key: &str, value: Value) -> Result<()> {
        let has_intent = self.has_intent;
        let merged =
            Bundle::from_entries(self.entries()?.into_iter().chain([(key.to_owned(), value)]));
        *self = Bundle {
            has_intent,
            ..merged
        };
        Ok(())
    }

    /// The text entries in map order: VAL_STRING and plain VAL_CHARSEQUENCE values as text, every other key with `None` (Notification extras: title and text among app info, flags and arrays).
    /// Other values are walked past by their wire form (Parcel.writeValue), length-prefixed kinds by their prefix; a kind whose form is not modelled (binder, Size, a span-carrying CharSequence...) ends
    /// the walk: refused and counted. A body with binder or file descriptor objects has no bytes: refused as [`Bundle::entries`] refuses it.
    pub fn texts(&self) -> Result<Vec<(String, Option<String>)>> {
        if self.body.lock().get_data_size() == 0 {
            return Ok(Vec::new());
        }
        let bytes = self.body_bytes()?;
        let mut w = Words(&bytes);
        let n = w.i32()?;
        let mut out = Vec::new();
        for _ in 0..n.max(0) {
            let key = w
                .string()?
                .ok_or_else(|| crate::refuse("android.os.Bundle (null key)"))?;
            let text = match w.i32()? {
                VAL_STRING => w.string()?,
                VAL_CHARSEQUENCE => Some(w.char_sequence()?).flatten(),
                kind => {
                    w.skip_value(kind)?;
                    None
                }
            };
            out.push((key, text));
        }
        Ok(out)
    }
}

impl Words<'_> {
    /// Moves past `n` bytes.
    fn skip(&mut self, n: usize) -> Result<()> {
        self.0 = self.0.get(n..).ok_or(StatusCode::NOT_ENOUGH_DATA)?;
        Ok(())
    }

    /// Parcel.writeString8: int32 byte count (-1 = null), the UTF-8 bytes and a NUL, padded to 4 bytes.
    fn string8(&mut self) -> Result<Option<String>> {
        let Some(n) = self.count()? else {
            return Ok(None);
        };
        let padded = (n + 1).next_multiple_of(4);
        let text = self.0.get(..n).ok_or(StatusCode::NOT_ENOUGH_DATA)?;
        let text = String::from_utf8(text.to_vec())
            .map_err(|_| crate::refuse("android.os.Bundle (string8 encoding)"))?;
        self.skip(padded)?;
        Ok(Some(text))
    }

    /// TextUtils.writeToParcel (TextUtils.java:805-845): kind 1 + String8 for plain text; kind 0 + String8 + spans + a 0 terminator for Spanned text. Spans are refused, as `r_char_sequence` refuses them.
    fn char_sequence(&mut self) -> Result<Option<String>> {
        let kind = self.i32()?;
        let s = self.string8()?;
        match kind {
            1 => Ok(s),
            0 if self.i32()? == 0 => Ok(s),
            _ => Err(crate::refuse(
                "android.text.Spanned (with a ParcelableSpan)",
            )),
        }
    }

    /// An array's elements of `size` bytes each after its count (-1 = null).
    fn skip_array(&mut self, size: usize) -> Result<()> {
        let n = self.count()?.unwrap_or(0);
        self.skip(n * size)
    }

    /// One value of `kind` (Parcel.writeValue :2167-2260, VAL_* :317-350) that is not text, by its wire form.
    fn skip_value(&mut self, kind: i32) -> Result<()> {
        match kind {
            VAL_NULL => Ok(()),
            VAL_INTEGER | VAL_FLOAT | VAL_BOOLEAN | VAL_SHORT | VAL_BYTE | VAL_CHAR => self.skip(4),
            VAL_LONG | VAL_DOUBLE => self.skip(8),
            // isLengthPrefixed (Parcel.java:5107-5120): an int32 byte length, then the value
            VAL_MAP | VAL_PARCELABLE | VAL_LIST | VAL_SPARSEARRAY | VAL_PARCELABLEARRAY
            | VAL_OBJECTARRAY | VAL_SERIALIZABLE => {
                let n = usize::try_from(self.i32()?)
                    .map_err(|_| crate::refuse("android.os.Bundle (value length)"))?;
                self.skip(n)
            }
            // writeBundle: length (-1 null, 0 empty), then magic, the body and mHasIntent
            VAL_BUNDLE => match self.i32()? {
                n if n > 0 => self.skip(4 + n as usize + 4),
                _ => Ok(()),
            },
            VAL_STRINGARRAY => {
                for _ in 0..self.count()?.unwrap_or(0) {
                    self.string()?;
                }
                Ok(())
            }
            VAL_CHARSEQUENCEARRAY => {
                for _ in 0..self.count()?.unwrap_or(0) {
                    self.char_sequence()?;
                }
                Ok(())
            }
            // writeByteArray: count, the bytes padded to 4
            VAL_BYTEARRAY => {
                let n = self.count()?.unwrap_or(0);
                self.skip(n.next_multiple_of(4))
            }
            VAL_INTARRAY | VAL_BOOLEANARRAY | VAL_FLOATARRAY => self.skip_array(4),
            VAL_LONGARRAY | VAL_DOUBLEARRAY => self.skip_array(8),
            _ => Err(crate::refuse("android.os.Bundle (value type)")),
        }
    }
}

crate::codec!(Bundle);

#[cfg(test)]
mod tests {
    use super::*;

    fn word(out: &mut Vec<u8>, w: i32) {
        out.extend_from_slice(&w.to_ne_bytes());
    }

    /// writeString8 per Parcel.cpp: byte count, the bytes, a NUL, padded to 4.
    fn string8(out: &mut Vec<u8>, s: &str) {
        word(out, s.len() as i32);
        out.extend_from_slice(s.as_bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
    }

    /// A Notification.Builder-shaped extras map, written by hand from Parcel.writeValue's forms: a plain CharSequence (kind 1), a boolean, a length-prefixed Parcelable (8 opaque bytes),
    /// a Spanned text without spans (kind 0, terminator 0), a String. Only the two texts and the String come back as text; the walk keeps every key in order.
    #[test]
    fn texts_walks_past_other_values() {
        let mut body = Vec::new();
        word(&mut body, 5);
        put_string(&mut body, &Some("android.title".into()));
        word(&mut body, VAL_CHARSEQUENCE);
        word(&mut body, 1);
        string8(&mut body, "ATL test");
        put_string(&mut body, &Some("android.showWhen".into()));
        word(&mut body, VAL_BOOLEAN);
        word(&mut body, 1);
        put_string(&mut body, &Some("android.appInfo".into()));
        word(&mut body, VAL_PARCELABLE);
        word(&mut body, 8);
        body.extend_from_slice(&[7; 8]);
        put_string(&mut body, &Some("android.text".into()));
        word(&mut body, VAL_CHARSEQUENCE);
        word(&mut body, 0);
        string8(&mut body, "posted");
        word(&mut body, 0);
        put_string(&mut body, &Some("android.template".into()));
        word(&mut body, VAL_STRING);
        put_string(&mut body, &Some("T".into()));
        let b = Bundle {
            magic: BUNDLE_MAGIC,
            body: Body::new(Bundle::parcel_of(&body)),
            has_intent: false,
        };
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(
            b.texts().expect("texts"),
            vec![
                ("android.title".to_owned(), some("ATL test")),
                ("android.showWhen".to_owned(), None),
                ("android.appInfo".to_owned(), None),
                ("android.text".to_owned(), some("posted")),
                ("android.template".to_owned(), some("T")),
            ]
        );
    }

    /// A value kind with no modelled form (VAL_IBINDER 15) ends the walk: refused, not guessed.
    #[test]
    fn texts_refuses_an_unmodelled_kind() {
        let mut body = Vec::new();
        word(&mut body, 1);
        put_string(&mut body, &Some("k".into()));
        word(&mut body, 15);
        let b = Bundle {
            magic: BUNDLE_MAGIC,
            body: Body::new(Bundle::parcel_of(&body)),
            has_intent: false,
        };
        assert!(b.texts().is_err());
    }

    /// A Parcelable value reads back as the type it was written from, only under its own class; `put` replaces the key and keeps mHasIntent.
    #[test]
    fn parcelable_value_round_trip_and_put() {
        use crate::codecs::android::content::ComponentName::ComponentName;
        use crate::codecs::android::content::Intent::Intent;
        let intent = Intent {
            action: Some("a.b.ACTION".into()),
            component: Some(ComponentName {
                package: "p.q".into(),
                class: "p.q.Act".into(),
            }),
            ..Default::default()
        };
        let v = Value::parcelable("android.content.Intent", &intent).expect("write");
        let back: Intent = v
            .as_parcelable("android.content.Intent")
            .expect("read")
            .expect("an Intent");
        assert_eq!(back.action.as_deref(), Some("a.b.ACTION"));
        assert_eq!(
            back.component.map(|c| (c.package, c.class)),
            Some(("p.q".to_owned(), "p.q.Act".to_owned()))
        );
        assert!(
            v.as_parcelable::<Intent>("android.os.Bundle")
                .expect("read")
                .is_none()
        );

        let mut b = Bundle {
            has_intent: true,
            ..Bundle::from_strings(&[("k", "old"), ("x", "y")])
        };
        b.put("k", Value::Int(3)).expect("put");
        assert!(b.has_intent);
        assert_eq!(
            b.entries().expect("entries"),
            vec![
                ("k".to_owned(), Value::Int(3)),
                ("x".to_owned(), Value::String(Some("y".to_owned())))
            ]
        );
    }
}
