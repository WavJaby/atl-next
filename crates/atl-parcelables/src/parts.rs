// SPDX-License-Identifier: AGPL-3.0-or-later
//! Parcel layouts the codecs share or embed without being AIDL parcelables themselves (base classes, values written in place), each from its AOSP writeToParcel / reader.
//! Paths in docs are below frameworks/base/core/java unless stated.

use std::sync::Arc;

use binder::{ParcelFileDescriptor, SpIBinder};

use crate::codecs::android::content::Intent::Intent;
use crate::codecs::android::content::IntentFilter::IntentFilter;
use crate::codecs::android::content::pm::ActivityInfo::ActivityInfo;
use crate::codecs::android::content::pm::ApplicationInfo::ApplicationInfo;
use crate::codecs::android::content::res::Configuration::Configuration;
use crate::codecs::android::os::Bundle::{Bundle, VAL_INTARRAY, r_bundle, w_bundle};
use crate::codecs::android::util::MergedConfiguration::MergedConfiguration;
use crate::parcel::*;

/// A parcel layout: written and read in the AOSP order.
pub trait Part: Sized {
    fn write(&self, p: &mut In<'_>) -> Result<()>;
    fn read(p: &In<'_>) -> Result<Self>;
}

/// Parcel.writeTypedObject: 1 + the value, or 0 for null.
pub fn w_typed<T: Part>(p: &mut In<'_>, v: &Option<T>) -> Result<()> {
    match v {
        None => w_present(p, false),
        Some(x) => {
            w_present(p, true)?;
            x.write(p)
        }
    }
}
/// Parcel.readTypedObject.
pub fn r_typed<T: Part>(p: &In<'_>) -> Result<Option<T>> {
    if r_present(p)? {
        T::read(p).map(Some)
    } else {
        Ok(None)
    }
}

/// Parcel.writeParcelable of `v` as class `class`: the class name and the body, or a null name alone.
pub fn w_parcelable<T: Part>(p: &mut In<'_>, class: &str, v: Option<&T>) -> Result<()> {
    w_class(p, v.map(|_| class))?;
    v.map_or(Ok(()), |v| v.write(p))
}
/// Parcel.readParcelable of class `class`; another class is refused as `what` (its body is unknown).
pub fn r_parcelable<T: Part>(p: &In<'_>, class: &str, what: &'static str) -> Result<Option<T>> {
    r_class(p, class, what)?.map(|()| T::read(p)).transpose()
}
/// [`r_parcelable`] of a field Java never leaves null: null is refused too.
pub fn r_parcelable_non_null<T: Part>(p: &In<'_>, class: &str, what: &'static str) -> Result<T> {
    r_parcelable(p, class, what)?.ok_or_else(|| crate::refuse(what))
}

/// Parcel.writeTypedList: -1 for null, else the count and each element as writeTypedObject.
pub fn w_typed_list<T: Part>(p: &mut In<'_>, v: &Option<Vec<Option<T>>>) -> Result<()> {
    match v {
        None => w_i32(p, -1),
        Some(list) => {
            w_i32(p, len_i32(list.len())?)?;
            list.iter().try_for_each(|e| w_typed(p, e))
        }
    }
}
/// Parcel.writeSparseArray of `int[]` values, i.e. `splitDependencies` (SparseArray<int[]>: split index -> its parents' indexes, built by SplitDependencyLoader.createDependenciesFromPackage for an isolated-splits package):
/// -1 for null, else the count and each key followed by writeValue(int[]) = VAL_INTARRAY and writeIntArray. Empty = null: AOSP never writes a size-0 array there (PackageImpl.toAppInfoWithoutState and
/// PackageInfoUtils.generateInstrumentationInfo set null for it).
pub fn w_sparse_int_arrays(p: &mut In<'_>, v: &[(i32, Vec<i32>)]) -> Result<()> {
    if v.is_empty() {
        return w_null(p);
    }
    w_i32(p, len_i32(v.len())?)?;
    v.iter().try_for_each(|(key, ints)| {
        w_i32(p, *key)?;
        w_i32(p, VAL_INTARRAY)?;
        w_i32(p, len_i32(ints.len())?)?;
        ints.iter().try_for_each(|x| w_i32(p, *x))
    })
}
/// Parcel.readSparseArray with `int[]` values: null and size 0 both read as empty; a value of another type (or a null `int[]`) is refused as `what`.
pub fn r_sparse_int_arrays(p: &In<'_>, what: &'static str) -> Result<Vec<(i32, Vec<i32>)>> {
    let n = r_i32(p)?;
    let mut out = Vec::new();
    for _ in 0..n.max(0) {
        let key = r_i32(p)?;
        if r_i32(p)? != VAL_INTARRAY {
            return Err(crate::refuse(what));
        }
        let ints = r_i32_array(p)?.ok_or_else(|| crate::refuse(what))?;
        out.push((key, ints));
    }
    Ok(out)
}

/// Parcel.createTypedArrayList.
pub fn r_typed_list<T: Part>(p: &In<'_>) -> Result<Option<Vec<Option<T>>>> {
    let n = r_i32(p)?;
    if n < 0 {
        return Ok(None);
    }
    (0..n).map(|_| r_typed(p)).collect::<Result<_>>().map(Some)
}

/// android.content.pm.SharedLibraryInfo (content/pm/SharedLibraryInfo.java writeToParcel :491-509 / SharedLibraryInfo(Parcel) :194-214): path, package name, the code paths (a presence int, then a String8 array),
/// name, version, type, declaringPackage, dependentPackages, dependencies (a typed list), isNative, optionalDependentPackages, certDigests. Not modelled, null only: declaringPackage (a VersionedPackage),
/// dependentPackages, optionalDependentPackages, certDigests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SharedLibraryInfo {
    pub path: Option<String>,
    pub package_name: Option<String>,
    pub code_paths: Option<Vec<Option<String>>>,
    pub name: Option<String>,
    pub version: i64,
    /// SharedLibraryInfo.TYPE_BUILTIN 0, TYPE_DYNAMIC 1, TYPE_STATIC 2, TYPE_SDK_PACKAGE 3
    pub kind: i32,
    pub dependencies: Option<Vec<Option<SharedLibraryInfo>>>,
    pub is_native: bool,
    /// optionalDependentPackages is written -1 (null) or 0 (empty): readParcelableList leaves an empty list for null, so a SharedLibraryInfo that was read from a parcel writes 0 here. No entries are modelled.
    pub empty_optional_dependents: bool,
}

impl Part for SharedLibraryInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.path)?;
        w_str8(p, &self.package_name)?;
        match &self.code_paths {
            Some(paths) => {
                w_i32(p, 1)?;
                w_str8_array(p, &Some(paths.clone()))?;
            }
            None => w_i32(p, 0)?,
        }
        w_str8(p, &self.name)?;
        w_i64(p, self.version)?;
        w_i32(p, self.kind)?;
        w_null(p)?; // declaringPackage: writeParcelable(null) is writeString(null)
        w_null(p)?; // dependentPackages: writeList(null)
        w_typed_list(p, &self.dependencies)?;
        w_bool(p, self.is_native)?;
        // optionalDependentPackages: writeParcelableList(null) or of an empty list
        w_i32(
            p,
            if self.empty_optional_dependents {
                0
            } else {
                -1
            },
        )?;
        w_null(p) // certDigests: writeStringList(null)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let path = r_str8(p)?;
        let package_name = r_str8(p)?;
        let code_paths = if r_i32(p)? != 0 {
            r_str8_array(p)?
        } else {
            None
        };
        let name = r_str8(p)?;
        let version = r_i64(p)?;
        let kind = r_i32(p)?;
        r_null(p, "android.content.pm.SharedLibraryInfo.declaringPackage")?;
        r_null(p, "android.content.pm.SharedLibraryInfo.dependentPackages")?;
        let dependencies = r_typed_list(p)?;
        let is_native = r_bool(p)?;
        let empty_optional_dependents = match r_i32(p)? {
            -1 => false,
            0 => true,
            _ => {
                return Err(crate::refuse(
                    "android.content.pm.SharedLibraryInfo.optionalDependentPackages",
                ));
            }
        };
        r_null(p, "android.content.pm.SharedLibraryInfo.certDigests")?;
        Ok(SharedLibraryInfo {
            path,
            package_name,
            code_paths,
            name,
            version,
            kind,
            dependencies,
            is_native,
            empty_optional_dependents,
        })
    }
}

