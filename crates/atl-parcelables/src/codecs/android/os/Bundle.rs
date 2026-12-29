// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.os.Bundle: os/Bundle.java writeToParcel -> BaseBundle.writeToParcelInner (BaseBundle.java:1838-1882) / Bundle(Parcel) -> BaseBundle.readFromParcelInner (BaseBundle.java:1889-1945).
//! Wire: int32 length; 0 is the empty Bundle and nothing more. Else int32 magic (BUNDLE_MAGIC 'BNDL', or BUNDLE_MAGIC_NATIVE 'BNDN' when native code parcelled it, BaseBundle.java:60-61), `length` bytes of body (the ArrayMap of entries), int32 mHasIntent (writeBoolean: 0 or 1).
//! The body is kept as a sub-Parcel: BaseBundle.writeToParcelInner appends mParcelledData (`parcel.appendFrom(mParcelledData, 0, length)`), readFromParcelInner appends the range into a scratch parcel, so a body holds its binder and file descriptor objects
//! as AOSP's Bundles do (androidx puts a binder in broadcast extras). The codec copies the range with `append_from` (Parcel::appendFrom: bytes and object table entries, descriptors dup'd) and writes it back the same way: byte- and object-exact, never parsed.
//! Descriptors are not refused here. AOSP refuses them where it takes a Bundle from an app (`hasFileDescriptors()` in ActivityManagerService / BroadcastController: [`Bundle::has_file_descriptors`]); the services do the same at those call sites.
//! `entries` / `put_all` need the body as bytes and refuse (counted) a body with objects (Parcel::marshal, patches/aosp/frameworks/native/0003); `Bundle` has no `PartialEq`: a body with objects has no bytes to compare.
//! `put`, `parcelable` and `put_parcelable` work on the entries' byte ranges instead ([`entry_spans`]): a new body is the old body's ranges and the new entry, each copied with `append_from`, which carries the objects inside a range to the new object table.
//! A range is never cut through an object because entries start and end at value boundaries; every value is walked by its wire form (a binder by [`FLAT_BINDER_BYTES`]).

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
const VAL_IBINDER: i32 = 15;
/// Parcel.writeStrongBinder on a kernel Parcel: a `flat_binder_object` (header type u32, flags u32, binder u64, cookie u64) and the int32 stability word (Parcel::finishFlattenBinder).
const FLAT_BINDER_BYTES: usize = 24 + 4;
const VAL_PARCELABLEARRAY: i32 = 16;
const VAL_OBJECTARRAY: i32 = 17;
pub(crate) const VAL_INTARRAY: i32 = 18;
const VAL_LONGARRAY: i32 = 19;
const VAL_BYTE: i32 = 20;
const VAL_SERIALIZABLE: i32 = 21;
const VAL_BOOLEANARRAY: i32 = 23;
const VAL_CHARSEQUENCEARRAY: i32 = 24;
const VAL_DOUBLEARRAY: i32 = 28;
const VAL_CHAR: i32 = 29;
const VAL_FLOATARRAY: i32 = 32;
const VAL_SPARSEBOOLEANARRAY: i32 = 22;
const VAL_PERSISTABLEBUNDLE: i32 = 25;
const VAL_SIZE: i32 = 26;
const VAL_SIZEF: i32 = 27;
const VAL_SHORTARRAY: i32 = 30;
const VAL_CHARARRAY: i32 = 31;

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

/// A Parcelable value after its key: VAL_PARCELABLE, the int32 length of what follows (the class name String16 and `object_len` bytes of writeToParcel), the class name (Parcel.writeValue, length-prefixed: isLengthPrefixed).
fn put_parcelable_head(out: &mut Vec<u8>, class: &str, object_len: usize) {
    let mut named = Vec::new();
    put_string(&mut named, &Some(class.to_owned()));
    out.extend_from_slice(&VAL_PARCELABLE.to_ne_bytes());
    let length = i32::try_from(named.len() + object_len).unwrap_or(i32::MAX);
    out.extend_from_slice(&length.to_ne_bytes());
    out.extend_from_slice(&named);
}