/// Parcelling.BuiltIn.ForStringSet (com/android/internal/util/Parcelling.java): -1 for null, else the count and each String16. Readers turn an empty set into null, so empty = null here.
pub fn w_string_set(p: &mut In<'_>, v: &[Option<String>]) -> Result<()> {
    if v.is_empty() {
        return w_i32(p, -1);
    }
    w_i32(p, len_i32(v.len())?)?;
    v.iter().try_for_each(|s| w_str16(p, s))
}
pub fn r_string_set(p: &In<'_>) -> Result<Vec<Option<String>>> {
    let n = r_i32(p)?;
    (0..n.max(0)).map(|_| r_str16(p)).collect()
}

/// Parcelling.BuiltIn.ForBoolean: null 1, false 0, true -1.
pub fn w_opt_bool(p: &mut In<'_>, v: Option<bool>) -> Result<()> {
    w_i32(
        p,
        match v {
            None => 1,
            Some(false) => 0,
            Some(true) => -1,
        },
    )
}
pub fn r_opt_bool(p: &In<'_>) -> Result<Option<bool>> {
    match r_i32(p)? {
        1 => Ok(None),
        0 => Ok(Some(false)),
        -1 => Ok(Some(true)),
        _ => Err(binder::StatusCode::BAD_VALUE),
    }
}

/// TextUtils.writeToParcel / CHAR_SEQUENCE_CREATOR (android/text/TextUtils.java) of plain text: 1, then the String8. Writes plain text only.
pub fn w_char_sequence(p: &mut In<'_>, v: &Option<String>) -> Result<()> {
    w_i32(p, 1)?;
    w_str8(p, v)
}

/// CHAR_SEQUENCE_CREATOR (TextUtils.java:864-1017): kind, String8; a null string is null; kind 1 is plain text; any other kind is
/// Spanned: spans follow (see [`skip_spans`]). The text is returned, the spans are read past and dropped: callers take text.
pub fn r_char_sequence(p: &In<'_>) -> Result<Option<String>> {
    let kind = r_i32(p)?;
    let s = r_str8(p)?;
    if s.is_none() || kind == 1 {
        return Ok(s);
    }
    skip_spans(&mut ParcelWire(p))?;
    Ok(s)
}

/// One field of a ParcelableSpan payload: the writeToParcelInternal (or the Parcel constructor) of the span type, read in order.
#[derive(Clone, Copy)]
pub enum Field {
    /// int, boolean, byte.
    I32,
    /// float.
    F32,
    /// Parcel.writeString (String16).
    Str16,
    /// Parcel.writeString8.
    Str8,
    /// Parcel.writeStringArray: count (-1 null), then String16 each.
    StrArray16,
    /// Parcel.writeIntArray: count (-1 null), then the ints.
    IntArray,
    /// Parcel.writeStrongBinder: a flat object (no bytes in a Bundle body).
    Binder,
    /// Parcel.writeCharSequence = TextUtils.writeToParcel: a nested CharSequence.
    CharSeq,
    /// Parcel.writeParcelable: class name String16 (-1 null), then the fields when non-null.
    Parcelable(&'static [Field]),
    /// int presence (0 absent, else present), then the fields.
    Optional(&'static [Field]),
    /// LeakyTypefaceStorage.writeTypefaceToParcel: pid, typeface id. Read back as null in another process.
    Typeface,
    /// ColorStateList.writeToParcel: state count, a state's int array per state, then the colour int array.
    ColorStateList,
    /// A form not modelled: refused with the given name.
    Refused(&'static str),
}

/// Wire form of a ParcelableSpan payload by span type id (TextUtils.java:734-798 ids; the rows are each span's writeToParcelInternal
/// and its Parcel constructor, AOSP frameworks/base/core/java/android/text/style/*.java unless named). `None`: an id AOSP does not know
/// (TextUtils.java:1010 "bogus span encoding", a RuntimeException that is not defused). Shared by both CharSequence readers.
pub fn span_form(id: i32) -> Option<&'static [Field]> {
    use Field::*;
    Some(match id {
        1 => &[Str16],               // AlignmentSpan.Standard: Layout.Alignment name
        2 => &[I32],                 // ForegroundColorSpan: colour
        3 | 4 => &[F32],             // RelativeSizeSpan, ScaleXSpan: proportion
        5 | 6 | 14 | 15 | 31 => &[], // Strikethrough, Underline, Superscript, Subscript, NoWritingTools
        7 => &[I32, I32],            // StyleSpan: style, font weight adjustment
        8 => &[I32, I32, I32, I32],  // BulletSpan: gap width, wantColor, colour, bullet radius
        9 => &[I32, I32, I32],       // QuoteSpan: colour, stripe width, gap width
        10 => &[I32, I32],           // LeadingMarginSpan.Standard: first, rest
        11 => &[Str16],              // URLSpan: url
        12 => &[I32],                // BackgroundColorSpan: colour
        13 => &[Str16, Typeface],    // TypefaceSpan: family, typeface
        16 => &[I32, I32],           // AbsoluteSizeSpan: size, dip
        17 => &[
            // TextAppearanceSpan(Parcel): family, style, size, colour, link colour, typeface,
            Str16,
            I32,
            I32,
            Optional(&[ColorStateList]),
            Optional(&[ColorStateList]),
            Typeface,
            I32,
            Parcelable(&[Str8]),
            F32,
            F32,
            F32,
            I32, // font weight, locales (LocaleList: String8), shadow radius, dx, dy, colour,
            I32,
            I32,
            I32,
            F32,
            Str16,
            Str16, // elegant height (has, value), letter spacing (has, value), feature / variation settings
        ],
        18 => &[Str16, Str16], // Annotation: key, value
        19 => &[
            // SuggestionSpan: suggestions, flags, locale for compat, language tag, hash,
            StrArray16, I32, Str16, Str16,
            I32, // then easy / misspelled / auto-correction / grammar-error underline colour + thickness
            I32, F32, I32, F32, I32, F32, I32, F32,
        ],
        20 => &[I32],                        // SpellCheckSpan: in progress
        21 => &[I32],                        // SuggestionRangeSpan: background colour
        22 => &[Parcelable(&[Binder]), I32], // EasyEditSpan: PendingIntent (writeParcelable), delete enabled (writeByte)
        23 => &[Str8],                       // LocaleSpan: LocaleList (writeString8)
        24 => &[Str16, Refused("android.os.PersistableBundle (TtsSpan)")], // TtsSpan: type, args (PersistableBundle, not walked)
        25 => &[I32],        // AccessibilityClickableSpan: original clickable span id
        26 => &[Str16, I32], // AccessibilityURLSpan: URLSpan url, then its AccessibilityClickableSpan id
        27 => &[I32],        // LineBackgroundSpan.Standard: colour
        28 => &[I32],        // LineHeightSpan.Standard: height
        29 => &[CharSeq], // AccessibilityReplacementSpan: content description (writeCharSequence)
        30 => &[Parcelable(&[I32, I32, I32])], // LineBreakConfigSpan: LineBreakConfig (style, word style, hyphenation)
        _ => return None,
    })
}

/// The reads a span payload needs, from a Parcel or from a Bundle body's bytes (the same [`span_form`] table drives both).
pub trait SpanWire {
    fn int32(&mut self) -> Result<i32>;
    fn float32(&mut self) -> Result<()>;
    /// Returns whether the string is non-null.
    fn str16(&mut self) -> Result<bool>;
    fn str8(&mut self) -> Result<()>;
    fn str16_array(&mut self) -> Result<()>;
    fn int_array(&mut self) -> Result<()>;
    fn binder(&mut self) -> Result<()>;
    fn nested_char_sequence(&mut self) -> Result<()>;
}

/// The span loop of CHAR_SEQUENCE_CREATOR after the string (TextUtils.java:878-1000): per span its type id (0 ends), its payload,
/// then start, end, flags (readSpan, :1212). An unknown id is refused as AOSP refuses it.
pub fn skip_spans<W: SpanWire>(w: &mut W) -> Result<()> {
    loop {
        let id = w.int32()?;
        if id == 0 {
            return Ok(());
        }
        let form = span_form(id)
            .ok_or_else(|| crate::refuse("android.text.TextUtils (bogus span encoding)"))?;
        walk(w, form)?;
        for _ in 0..3 {
            w.int32()?;
        }
    }
}

fn walk<W: SpanWire>(w: &mut W, form: &[Field]) -> Result<()> {
    for f in form {
        match *f {
            Field::I32 => {
                w.int32()?;
            }
            Field::F32 => w.float32()?,
            Field::Str16 => {
                w.str16()?;
            }
            Field::Str8 => w.str8()?,
            Field::StrArray16 => w.str16_array()?,
            Field::IntArray => w.int_array()?,
            Field::Binder => w.binder()?,
            Field::CharSeq => w.nested_char_sequence()?,
            Field::Parcelable(inner) => {
                if w.str16()? {
                    walk(w, inner)?;
                }
            }
            Field::Optional(inner) => {
                if w.int32()? != 0 {
                    walk(w, inner)?;
                }
            }
            Field::Typeface => {
                w.int32()?;
                w.int32()?;
            }
            Field::ColorStateList => {
                let n = usize::try_from(w.int32()?)
                    .map_err(|_| crate::refuse("android.content.res.ColorStateList (count)"))?;
                for _ in 0..n {
                    w.int_array()?;
                }
                w.int_array()?;
            }
            Field::Refused(what) => return Err(crate::refuse(what)),
        }
    }
    Ok(())
}

/// A Parcel's reads for [`SpanWire`].
struct ParcelWire<'a, 'b>(&'a In<'b>);

impl SpanWire for ParcelWire<'_, '_> {
    fn int32(&mut self) -> Result<i32> {
        r_i32(self.0)
    }
    fn float32(&mut self) -> Result<()> {
        r_f32(self.0).map(drop)
    }
    fn str16(&mut self) -> Result<bool> {
        r_str16(self.0).map(|s| s.is_some())
    }
    fn str8(&mut self) -> Result<()> {
        r_str8(self.0).map(drop)
    }
    fn str16_array(&mut self) -> Result<()> {
        r_str16_array(self.0).map(drop)
    }
    fn int_array(&mut self) -> Result<()> {
        r_i32_array(self.0).map(drop)
    }
    fn binder(&mut self) -> Result<()> {
        r_binder(self.0).map(drop)
    }
    fn nested_char_sequence(&mut self) -> Result<()> {
        r_char_sequence(self.0).map(drop)
    }
}

/// android.graphics.Bitmap as Bitmap.writeToParcel writes it (hwui Bitmap.cpp writeToParcel / createFromParcel; Bitmap.java writeToParcel 2390-2402): the native part, then the gainmap flag and its Gainmap. Pixels are read past, not kept: an in-place blob by its length, an ashmem blob as its descriptor (closed on drop). `write` is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    pub width: i32,
    pub height: i32,
    pub gainmap: bool,
}

/// hwui ScopedParcel.h BlobType.
const BLOB_IN_PLACE: i32 = 0;
const BLOB_ASHMEM: i32 = 1;
/// Gainmap_writeToParcel: ratio min, ratio max, gamma, epsilon sdr, epsilon hdr (3 floats each), display ratio sdr and hdr (1 each); then the base image type (int32).
const GAINMAP_FLOATS: usize = 17;

impl Part for Bitmap {
    fn write(&self, _p: &mut In<'_>) -> Result<()> {
        Err(crate::refuse("android.graphics.Bitmap.write"))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        read_bitmap(p, false)
    }
}

/// `nested`: the contents of a gainmap. AOSP's Gainmap takes a plain Bitmap; contents with a gainmap of their own are refused, counted.
fn read_bitmap(p: &In<'_>, nested: bool) -> Result<Bitmap> {
    r_i32(p)?; // isMutable
    r_i32(p)?; // colorType
    r_i32(p)?; // alphaType
    r_bytes(p)?; // colour space (ScopedParcel::readData): null or its bytes
    let width = r_i32(p)?;
    let height = r_i32(p)?;
    r_i32(p)?; // rowBytes
    r_i32(p)?; // density
    r_i64(p)?; // sourceId
    match r_i32(p)? {
        BLOB_IN_PLACE => match r_bytes(p)? {
            Some(pixels) if !pixels.is_empty() => {}
            _ => return Err(crate::refuse("android.graphics.Bitmap.blob")),
        },
        BLOB_ASHMEM => {
            r_i32(p)?; // size
            let _fd: ParcelFileDescriptor = p.read()?;
        }
        _ => return Err(crate::refuse("android.graphics.Bitmap.blob")),
    }
    let gainmap = r_bool(p)?;
    if gainmap {
        if nested {
            return Err(crate::refuse("android.graphics.Gainmap.nested"));
        }
        read_gainmap(p)?;
    }
    Ok(Bitmap {
        width,
        height,
        gainmap,
    })
}

/// writeTypedObject(mGainmap): presence, then Gainmap.writeToParcel = presence + contents (a typed Bitmap), the floats, the base image type. A null on either presence is never written by AOSP: refused.
fn read_gainmap(p: &In<'_>) -> Result<()> {
    if !r_present(p)? {
        return Err(crate::refuse("android.graphics.Gainmap.null"));
    }
    if !r_present(p)? {
        return Err(crate::refuse("android.graphics.Gainmap.contents"));
    }
    read_bitmap(p, true)?;
    for _ in 0..GAINMAP_FLOATS {
        r_f32(p)?;
    }
    r_i32(p)?; // baseImageType
    Ok(())
}

/// android.graphics.Rect (frameworks/base/graphics/java/android/graphics/Rect.java writeToParcel / readFromParcel).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
impl Part for Rect {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.left)?;
        w_i32(p, self.top)?;
        w_i32(p, self.right)?;
        w_i32(p, self.bottom)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Rect {
            left: r_i32(p)?,
            top: r_i32(p)?,
            right: r_i32(p)?,
            bottom: r_i32(p)?,
        })
    }
}