/// One map entry of a body by position: `start..end` is the key through the value's last byte, `value` the offset after the value's kind word.
struct Span {
    key: String,
    kind: i32,
    value: usize,
    start: usize,
    end: usize,
}

/// Where each entry of `body` (a map body: int32 count, then per entry a String16 key and a Parcel.writeValue value) lies, and the data they lie in. Values are walked past by wire form, never decoded:
/// a length-prefixed kind by its prefix, a binder (VAL_IBINDER) by [`FLAT_BINDER_BYTES`]. A kind outside the walk, or
/// bytes left over after the last entry, are refused (counted): the ranges would not be trustworthy.
fn entry_spans(body: &Parcel) -> Result<(Vec<u8>, Vec<Span>)> {
    let (bytes, _) = body.data_with_objects();
    let spans = spans_in(&bytes, 0, bytes.len())?;
    Ok((bytes, spans))
}

/// The entries of the map body at `bytes[from..to]` (`bytes` = `body`'s data; a nested Bundle's body lies inside its parent's): [`entry_spans`] of one level, with offsets into `bytes`.
fn spans_in(bytes: &[u8], from: usize, to: usize) -> Result<Vec<Span>> {
    let region = bytes.get(from..to).ok_or(StatusCode::NOT_ENOUGH_DATA)?;
    let mut w = Words(region);
    let offset = |w: &Words| to - w.0.len();
    let count =
        usize::try_from(w.i32()?).map_err(|_| crate::refuse("android.os.Bundle (count)"))?;
    let mut spans = Vec::new();
    for _ in 0..count {
        let start = offset(&w);
        let key = w
            .string()?
            .ok_or_else(|| crate::refuse("android.os.Bundle (null key)"))?;
        let kind = w.i32()?;
        let value = offset(&w);
        w.skip_value(kind)?;
        spans.push(Span {
            key,
            kind,
            value,
            start,
            end: offset(&w),
        });
    }
    if !w.0.is_empty() {
        return Err(crate::refuse("android.os.Bundle (body length)"));
    }
    Ok(spans)
}

/// The Parcel.writeValue kind's name for a diagnostic line; a Parcelable carries its class name (a type, not data).
fn kind_name(kind: i32, class: Option<String>) -> String {
    let name = match kind {
        VAL_NULL => "Null",
        VAL_STRING => "String",
        VAL_INTEGER => "Int",
        VAL_MAP => "Map",
        VAL_BUNDLE => "Bundle",
        VAL_PARCELABLE => return format!("Parcelable<{}>", class.as_deref().unwrap_or("?")),
        VAL_SHORT => "Short",
        VAL_LONG => "Long",
        VAL_FLOAT => "Float",
        VAL_DOUBLE => "Double",
        VAL_BOOLEAN => "Boolean",
        VAL_CHARSEQUENCE => "CharSequence",
        VAL_LIST => "List",
        VAL_SPARSEARRAY => "SparseArray",
        VAL_BYTEARRAY => "byte[]",
        VAL_STRINGARRAY => "String[]",
        VAL_IBINDER => "IBinder",
        VAL_PARCELABLEARRAY => "Parcelable[]",
        VAL_OBJECTARRAY => "Object[]",
        VAL_INTARRAY => "int[]",
        VAL_LONGARRAY => "long[]",
        VAL_BYTE => "Byte",
        VAL_SERIALIZABLE => "Serializable",
        VAL_BOOLEANARRAY => "boolean[]",
        VAL_CHARSEQUENCEARRAY => "CharSequence[]",
        VAL_DOUBLEARRAY => "double[]",
        VAL_CHAR => "Char",
        VAL_FLOATARRAY => "float[]",
        other => return format!("kind{other}"),
    };
    name.to_owned()
}

/// Nested Bundles deeper than this are shown as `Bundle{...}` by [`Bundle::key_types`].
const KEY_TYPES_DEPTH: usize = 4;