/// android.os.storage.StorageVolume (os/storage/StorageVolume.java writeToParcel:546-565, StorageVolume(Parcel):158-175), field for field.
/// `owner` is a UserHandle written by writeParcelable: class name (String16), then the int handle; null is String16 -1. `uuid` is StorageManager.convert's string behind an int flag, kept as read: `Some(None)` (flag set, null string) is UUID_DEFAULT, convert(UUID_DEFAULT) = UUID_PRIVATE_INTERNAL = null.
/// The paths are non-null: `new File(null)` throws on the Java side, so a null path is refused and counted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StorageVolume {
    pub id: Option<String>,
    pub path: String,
    pub internal_path: String,
    pub description: Option<String>,
    pub primary: bool,
    pub removable: bool,
    pub emulated: bool,
    pub externally_managed: bool,
    pub allow_mass_storage: bool,
    pub max_file_size: i64,
    pub owner: Option<i32>,
    pub uuid: Option<Option<String>>,
    pub fs_uuid: Option<String>,
    pub state: Option<String>,
}
/// The class name writeParcelable writes for a UserHandle (android.os.UserHandle).
const USER_HANDLE: &str = "android.os.UserHandle";
impl Part for StorageVolume {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.id)?;
        w_str8(p, &Some(self.path.clone()))?;
        w_str8(p, &Some(self.internal_path.clone()))?;
        w_str8(p, &self.description)?;
        w_bool(p, self.primary)?;
        w_bool(p, self.removable)?;
        w_bool(p, self.emulated)?;
        w_bool(p, self.externally_managed)?;
        w_bool(p, self.allow_mass_storage)?;
        w_i64(p, self.max_file_size)?;
        match self.owner {
            None => w_null(p)?,
            Some(user) => {
                w_str16(p, &Some(USER_HANDLE.to_owned()))?;
                w_i32(p, user)?;
            }
        }
        match &self.uuid {
            None => w_bool(p, false)?,
            Some(uuid) => {
                w_bool(p, true)?;
                w_str8(p, uuid)?;
            }
        }
        w_str8(p, &self.fs_uuid)?;
        w_str8(p, &self.state)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        let id = r_str8(p)?;
        let path = r_str8(p)?.ok_or_else(|| crate::refuse("StorageVolume.path: null"))?;
        let internal_path =
            r_str8(p)?.ok_or_else(|| crate::refuse("StorageVolume.internalPath: null"))?;
        let description = r_str8(p)?;
        let primary = r_bool(p)?;
        let removable = r_bool(p)?;
        let emulated = r_bool(p)?;
        let externally_managed = r_bool(p)?;
        let allow_mass_storage = r_bool(p)?;
        let max_file_size = r_i64(p)?;
        let owner = match r_str16(p)? {
            None => None,
            Some(class) if class == USER_HANDLE => Some(r_i32(p)?),
            Some(_) => return Err(crate::refuse("StorageVolume.owner: not a UserHandle")),
        };
        let uuid = if r_bool(p)? { Some(r_str8(p)?) } else { None };
        let fs_uuid = r_str8(p)?;
        let state = r_str8(p)?;
        Ok(StorageVolume {
            id,
            path,
            internal_path,
            description,
            primary,
            removable,
            emulated,
            externally_managed,
            allow_mass_storage,
            max_file_size,
            owner,
            uuid,
            fs_uuid,
            state,
        })
    }
}

/// android.view.InsetsSource (view/InsetsSource.java writeToParcel:689-700, InsetsSource(Parcel):668-680): one inset source of an InsetsState, written as writeTypedObject inside it. Order:
/// id, type, frame, visibleFrame (presence, Rect), visible, flags, sideHint, boundingRects (writeTypedArray: -1 null or count, each element with its own presence). Every field is modelled.
/// A layout, not a codec: no .aidl declares InsetsSource (the converter takes codecs only for declared parcelables).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InsetsSource {
    pub id: i32,
    pub r#type: i32,
    pub frame: Rect,
    pub visible_frame: Option<Rect>,
    pub visible: bool,
    pub flags: i32,
    pub side_hint: i32,
    pub bounding_rects: Option<Vec<Option<Rect>>>,
}
impl Part for InsetsSource {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.id)?;
        w_i32(p, self.r#type)?;
        self.frame.write(p)?;
        w_typed(p, &self.visible_frame)?;
        w_bool(p, self.visible)?;
        w_i32(p, self.flags)?;
        w_i32(p, self.side_hint)?;
        w_typed_list(p, &self.bounding_rects)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(InsetsSource {
            id: r_i32(p)?,
            r#type: r_i32(p)?,
            frame: Rect::read(p)?,
            visible_frame: r_typed(p)?,
            visible: r_bool(p)?,
            flags: r_i32(p)?,
            side_hint: r_i32(p)?,
            bounding_rects: r_typed_list(p)?,
        })
    }
}

/// android.content.ComponentName (content/ComponentName.java): the static writeToParcel(ComponentName, Parcel) / readFromParcel(Parcel) pair, two String16s; a null name is a null package.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ComponentName {
    pub package: String,
    pub class: String,
}
pub fn w_component(p: &mut In<'_>, v: &Option<ComponentName>) -> Result<()> {
    match v {
        None => w_str16(p, &None),
        Some(c) => {
            w_str16(p, &Some(c.package.clone()))?;
            w_str16(p, &Some(c.class.clone()))
        }
    }
}
pub fn r_component(p: &In<'_>) -> Result<Option<ComponentName>> {
    let Some(package) = r_str16(p)? else {
        return Ok(None);
    };
    // ComponentName(Parcel) throws on a null class
    let class = r_str16(p)?.ok_or(binder::StatusCode::UNEXPECTED_NULL)?;
    Ok(Some(ComponentName { package, class }))
}

/// android.net.Uri (net/Uri.java writeToParcel(Parcel, Uri) / CREATOR): 0 for null, else the type int and String8. StringUri (1), OpaqueUri (2) and HierarchicalUri (3) all write toString() that way (Uri.java:520, :899, :1225); writing uses StringUri's type.
pub fn w_uri(p: &mut In<'_>, v: &Option<String>) -> Result<()> {
    match v {
        None => w_i32(p, 0),
        Some(_) => {
            w_i32(p, 1)?;
            w_str8(p, v)
        }
    }
}
pub fn r_uri(p: &In<'_>) -> Result<Option<String>> {
    match r_i32(p)? {
        0 => Ok(None),
        1..=3 => r_str8(p),
        _ => Err(crate::refuse("android.net.Uri (unknown type)")),
    }
}

/// Parcel.writeParcelable of a Uri: its concrete class name (null = none), then Uri.writeToParcel: the type id the class fixes and the String8 (Uri.java:520, :899, :1225).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParcelableUri {
    /// StringUri 1, OpaqueUri 2, HierarchicalUri 3
    pub kind: i32,
    pub uri: Option<String>,
}

const URI_CLASSES: [&str; 3] = [
    "android.net.Uri$StringUri",
    "android.net.Uri$OpaqueUri",
    "android.net.Uri$HierarchicalUri",
];