/// `key=Type` per entry of `spans`, space-joined; a Bundle value is followed by its own entries in braces.
fn render_spans(bytes: &[u8], spans: &[Span], depth: usize) -> String {
    let word = |at: usize| {
        let chunk = bytes.get(at..at + 4)?;
        Some(i32::from_ne_bytes(chunk.try_into().ok()?))
    };
    let mut out = Vec::new();
    for s in spans {
        let class = (s.kind == VAL_PARCELABLE)
            .then(|| {
                // the length word, then the class name String16
                let mut w = Words(bytes.get(s.value + 4..s.end)?);
                w.string().ok().flatten()
            })
            .flatten();
        let mut text = format!("{}={}", s.key, kind_name(s.kind, class));
        if s.kind == VAL_BUNDLE {
            let nested = match word(s.value) {
                Some(n) if n < 0 => "(null)".to_owned(),
                Some(0) => "{}".to_owned(),
                Some(n) if depth == 0 => format!("{{...{n} bytes}}"),
                Some(n) => {
                    // the length word, the magic, then the body
                    let from = s.value + 8;
                    match spans_in(bytes, from, from + n as usize) {
                        Ok(inner) => {
                            format!("{{{}}}", render_spans(bytes, &inner, depth - 1))
                        }
                        Err(e) => format!("{{unwalkable {e:?}}}"),
                    }
                }
                None => "{?}".to_owned(),
            };
            text.push_str(&nested);
        }
        out.push(text);
    }
    out.join(" ")
}

/// `from`'s bytes `start..end` with their objects appended to `to`; nothing for an empty range.
fn append_range(to: &mut Parcel, from: &Parcel, start: usize, end: usize) -> Result<()> {
    if end > start {
        to.append_from(from, len_i32(start)?, len_i32(end - start)?)?;
    }
    Ok(())
}

/// What [`Bundle::parcelable`] found under a key.
#[derive(Debug)]
pub enum Lookup<T> {
    /// No such key, or a null value (Bundle.getParcelable returns null for both).
    Absent,
    /// A Parcelable of the asked class.
    Found(T),
    /// Another kind of value, or a Parcelable of another class.
    Other,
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