pub fn w_parcelable_uri(p: &mut In<'_>, v: &Option<ParcelableUri>) -> Result<()> {
    let Some(v) = v else { return w_class(p, None) };
    let class = usize::try_from(v.kind - 1)
        .ok()
        .and_then(|i| URI_CLASSES.get(i))
        .ok_or(binder::StatusCode::BAD_VALUE)?;
    w_class(p, Some(class))?;
    w_i32(p, v.kind)?;
    w_str8(p, &v.uri)
}
pub fn r_parcelable_uri(p: &In<'_>) -> Result<Option<ParcelableUri>> {
    let Some(class) = r_str16(p)? else {
        return Ok(None);
    };
    let kind = r_i32(p)?;
    let named = URI_CLASSES.iter().position(|c| *c == class);
    if named.and_then(|i| i32::try_from(i + 1).ok()) != Some(kind) {
        return Err(crate::refuse("android.net.Uri (unknown class)"));
    }
    Ok(Some(ParcelableUri {
        kind,
        uri: r_str8(p)?,
    }))
}

const BITMAP_CLASS: &str = "android.graphics.Bitmap";

/// Parcel.writeParcelable of a Bitmap: the class name (null = none), then Bitmap.writeToParcel. A present one is read past; writing it is refused (the Bitmap codec).
pub fn w_parcelable_bitmap(p: &mut In<'_>, v: &Option<Bitmap>) -> Result<()> {
    let Some(v) = v else { return w_class(p, None) };
    w_class(p, Some(BITMAP_CLASS))?;
    v.write(p)
}
pub fn r_parcelable_bitmap(p: &In<'_>) -> Result<Option<Bitmap>> {
    match r_class(p, BITMAP_CLASS, BITMAP_CLASS)? {
        Some(()) => Bitmap::read(p).map(Some),
        None => Ok(None),
    }
}

/// android.content.pm.PackageItemInfo (content/pm/PackageItemInfo.java writeToParcel / PackageItemInfo(Parcel)). No `PartialEq`: metaData is a Bundle, which has none (its body is a Parcel).
#[derive(Debug, Clone, Default)]
pub struct PackageItemInfo {
    pub name: Option<String>,
    pub package_name: Option<String>,
    pub label_res: i32,
    pub non_localized_label: Option<String>,
    pub icon: i32,
    pub logo: i32,
    /// writeBundle / readBundle; None = null (what a reader gets without GET_META_DATA).
    pub meta_data: Option<Bundle>,
    pub banner: i32,
    pub show_user_icon: i32,
    pub is_archived: bool,
}
impl Part for PackageItemInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.name)?;
        w_str8(p, &self.package_name)?;
        w_i32(p, self.label_res)?;
        w_char_sequence(p, &self.non_localized_label)?;
        w_i32(p, self.icon)?;
        w_i32(p, self.logo)?;
        w_bundle(p, &self.meta_data)?;
        w_i32(p, self.banner)?;
        w_i32(p, self.show_user_icon)?;
        w_bool(p, self.is_archived)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        let name = r_str8(p)?;
        let package_name = r_str8(p)?;
        let label_res = r_i32(p)?;
        let non_localized_label = r_char_sequence(p)?;
        let icon = r_i32(p)?;
        let logo = r_i32(p)?;
        let meta_data = r_bundle(p)?;
        Ok(PackageItemInfo {
            name,
            package_name,
            label_res,
            non_localized_label,
            icon,
            logo,
            meta_data,
            banner: r_i32(p)?,
            show_user_icon: r_i32(p)?,
            is_archived: r_bool(p)?,
        })
    }
}

/// android.content.pm.ComponentInfo (content/pm/ComponentInfo.java writeToParcel / ComponentInfo(Parcel)): PackageItemInfo, then the ApplicationInfo in place. The ApplicationInfo is shared, as AOSP's components hold one reference to it
/// (PackageInfoCommonUtils.generate): a change goes through `Arc::make_mut` or wraps a finished one.
#[derive(Debug, Clone, Default)]
pub struct ComponentInfo {
    pub item: PackageItemInfo,
    pub application_info: Arc<ApplicationInfo>,
    pub process_name: Option<String>,
    pub split_name: Option<String>,
    pub attribution_tags: Option<Vec<Option<String>>>,
    pub description_res: i32,
    pub enabled: bool,
    pub exported: bool,
    pub direct_boot_aware: bool,
}
impl Part for ComponentInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        self.item.write(p)?;
        self.application_info.write(p)?;
        w_str8(p, &self.process_name)?;
        w_str8(p, &self.split_name)?;
        w_str8_array(p, &self.attribution_tags)?;
        w_i32(p, self.description_res)?;
        w_bool(p, self.enabled)?;
        w_bool(p, self.exported)?;
        w_bool(p, self.direct_boot_aware)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ComponentInfo {
            item: PackageItemInfo::read(p)?,
            application_info: Arc::new(ApplicationInfo::read(p)?),
            process_name: r_str8(p)?,
            split_name: r_str8(p)?,
            attribution_tags: r_str8_array(p)?,
            description_res: r_i32(p)?,
            enabled: r_bool(p)?,
            exported: r_bool(p)?,
            direct_boot_aware: r_bool(p)?,
        })
    }
}

/// android.os.PatternMatcher (os/PatternMatcher.java writeToParcel :191 / PatternMatcher(Parcel)): mPattern (String16), mType, mParsedPattern (an int array).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PatternMatcher {
    pub pattern: Option<String>,
    pub kind: i32,
    pub parsed_pattern: Option<Vec<i32>>,
}
impl Part for PatternMatcher {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.pattern)?;
        w_i32(p, self.kind)?;
        w_i32_array(p, &self.parsed_pattern)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(PatternMatcher {
            pattern: r_str16(p)?,
            kind: r_i32(p)?,
            parsed_pattern: r_i32_array(p)?,
        })
    }
}

/// android.content.pm.PathPermission (content/pm/PathPermission.java writeToParcel :47 / PathPermission(Parcel) :53): the PatternMatcher, then the read and write permissions (String16).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PathPermission {
    pub pattern: PatternMatcher,
    pub read_permission: Option<String>,
    pub write_permission: Option<String>,
}
impl Part for PathPermission {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        self.pattern.write(p)?;
        w_str16(p, &self.read_permission)?;
        w_str16(p, &self.write_permission)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(PathPermission {
            pattern: PatternMatcher::read(p)?,
            read_permission: r_str16(p)?,
            write_permission: r_str16(p)?,
        })
    }
}

/// com.android.internal.pm.pkg.component.ParsedIntentInfoImpl (writeToParcel :114 / ParsedIntentInfoImpl(Parcel)): a parsed `<intent-filter>` -- flag byte (writeByte = an int; 0x1 hasDefault, 0x4 label present),
/// labelRes, the label (TextUtils.writeToParcel) when flagged, icon, the IntentFilter as writeTypedObject. ParsedComponentImpl.writeToParcel writes a component's list of them with writeTypedList.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedIntentInfo {
    pub has_default: bool,
    pub label_res: i32,
    pub non_localized_label: Option<String>,
    pub icon: i32,
    pub intent_filter: Option<IntentFilter>,
}
const INTENT_INFO_DEFAULT: i32 = 0x1;
const INTENT_INFO_LABEL: i32 = 0x4;
impl Part for ParsedIntentInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let label = self.non_localized_label.is_some();
        let default = if self.has_default {
            INTENT_INFO_DEFAULT
        } else {
            0
        };
        w_i32(p, default | if label { INTENT_INFO_LABEL } else { 0 })?;
        w_i32(p, self.label_res)?;
        if label {
            w_char_sequence(p, &self.non_localized_label)?;
        }
        w_i32(p, self.icon)?;
        w_typed(p, &self.intent_filter)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        // readByte: the int's low byte
        let flags = r_i32(p)? & 0xff;
        let label_res = r_i32(p)?;
        let non_localized_label = if flags & INTENT_INFO_LABEL != 0 {
            r_char_sequence(p)?
        } else {
            None
        };
        Ok(ParsedIntentInfo {
            has_default: flags & INTENT_INFO_DEFAULT != 0,
            label_res,
            non_localized_label,
            icon: r_i32(p)?,
            intent_filter: r_typed(p)?,
        })
    }
}

/// android.app.WindowConfiguration (app/WindowConfiguration.java writeToParcel / readFromParcel), in place inside Configuration.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowConfiguration {
    pub bounds: Rect,
    pub app_bounds: Option<Rect>,
    pub max_bounds: Rect,
    pub windowing_mode: i32,
    pub activity_type: i32,
    pub always_on_top: i32,
    pub rotation: i32,
    pub display_rotation: i32,
}
impl Part for WindowConfiguration {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        self.bounds.write(p)?;
        w_typed(p, &self.app_bounds)?;
        self.max_bounds.write(p)?;
        w_i32(p, self.windowing_mode)?;
        w_i32(p, self.activity_type)?;
        w_i32(p, self.always_on_top)?;
        w_i32(p, self.rotation)?;
        w_i32(p, self.display_rotation)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(WindowConfiguration {
            bounds: Rect::read(p)?,
            app_bounds: r_typed(p)?,
            max_bounds: Rect::read(p)?,
            windowing_mode: r_i32(p)?,
            activity_type: r_i32(p)?,
            always_on_top: r_i32(p)?,
            rotation: r_i32(p)?,
            display_rotation: r_i32(p)?,
        })
    }
}

/// android.window.ActivityWindowInfo (window/ActivityWindowInfo.java writeToParcel / ActivityWindowInfo(Parcel)).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityWindowInfo {
    pub is_embedded: bool,
    pub task_bounds: Rect,
    pub task_fragment_bounds: Rect,
}
impl Part for ActivityWindowInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_bool(p, self.is_embedded)?;
        self.task_bounds.write(p)?;
        self.task_fragment_bounds.write(p)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ActivityWindowInfo {
            is_embedded: r_bool(p)?,
            task_bounds: Rect::read(p)?,
            task_fragment_bounds: Rect::read(p)?,
        })
    }
}

/// android.app.servertransaction.LaunchActivityItem (app/servertransaction/LaunchActivityItem.java writeToParcel / LaunchActivityItem(Parcel)), the body after ClientTransaction's class name.
/// Not modelled, null only: state (Bundle), persistentState (PersistableBundle), pendingResults, pendingNewIntents, sceneTransitionInfo, profilerInfo. No `PartialEq` (its Intent has none).
#[derive(Debug, Clone, Default)]
pub struct LaunchActivityItem {
    pub activity_token: Option<SpIBinder>,
    pub ident: i32,
    pub cur_config: Option<Configuration>,
    pub override_config: Option<Configuration>,
    pub device_id: i32,
    pub referrer: Option<String>,
    pub voice_interactor: Option<SpIBinder>,
    pub proc_state: i32,
    pub is_forward: bool,
    pub assist_token: Option<SpIBinder>,
    pub activity_client_controller: Option<SpIBinder>,
    pub shareable_activity_token: Option<SpIBinder>,
    pub launched_from_bubble: bool,
    pub task_fragment_token: Option<SpIBinder>,
    pub initial_caller_info_access_token: Option<SpIBinder>,
    pub activity_window_info: Option<ActivityWindowInfo>,
    pub intent: Option<Intent>,
    pub info: Option<ActivityInfo>,
}
impl Part for LaunchActivityItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_i32(p, self.ident)?;
        w_typed(p, &self.cur_config)?;
        w_typed(p, &self.override_config)?;
        w_i32(p, self.device_id)?;
        w_str16(p, &self.referrer)?;
        w_binder(p, &self.voice_interactor)?;
        w_i32(p, self.proc_state)?;
        w_null(p)?; // state
        w_null(p)?; // persistentState
        w_null(p)?; // pendingResults
        w_null(p)?; // pendingNewIntents
        w_present(p, false)?; // sceneTransitionInfo
        w_bool(p, self.is_forward)?;
        w_present(p, false)?; // profilerInfo
        w_binder(p, &self.assist_token)?;
        w_binder(p, &self.activity_client_controller)?;
        w_binder(p, &self.shareable_activity_token)?;
        w_bool(p, self.launched_from_bubble)?;
        w_binder(p, &self.task_fragment_token)?;
        w_binder(p, &self.initial_caller_info_access_token)?;
        w_typed(p, &self.activity_window_info)?;
        w_typed(p, &self.intent)?;
        w_typed(p, &self.info)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        let activity_token = r_binder(p)?;
        let ident = r_i32(p)?;
        let cur_config = r_typed(p)?;
        let override_config = r_typed(p)?;
        let device_id = r_i32(p)?;
        let referrer = r_str16(p)?;
        let voice_interactor = r_binder(p)?;
        let proc_state = r_i32(p)?;
        r_null(p, "android.app.servertransaction.LaunchActivityItem.state")?;
        r_null(
            p,
            "android.app.servertransaction.LaunchActivityItem.persistentState",
        )?;
        r_null(
            p,
            "android.app.servertransaction.LaunchActivityItem.pendingResults",
        )?;
        r_null(
            p,
            "android.app.servertransaction.LaunchActivityItem.pendingNewIntents",
        )?;
        r_absent(
            p,
            "android.app.servertransaction.LaunchActivityItem.sceneTransitionInfo",
        )?;
        let is_forward = r_bool(p)?;
        r_absent(
            p,
            "android.app.servertransaction.LaunchActivityItem.profilerInfo",
        )?;
        Ok(LaunchActivityItem {
            activity_token,
            ident,
            cur_config,
            override_config,
            device_id,
            referrer,
            voice_interactor,
            proc_state,
            is_forward,
            assist_token: r_binder(p)?,
            activity_client_controller: r_binder(p)?,
            shareable_activity_token: r_binder(p)?,
            launched_from_bubble: r_bool(p)?,
            task_fragment_token: r_binder(p)?,
            initial_caller_info_access_token: r_binder(p)?,
            activity_window_info: r_typed(p)?,
            intent: r_typed(p)?,
            info: r_typed(p)?,
        })
    }
}

/// android.app.servertransaction.ResumeActivityItem (ResumeActivityItem.java writeToParcel: ActivityTransactionItem's activity token, then mProcState, mIsForward and
/// mShouldSendCompatFakeFocus), the body after ClientTransaction's class name. Its token is a strong binder; the item is not a codec of its own (ClientTransaction holds it).
#[derive(Debug, Clone, Default)]
pub struct ResumeActivityItem {
    pub activity_token: Option<SpIBinder>,
    /// ActivityManager.ProcessState; -1 (PROCESS_STATE_UNKNOWN) when the item does not update the process state.
    pub proc_state: i32,
    pub is_forward: bool,
    pub should_send_compat_fake_focus: bool,
}
impl Part for ResumeActivityItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_i32(p, self.proc_state)?;
        w_bool(p, self.is_forward)?;
        w_bool(p, self.should_send_compat_fake_focus)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ResumeActivityItem {
            activity_token: r_binder(p)?,
            proc_state: r_i32(p)?,
            is_forward: r_bool(p)?,
            should_send_compat_fake_focus: r_bool(p)?,
        })
    }
}