    /// The entry count and each key with its value's kind, nested Bundles' entries in braces (`3 keys: a=String b=Bundle{c=IBinder} d=Parcelable<android.content.Intent>`), never a value: for
    /// a diagnostic line. Works on a body with binder or file descriptor objects; a body the walk cannot read gives its cause (counted as every refused walk is).
    pub fn key_types(&self) -> String {
        let body = self.body.lock();
        if body.get_data_size() == 0 {
            return "0 keys".to_owned();
        }
        match entry_spans(&body) {
            Ok((bytes, spans)) => format!(
                "{} keys: {}",
                spans.len(),
                render_spans(&bytes, &spans, KEY_TYPES_DEPTH)
            ),
            Err(e) => format!("unwalkable {e:?}"),
        }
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
            body.extend_from_slice(&Bundle::encode_entry(k, v));
        }
        Bundle {
            magic: BUNDLE_MAGIC,
            body: Body::new(Bundle::parcel_of(&body)),
            has_intent: false,
        }
    }

    /// One map entry as Parcel.writeArrayMapInternal writes it: the key (String16), then the value (Parcel.writeValue).
    fn encode_entry(k: &str, v: &Value) -> Vec<u8> {
        let mut body = Vec::new();
        put_string(&mut body, &Some(k.to_owned()));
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
                put_parcelable_head(&mut body, class, object.len());
                body.extend_from_slice(object);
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
        body
    }

    /// A Bundle of string entries (Bundle.putString per pair).
    pub fn from_strings(pairs: &[(&str, &str)]) -> Bundle {
        Bundle::from_entries(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), Value::String(Some((*v).to_owned())))),
        )
    }

    /// The values of a Bundle that holds exactly the boolean entries `keys`, in `keys`' order; a missing, further or non-boolean entry is refused as `what`.
    pub fn bools<const N: usize>(&self, keys: [&str; N], what: &'static str) -> Result<[bool; N]> {
        let entries = self.entries()?;
        if entries.len() != N {
            return Err(crate::refuse(what));
        }
        let mut values = [false; N];
        for (value, key) in values.iter_mut().zip(keys) {
            *value = match entries.iter().find(|(k, _)| k == key) {
                Some((_, Value::Bool(b))) => *b,
                _ => return Err(crate::refuse(what)),
            };
        }
        Ok(values)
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

    /// Bundle.put*: `value` under `key`, replacing an entry of that key; mHasIntent kept. The other entries stay byte- and object-exact, binder and file descriptor objects included
    /// (AOSP puts callerUid / callerPid into options an app handed in with binders in them). Refused (counted) only when a value's wire form is outside [`entry_spans`]'s walk.
    pub fn put(&mut self, key: &str, value: Value) -> Result<()> {
        self.splice(key, Bundle::parcel_of(&Bundle::encode_entry(key, &value)))
    }

    /// Bundle.put* of a Parcelable (`class`, `v`'s writeToParcel, which may hold binder and file descriptor objects) under `key`; as [`Bundle::put`].
    pub fn put_parcelable<T: Part>(&mut self, key: &str, class: &str, v: &T) -> Result<()> {
        let mut object = Parcel::new();
        v.write(&mut object.borrowed())?;
        let size = object.get_data_size();
        let mut head = Vec::new();
        put_string(&mut head, &Some(key.to_owned()));
        put_parcelable_head(&mut head, class, usize::try_from(size).unwrap_or(0));
        let mut entry = Bundle::parcel_of(&head);
        entry.append_from(&object, 0, size)?;
        self.splice(key, entry)
    }

    /// Bundle.getParcelable(key, class): the value under `key` as a `T` read from the body in place (its binder and file descriptor objects stay valid), see [`Lookup`]. Refused as [`Bundle::put`].
    pub fn parcelable<T: Part>(&self, key: &str, class: &str) -> Result<Lookup<T>> {
        let body = self.body.lock();
        if body.get_data_size() == 0 {
            return Ok(Lookup::Absent);
        }
        let (bytes, spans) = entry_spans(&body)?;
        let Some(span) = spans.into_iter().find(|s| s.key == key) else {
            return Ok(Lookup::Absent);
        };
        match span.kind {
            VAL_NULL => Ok(Lookup::Absent),
            VAL_PARCELABLE => {
                let value = bytes.get(span.value..span.end);
                let mut w = Words(value.ok_or(StatusCode::NOT_ENOUGH_DATA)?);
                // the length word, then the class name, then writeToParcel's bytes
                w.i32()?;
                if w.string()?.as_deref() != Some(class) {
                    return Ok(Lookup::Other);
                }
                let object = span.end - w.0.len();
                let p = body.borrowed_ref();
                p.set_data_position_checked(len_i32(object)?)?;
                T::read(p).map(Lookup::Found)
            }
            _ => Ok(Lookup::Other),
        }
    }

    /// The Bundle with `entry` (one whole map entry, key through value, as a Parcel) in place of the entry of `key`, or in hash order when there is none; mHasIntent kept.
    /// ArrayMap order is by key hash, a new key after the keys of an equal hash (ArrayMap.put); a reader appends in the order written and fails on a key twice (Parcel.readArrayMap `sorted`, ArrayMap.validate).
    /// Every other entry is copied as a byte range with its objects (`append_from`), so the new body's object table is the old one's less the replaced entry's.
    fn splice(&mut self, key: &str, entry: Parcel) -> Result<()> {
        let new = {
            let old = self.body.lock();
            let size = usize::try_from(old.get_data_size()).unwrap_or(0);
            let spans = if size == 0 {
                Vec::new()
            } else {
                entry_spans(&old)?.1
            };
            // past the count word; an empty body has only the count word to be
            let end = size.max(4);
            let hash = java_hash(key);
            let replaced = spans.iter().find(|s| s.key == key);
            let before = replaced
                .map(|s| s.start)
                .or_else(|| {
                    spans
                        .iter()
                        .find(|s| java_hash(&s.key) > hash)
                        .map(|s| s.start)
                })
                .unwrap_or(end);
            let after = replaced.map_or(before, |s| s.end);
            let count = spans.len() + usize::from(replaced.is_none());
            let mut new = Parcel::new();
            new.write(&len_i32(count)?)?;
            append_range(&mut new, &old, 4, before)?;
            new.append_from(&entry, 0, entry.get_data_size())?;
            append_range(&mut new, &old, after, end)?;
            new
        };
        if self.magic == 0 {
            self.magic = BUNDLE_MAGIC;
        }
        self.body = Body::new(new);
        Ok(())
    }

    /// The text entries in map order: VAL_STRING and CharSequence values as their plain text (spans dropped), every other key with `None`.
    /// A value the walk cannot pass (a kind with no modelled form, an unknown span, a bad length) stops it: the entries before it stay in
    /// `entries`, and `lost` names its key and kind. The refusal is counted by `refuse`. Objects in the body are walked past like any bytes, never interpreted.
    pub fn texts(&self) -> Result<Texts> {
        if self.body.lock().get_data_size() == 0 {
            return Ok(Texts::default());
        }
        // not `body_bytes`: apps put a picture's descriptor, a PendingIntent or a session token beside the texts, and `marshal` refuses those
        let (bytes, _) = self.body.lock().data_with_objects();
        let mut w = Words(&bytes);
        let n = w.i32()?;
        let mut out = Texts::default();
        for i in 0..n.max(0) {
            let mut at = format!("entry {i}");
            match read_text_entry(&mut w, &mut at) {
                Ok(entry) => out.entries.push(entry),
                Err(status) => {
                    out.lost = Some(format!("{at}: {status:?}"));
                    break;
                }
            }
        }
        Ok(out)
    }
}

/// What [`Bundle::texts`] read.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Texts {
    pub entries: Vec<(String, Option<String>)>,
    /// `key K kind N: status` of the value that stopped the walk; the entries from it on are not in `entries`.
    pub lost: Option<String>,
}

/// One entry of the map (writeArrayMapInternal): key String16, then the value's writeValue. `at` is set to the key and kind as soon as they are read.
fn read_text_entry(w: &mut Words<'_>, at: &mut String) -> Result<(String, Option<String>)> {
    let key = w
        .string()?
        .ok_or_else(|| crate::refuse("android.os.Bundle (null key)"))?;
    let kind = w.i32()?;
    *at = format!("key {key} kind {kind}");
    let text = match kind {
        VAL_STRING => w.string()?,
        VAL_CHARSEQUENCE => w.char_sequence()?,
        kind => {
            w.skip_value(kind)?;
            None
        }
    };
    Ok((key, text))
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

    /// CHAR_SEQUENCE_CREATOR over the body's bytes (see `parts::r_char_sequence`): the spans are walked by the shared table, then dropped.
    fn char_sequence(&mut self) -> Result<Option<String>> {
        let kind = self.i32()?;
        let s = self.string8()?;
        if s.is_none() || kind == 1 {
            return Ok(s);
        }
        skip_spans(self)?;
        Ok(s)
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
            VAL_STRING => self.string().map(drop),
            VAL_CHARSEQUENCE => self.char_sequence().map(drop),
            // isLengthPrefixed (Parcel.java:5107-5120): an int32 byte length, then the value
            VAL_MAP | VAL_PARCELABLE | VAL_LIST | VAL_SPARSEARRAY | VAL_PARCELABLEARRAY
            | VAL_OBJECTARRAY | VAL_SERIALIZABLE => {
                let n = usize::try_from(self.i32()?)
                    .map_err(|_| crate::refuse("android.os.Bundle (value length)"))?;
                self.skip(n)
            }
            // writeBundle, writePersistableBundle (both BaseBundle.writeToParcelInner): length (-1 null, 0 empty), then magic, the body and mHasIntent
            VAL_BUNDLE | VAL_PERSISTABLEBUNDLE => match self.i32()? {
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
            VAL_INTARRAY | VAL_BOOLEANARRAY | VAL_FLOATARRAY | VAL_SHORTARRAY | VAL_CHARARRAY => {
                self.skip_array(4)
            }
            VAL_LONGARRAY | VAL_DOUBLEARRAY => self.skip_array(8),
            // writeSparseBooleanArray: count (-1 null), then an int key and an int-sized byte per entry
            VAL_SPARSEBOOLEANARRAY => self.skip_array(8),
            // writeSize: two ints; writeSizeF: two floats
            VAL_SIZE | VAL_SIZEF => self.skip(8),
            VAL_IBINDER => self.skip(FLAT_BINDER_BYTES),
            _ => Err(crate::refuse("android.os.Bundle (value type)")),
        }
    }
}