/// android.app.servertransaction.ActivityRelaunchItem (ActivityRelaunchItem.java writeToParcel): the token, the pending results and new intents (typed lists; only null modelled: AOSP sends them only when resumed, and a resumed record holds neither, see activity_stack), the
/// MergedConfiguration and ActivityWindowInfo as typed objects, the config changes, preserveWindow. The body after ClientTransaction's class name.
#[derive(Debug, Clone, Default)]
pub struct ActivityRelaunchItem {
    pub activity_token: Option<SpIBinder>,
    pub config: Option<MergedConfiguration>,
    pub activity_window_info: Option<ActivityWindowInfo>,
    pub config_changes: i32,
    pub preserve_window: bool,
}

impl Part for ActivityRelaunchItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_null(p)?;
        w_null(p)?;
        w_typed(p, &self.config)?;
        w_typed(p, &self.activity_window_info)?;
        w_i32(p, self.config_changes)?;
        w_bool(p, self.preserve_window)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let activity_token = r_binder(p)?;
        r_null(p, "ActivityRelaunchItem.mPendingResults")?;
        r_null(p, "ActivityRelaunchItem.mPendingNewIntents")?;
        Ok(ActivityRelaunchItem {
            activity_token,
            config: r_typed(p)?,
            activity_window_info: r_typed(p)?,
            config_changes: r_i32(p)?,
            preserve_window: r_bool(p)?,
        })
    }
}

/// android.app.servertransaction.ConfigurationChangeItem (ConfigurationChangeItem.java:63-66 writeToParcel): the process's new global Configuration as a typed object (non-null on read), then the device id.
/// The body after ClientTransaction's class name; the item is not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct ConfigurationChangeItem {
    pub configuration: Configuration,
    /// mDeviceId: Context.DEVICE_ID_DEFAULT (0) for the default device
    pub device_id: i32,
}
impl Part for ConfigurationChangeItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_typed(p, &Some(self.configuration.clone()))?;
        w_i32(p, self.device_id)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        let configuration = r_typed(p)?.ok_or_else(|| {
            crate::refuse(
                "android.app.servertransaction.ConfigurationChangeItem.mConfiguration (null)",
            )
        })?;
        Ok(ConfigurationChangeItem {
            configuration,
            device_id: r_i32(p)?,
        })
    }
}

/// android.app.servertransaction.ActivityConfigurationChangeItem (ActivityConfigurationChangeItem.java:79-89 writeToParcel): the ActivityTransactionItem's token, then the
/// Configuration and the ActivityWindowInfo as typed objects. The body after ClientTransaction's class name; the item is not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct ActivityConfigurationChangeItem {
    pub activity_token: Option<SpIBinder>,
    /// the activity's override configuration (AOSP: mergedOverrideConfiguration)
    pub configuration: Option<Configuration>,
    pub activity_window_info: Option<ActivityWindowInfo>,
}
impl Part for ActivityConfigurationChangeItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_typed(p, &self.configuration)?;
        w_typed(p, &self.activity_window_info)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ActivityConfigurationChangeItem {
            activity_token: r_binder(p)?,
            configuration: r_typed(p)?,
            activity_window_info: r_typed(p)?,
        })
    }
}

/// android.app.servertransaction.PauseActivityItem (PauseActivityItem.java:84-89 writeToParcel): the ActivityTransactionItem's token, then finished, userLeaving, dontReport and autoEnteringPip as booleans.
/// The body after ClientTransaction's class name; the item is not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct PauseActivityItem {
    pub activity_token: Option<SpIBinder>,
    pub finished: bool,
    pub user_leaving: bool,
    pub dont_report: bool,
    pub auto_entering_pip: bool,
}
impl Part for PauseActivityItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_bool(p, self.finished)?;
        w_bool(p, self.user_leaving)?;
        w_bool(p, self.dont_report)?;
        w_bool(p, self.auto_entering_pip)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(PauseActivityItem {
            activity_token: r_binder(p)?,
            finished: r_bool(p)?,
            user_leaving: r_bool(p)?,
            dont_report: r_bool(p)?,
            auto_entering_pip: r_bool(p)?,
        })
    }
}

/// android.app.servertransaction.StopActivityItem (StopActivityItem.java:62-63: no writeToParcel of its own): the ActivityTransactionItem's token alone.
/// The body after ClientTransaction's class name; the item is not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct StopActivityItem {
    pub activity_token: Option<SpIBinder>,
}
impl Part for StopActivityItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(StopActivityItem {
            activity_token: r_binder(p)?,
        })
    }
}

/// android.app.servertransaction.DestroyActivityItem (DestroyActivityItem.java:73-75 writeToParcel): the token, then finished.
/// The body after ClientTransaction's class name; the item is not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct DestroyActivityItem {
    pub activity_token: Option<SpIBinder>,
    pub finished: bool,
}
impl Part for DestroyActivityItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_bool(p, self.finished)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(DestroyActivityItem {
            activity_token: r_binder(p)?,
            finished: r_bool(p)?,
        })
    }
}

/// android.app.servertransaction.StartActivityItem (StartActivityItem.java:63-65 writeToParcel): the token, then the SceneTransitionInfo as a typed object. Only null is modelled
/// (flag 0), as LaunchActivityItem does. The body after ClientTransaction's class name; the item is not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct StartActivityItem {
    pub activity_token: Option<SpIBinder>,
}
impl Part for StartActivityItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_present(p, false) // sceneTransitionInfo
    }
    fn read(p: &In<'_>) -> Result<Self> {
        let activity_token = r_binder(p)?;
        r_absent(
            p,
            "android.app.servertransaction.StartActivityItem.sceneTransitionInfo",
        )?;
        Ok(StartActivityItem { activity_token })
    }
}

/// com.android.internal.content.ReferrerIntent (ReferrerIntent.java:46-56): the Intent's own body (super.writeToParcel), then mReferrer (writeString = String16) and mCallerToken.
#[derive(Debug, Clone, Default)]
pub struct ReferrerIntent {
    pub intent: Intent,
    pub referrer: Option<String>,
    pub caller_token: Option<SpIBinder>,
}
impl Part for ReferrerIntent {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        self.intent.write(p)?;
        w_str16(p, &self.referrer)?;
        w_binder(p, &self.caller_token)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ReferrerIntent {
            intent: Intent::read(p)?,
            referrer: r_str16(p)?,
            caller_token: r_binder(p)?,
        })
    }
}

/// android.app.servertransaction.NewIntentItem (NewIntentItem.java:77-89): the token (ActivityTransactionItem.java:105-112), mResume, then mIntents as writeTypedList / createTypedArrayList.
/// The body after ClientTransaction's class name.
#[derive(Debug, Clone, Default)]
pub struct NewIntentItem {
    pub activity_token: Option<SpIBinder>,
    pub resume: bool,
    pub intents: Option<Vec<Option<ReferrerIntent>>>,
}
impl Part for NewIntentItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_bool(p, self.resume)?;
        w_typed_list(p, &self.intents)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(NewIntentItem {
            activity_token: r_binder(p)?,
            resume: r_bool(p)?,
            intents: r_typed_list(p)?,
        })
    }
}