/// A body's bytes as [`SpanWire`]. A binder inside a span (EasyEditSpan) is not modelled: refused.
impl SpanWire for Words<'_> {
    fn int32(&mut self) -> Result<i32> {
        self.i32()
    }
    fn float32(&mut self) -> Result<()> {
        self.skip(4)
    }
    fn str16(&mut self) -> Result<bool> {
        self.string().map(|s| s.is_some())
    }
    fn str8(&mut self) -> Result<()> {
        self.string8().map(drop)
    }
    fn str16_array(&mut self) -> Result<()> {
        for _ in 0..self.count()?.unwrap_or(0) {
            self.string()?;
        }
        Ok(())
    }
    fn int_array(&mut self) -> Result<()> {
        self.skip_array(4)
    }
    fn binder(&mut self) -> Result<()> {
        Err(crate::refuse("android.os.Bundle (binder in a span)"))
    }
    fn nested_char_sequence(&mut self) -> Result<()> {
        self.char_sequence().map(drop)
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

    /// writeString16 per Parcel.cpp: UTF-16 unit count, the units, a NUL unit, padded to 4.
    fn string16(out: &mut Vec<u8>, s: &str) {
        let units: Vec<u16> = s.encode_utf16().collect();
        word(out, units.len() as i32);
        for u in &units {
            out.extend_from_slice(&u.to_ne_bytes());
        }
        out.extend_from_slice(&[0, 0]);
        out.resize(out.len().next_multiple_of(4), 0);
    }

    /// A Spanned String8 with `spans` (each its type id and payload bytes; start 0, end `len`, flags 0), then the 0 terminator.
    fn spanned(text: &str, spans: &[(i32, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        word(&mut out, 0);
        string8(&mut out, text);
        for (id, payload) in spans {
            word(&mut out, *id);
            out.extend_from_slice(payload);
            word(&mut out, 0);
            word(&mut out, text.len() as i32);
            word(&mut out, 0);
        }
        word(&mut out, 0);
        out
    }

    fn ints(values: &[i32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_ne_bytes()).collect()
    }

    #[test]
    fn char_sequence_walks_known_spans_and_stops_behind_them() {
        // StyleSpan (bold, adjustment 0), ForegroundColorSpan (colour), then a word after the text
        let mut bytes = spanned(
            "Title",
            &[(7, ints(&[1, 0])), (2, ints(&[0xFF0000FFu32 as i32]))],
        );
        word(&mut bytes, 0x77);
        let mut w = Words(&bytes);
        assert_eq!(w.char_sequence().unwrap().as_deref(), Some("Title"));
        assert_eq!(w.i32().unwrap(), 0x77);
        assert!(w.0.is_empty());
    }

    #[test]
    fn char_sequence_walks_typeface_and_nested_char_sequence_spans() {
        // TypefaceSpan (family String16, LeakyTypeface pid + id); AccessibilityReplacementSpan (nested plain CharSequence)
        let mut typeface = Vec::new();
        string16(&mut typeface, "serif");
        typeface.extend(ints(&[4242, 1]));
        let mut nested = Vec::new();
        word(&mut nested, 1);
        string8(&mut nested, "desc");
        let mut bytes = spanned("T", &[(13, typeface), (29, nested)]);
        word(&mut bytes, 0x78);
        let mut w = Words(&bytes);
        assert_eq!(w.char_sequence().unwrap().as_deref(), Some("T"));
        assert_eq!(w.i32().unwrap(), 0x78);
    }

    #[test]
    fn char_sequence_refuses_unknown_span_id_and_binder_span() {
        assert!(
            Words(&spanned("x", &[(99, Vec::new())]))
                .char_sequence()
                .is_err()
        );
        // EasyEditSpan: a PendingIntent's class name, then its binder (a flat object: no bytes here)
        let mut pending = Vec::new();
        string16(&mut pending, "android.app.PendingIntent");
        assert!(
            Words(&spanned("x", &[(22, pending)]))
                .char_sequence()
                .is_err()
        );
    }

    #[test]
    fn span_table_covers_aosp_ids() {
        assert!((1..=31).all(|id| crate::parts::span_form(id).is_some()));
        assert!(crate::parts::span_form(0).is_none());
        assert!(crate::parts::span_form(32).is_none());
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
            b.texts().expect("texts").entries,
            vec![
                ("android.title".to_owned(), some("ATL test")),
                ("android.showWhen".to_owned(), None),
                ("android.appInfo".to_owned(), None),
                ("android.text".to_owned(), some("posted")),
                ("android.template".to_owned(), some("T")),
            ]
        );
    }

    /// Bundle with the given entries (key, kind, payload bytes written by the caller) as a body.
    fn bundle_of(entries: &[(&str, i32, Vec<u8>)]) -> Bundle {
        let mut body = Vec::new();
        word(&mut body, entries.len() as i32);
        for (key, kind, payload) in entries {
            put_string(&mut body, &Some((*key).into()));
            word(&mut body, *kind);
            body.extend_from_slice(payload);
        }
        Bundle {
            magic: BUNDLE_MAGIC,
            body: Body::new(Bundle::parcel_of(&body)),
            has_intent: false,
        }
    }

    fn payload(words: &[i32]) -> Vec<u8> {
        let mut out = Vec::new();
        for w in words {
            word(&mut out, *w);
        }
        out
    }

    /// Spanned title: the plain text comes back, the spans (StyleSpan 7, ForegroundColorSpan 2, URLSpan 11 with its String16, two in one text) are read past.
    #[test]
    fn spanned_text_reads_as_plain_text() {
        let mut url = Vec::new();
        put_string(&mut url, &Some("https://x".into()));
        let b = bundle_of(&[
            (
                "android.title",
                VAL_CHARSEQUENCE,
                spanned("Hello", &[(7, payload(&[1, 0])), (2, payload(&[0xff0000]))]),
            ),
            (
                "android.text",
                VAL_CHARSEQUENCE,
                spanned("link", &[(11, url)]),
            ),
            (
                "android.subText",
                VAL_CHARSEQUENCE,
                spanned("bold", &[(7, payload(&[1, 0]))]),
            ),
        ]);
        let t = b.texts().expect("texts");
        assert_eq!(t.lost, None);
        assert_eq!(
            t.entries,
            vec![
                ("android.title".to_owned(), Some("Hello".to_owned())),
                ("android.text".to_owned(), Some("link".to_owned())),
                ("android.subText".to_owned(), Some("bold".to_owned())),
            ]
        );
    }

    /// An unmodelled kind (99) after the title: the title stays, the rest is lost and the cause names key and kind.
    #[test]
    fn unreadable_value_keeps_the_texts_before_it() {
        let b = bundle_of(&[
            ("android.title", VAL_STRING, {
                let mut p = Vec::new();
                put_string(&mut p, &Some("T".into()));
                p
            }),
            ("k", 99, Vec::new()),
            ("android.text", VAL_STRING, Vec::new()),
        ]);
        let t = b.texts().expect("texts");
        assert_eq!(
            t.entries,
            vec![("android.title".to_owned(), Some("T".to_owned()))]
        );
        let lost = t.lost.expect("a lost value");
        assert!(lost.starts_with("key k kind 99: "), "{lost}");
    }

    /// Hostile lengths (negative, past the body) stop the walk as refusals, not panics.
    #[test]
    fn hostile_length_is_refused_not_panicked() {
        for len in [-5, i32::MAX] {
            let b = bundle_of(&[("k", VAL_SERIALIZABLE, payload(&[len]))]);
            let t = b.texts().expect("texts");
            assert!(t.entries.is_empty(), "len {len}");
            assert!(t.lost.is_some(), "len {len}");
        }
    }

    /// Kinds with a fixed or counted form are skipped by it: a Size, a SizeF, a sparse boolean array, a short array and a PersistableBundle
    /// (same wire form as a Bundle) all pass, so the title after them is read.
    #[test]
    fn fixed_and_counted_kinds_are_skipped() {
        let mut title = Vec::new();
        put_string(&mut title, &Some("T".into()));
        let b = bundle_of(&[
            ("size", 26, payload(&[1, 2])),
            ("sizef", 27, payload(&[0x3f800000, 0x40000000])),
            ("sparse", 22, payload(&[2, 1, 1, 3, 0])),
            ("shorts", 30, payload(&[2, 5, 6])),
            ("pb", 25, payload(&[0])),
            ("android.title", VAL_STRING, title),
        ]);
        let t = b.texts().expect("texts");
        assert_eq!(t.lost, None);
        assert_eq!(
            t.entries.last(),
            Some(&("android.title".to_owned(), Some("T".to_owned())))
        );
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

    /// A notification with a picture descriptor and a binder among its extras: both texts are read, and the walk's binder width is libbinder's.
    #[test]
    fn texts_read_a_body_with_objects() {
        let mut body = Parcel::new();
        let string = |p: &mut Parcel, s: &str| p.write(&Some(s.to_owned())).expect("string");
        body.write(&4i32).expect("count");
        string(&mut body, "android.title");
        body.write(&VAL_STRING).expect("kind");
        string(&mut body, "T");

        string(&mut body, "android.picture");
        body.write(&VAL_PARCELABLE).expect("kind");
        let prefix = body.get_data_position();
        body.write(&0i32).expect("length");
        let start = body.get_data_position();
        string(&mut body, "android.os.ParcelFileDescriptor");
        let fd = std::fs::File::open("/dev/null").expect("/dev/null");
        body.write(&binder::ParcelFileDescriptor::new(fd))
            .expect("descriptor");
        let end = body.get_data_position();
        body.set_data_position_checked(prefix).expect("seek");
        body.write(&(end - start)).expect("length");
        body.set_data_position_checked(end).expect("seek");

        string(&mut body, "android.token");
        body.write(&VAL_IBINDER).expect("kind");
        let at = body.get_data_position();
        body.write(&test_binder()).expect("binder");
        assert_eq!(body.get_data_position() - at, FLAT_BINDER_BYTES as i32);

        string(&mut body, "android.text");
        body.write(&VAL_STRING).expect("kind");
        string(&mut body, "after");
        assert!(body.marshal().is_err(), "the body holds objects");

        let b = Bundle {
            magic: BUNDLE_MAGIC,
            body: Body::new(body),
            has_intent: false,
        };
        let t = b.texts().expect("texts");
        assert_eq!(t.lost, None);
        let text = |key: &str| {
            t.entries
                .iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(text("android.title").as_deref(), Some("T"));
        assert_eq!(text("android.text").as_deref(), Some("after"));
        assert_eq!(t.entries.len(), 4);
        assert!(
            b.key_types()
                .contains("android.token=IBinder android.text=String")
        );
    }

    fn test_binder() -> binder::SpIBinder {
        use binder::binder_impl::{Binder, BorrowedParcel, TransactionCode};
        use binder::{BinderFeatures, Interface, declare_binder_interface};
        pub trait ITest: Interface {}
        declare_binder_interface! {
            ITest["atl.test.ITest"] {
                native: BnTest(on_transact),
                proxy: BpTest,
            }
        }
        fn on_transact(
            _: &dyn ITest,
            _: TransactionCode,
            _: &BorrowedParcel<'_>,
            _: &mut BorrowedParcel<'_>,
        ) -> std::result::Result<(), StatusCode> {
            Err(StatusCode::UNKNOWN_TRANSACTION)
        }
        impl ITest for BpTest {}
        impl ITest for Binder<BnTest> {}
        struct Token;
        impl Interface for Token {}
        impl ITest for Token {}
        BnTest::new_binder(Token, BinderFeatures::default()).as_binder()
    }
}