/// android.app.ResultInfo (ResultInfo.java:66-77 writeToParcel): mResultWho (writeString), mRequestCode, mResultCode, mData (a presence int, then the Intent's body), mCallerToken (a strong binder).
/// Embedded in ActivityResultItem's list, not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct ResultInfo {
    pub result_who: Option<String>,
    pub request_code: i32,
    pub result_code: i32,
    pub data: Option<Intent>,
    pub caller_token: Option<SpIBinder>,
}
impl Part for ResultInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.result_who)?;
        w_i32(p, self.request_code)?;
        w_i32(p, self.result_code)?;
        w_typed(p, &self.data)?;
        w_binder(p, &self.caller_token)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ResultInfo {
            result_who: r_str16(p)?,
            request_code: r_i32(p)?,
            result_code: r_i32(p)?,
            data: r_typed(p)?,
            caller_token: r_binder(p)?,
        })
    }
}

/// android.app.servertransaction.ActivityResultItem (ActivityResultItem.java:86-89 writeToParcel): the ActivityTransactionItem's token, then mResultInfoList (writeTypedList).
/// The body after ClientTransaction's class name; the item is not a codec of its own.
#[derive(Debug, Clone, Default)]
pub struct ActivityResultItem {
    pub activity_token: Option<SpIBinder>,
    pub result_infos: Option<Vec<Option<ResultInfo>>>,
}
impl Part for ActivityResultItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.activity_token)?;
        w_typed_list(p, &self.result_infos)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ActivityResultItem {
            activity_token: r_binder(p)?,
            result_infos: r_typed_list(p)?,
        })
    }
}

/// android.view.Display.Mode (Display.java:2695 writeToParcel / Mode(Parcel)): a nested class of DisplayInfo, not an AIDL parcelable, so a Part here and no codec file.
/// Its arrays are the Java ones (`createFloatArray` / `createIntArray`): null is -1, which Mode's constructor never produces.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayMode {
    pub mode_id: i32,
    pub width: i32,
    pub height: i32,
    pub peak_refresh_rate: f32,
    pub vsync_rate: f32,
    pub is_synthetic: bool,
    pub alternative_refresh_rates: Option<Vec<f32>>,
    pub supported_hdr_types: Option<Vec<i32>>,
}
impl Part for DisplayMode {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.mode_id)?;
        w_i32(p, self.width)?;
        w_i32(p, self.height)?;
        w_f32(p, self.peak_refresh_rate)?;
        w_f32(p, self.vsync_rate)?;
        w_bool(p, self.is_synthetic)?;
        w_f32_array(p, &self.alternative_refresh_rates)?;
        w_i32_array(p, &self.supported_hdr_types)
    }
    fn read(p: &In<'_>) -> Result<Self> {
        Ok(DisplayMode {
            mode_id: r_i32(p)?,
            width: r_i32(p)?,
            height: r_i32(p)?,
            peak_refresh_rate: r_f32(p)?,
            vsync_rate: r_f32(p)?,
            is_synthetic: r_bool(p)?,
            alternative_refresh_rates: r_f32_array(p)?,
            supported_hdr_types: r_i32_array(p)?,
        })
    }
}

// DomainVerificationUtils (core/java/android/content/pm/verify/domain/DomainVerificationUtils.java writeHostMap / readHostMap / writeHostSet / readHostSet :43-170), the host collections of the domain verification parcelables.
// A bool "target size exceeded" (the collection estimated bytes, 2 per char + 12 each, past STRINGS_TARGET_BYTE_SIZE = 1 MiB), then the collection inline, or as a blob of it when exceeded; the blob form is refused both ways (counted): a package manifest domains are far under the limit.
// The map is Parcel.writeMap (the count, then writeValue(key), writeValue(value): VAL_STRING 0 + String16, VAL_INTEGER 1 + int); the set is the count then each String16.
// Parcel.VAL_STRING / VAL_INTEGER.
const VAL_STRING: i32 = 0;
const VAL_INTEGER: i32 = 1;
/// DomainVerificationUtils.STRINGS_TARGET_BYTE_SIZE.
const STRINGS_TARGET_BYTE_SIZE: usize = 1024 * 1024;

fn estimated_bytes(hosts: impl Iterator<Item = usize>) -> usize {
    hosts.map(|chars| chars * 2 + 12).sum()
}

fn check_size<'a>(hosts: impl Iterator<Item = &'a String>, what: &'static str) -> Result<()> {
    if estimated_bytes(hosts.map(|h| h.chars().count())) > STRINGS_TARGET_BYTE_SIZE {
        return Err(crate::refuse(what));
    }
    Ok(())
}

fn r_exceeded(p: &In<'_>, what: &'static str) -> Result<()> {
    if r_bool(p)? {
        return Err(crate::refuse(what));
    }
    Ok(())
}

/// writeHostMap of a `Map<String, Integer>`, in the order given (an ArrayMap's).
pub fn w_host_map(p: &mut In<'_>, map: &[(String, i32)]) -> Result<()> {
    const WHAT: &str =
        "android.content.pm.verify.domain.DomainVerificationUtils.writeHostMap (blob form)";
    check_size(map.iter().map(|(k, _)| k), WHAT)?;
    w_bool(p, false)?;
    w_i32(p, len_i32(map.len())?)?;
    for (host, state) in map {
        w_i32(p, VAL_STRING)?;
        w_str16(p, &Some(host.clone()))?;
        w_i32(p, VAL_INTEGER)?;
        w_i32(p, *state)?;
    }
    Ok(())
}

/// readHostMap: only String keys with Integer values are a host map.
pub fn r_host_map(p: &In<'_>) -> Result<Vec<(String, i32)>> {
    const WHAT: &str =
        "android.content.pm.verify.domain.DomainVerificationUtils.readHostMap (blob form)";
    r_exceeded(p, WHAT)?;
    let n = r_i32(p)?;
    (0..n.max(0))
        .map(|_| {
            if r_i32(p)? != VAL_STRING {
                return Err(crate::refuse(
                    "android.content.pm.verify.domain host map key (not a String)",
                ));
            }
            let host = r_str16(p)?.unwrap_or_default();
            if r_i32(p)? != VAL_INTEGER {
                return Err(crate::refuse(
                    "android.content.pm.verify.domain host map value (not an Integer)",
                ));
            }
            Ok((host, r_i32(p)?))
        })
        .collect()
}

/// writeHostSet.
pub fn w_host_set(p: &mut In<'_>, set: &[String]) -> Result<()> {
    const WHAT: &str =
        "android.content.pm.verify.domain.DomainVerificationUtils.writeHostSet (blob form)";
    check_size(set.iter(), WHAT)?;
    w_bool(p, false)?;
    w_i32(p, len_i32(set.len())?)?;
    set.iter().try_for_each(|h| w_str16(p, &Some(h.clone())))
}

/// readHostSet: a null set (-1) reads as an empty one, as DomainSet's callers see no difference (the service takes `getDomains()` of a non-null set).
pub fn r_host_set(p: &In<'_>) -> Result<Vec<String>> {
    const WHAT: &str =
        "android.content.pm.verify.domain.DomainVerificationUtils.readHostSet (blob form)";
    r_exceeded(p, WHAT)?;
    let n = r_i32(p)?;
    (0..n.max(0))
        .map(|_| Ok(r_str16(p)?.unwrap_or_default()))
        .collect()
}
