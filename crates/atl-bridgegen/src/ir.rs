// SPDX-License-Identifier: AGPL-3.0-or-later
//! The C-ABI IR: one view per arch, every size/align/offset as clang computed it for that arch.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

/// One interface (a header) seen from every requested arch.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Interface {
    pub name: String,
    /// Header path relative to the upstream source tree.
    pub header: String,
    /// View label -> that target's view. The label is the arches.toml arch; when one arch is seen from
    /// both sides (glibc host and bionic guest), the caller tells them apart, e.g. `guest-x86_64`.
    pub arches: BTreeMap<String, ArchView>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ArchView {
    /// clang target triple the view was computed for.
    pub triple: String,
    /// Records (structs) defined by the interface's header, by tag name.
    pub records: BTreeMap<String, Record>,
    /// Complete records the interface reaches (a `Ty::Opaque` name, at any depth) that another header defines (`union sigval`, `struct sockaddr`), laid out as `records`. Never printed: a crossing compares two views' layouts by it where a name says nothing (sigval is 4 bytes on arm, 8 on x86_64).
    pub foreign: BTreeMap<String, Record>,
    /// Functions declared by the interface's header.
    pub functions: BTreeMap<String, Signature>,
    /// Those of `functions` declared weak: bionic marks API newer than a caller's minimum level so, and
    /// callers test the function's address before calling it (libbase unique_fd.h and fdsan).
    pub weak: BTreeSet<String>,
    /// Integer constants: the header's enumerators, its `const` integer variables (C++ `constexpr`;
    /// a class member as `<record>::<name>`), plus the object-like macros the caller asked for, each as
    /// clang evaluated it for this target (ioctl numbers embed sizes, so they are per arch).
    pub constants: BTreeMap<String, Constant>,
    /// String constants: requested object-like macros that are string literals (`PROP_DIRNAME`) and
    /// `const char[]` variables, named as `constants` are.
    pub strings: BTreeMap<String, String>,
    /// Typedefs the interface declares: name -> the type it names (`prop_info` -> opaque struct).
    pub typedefs: BTreeMap<String, Ty>,
    /// `#include` directives of the parsed file, in order, as written (`<stdint.h>`).
    pub includes: Vec<String>,
    /// Function-like macros the interface's files define, as written (`NAME(args) body`).
    pub function_macros: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Record {
    pub kind: RecordKind,
    pub size: u64,
    pub align: u64,
    /// `__attribute__((packed))`: fields may sit below their natural alignment.
    pub packed: bool,
    /// `__attribute__((aligned(n)))`: alignment raised above the natural one.
    pub aligned: bool,
    /// Declaration order. An anonymous member (`union { ... };`) is a field named `anon<i>` whose
    /// record is `<parent>_anon<i>`; an unnamed type of a named field is `<parent>_<field>`.
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Struct,
    Union,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Constant {
    /// Always `Ty::Int`.
    pub ty: Ty,
    /// Two's-complement bits of the value, truncated to the type's width.
    pub bits: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Field {
    pub name: String,
    /// Byte offset; of a bit-field, its storage unit's (a `ty`-sized unit at a multiple of that size).
    pub offset: u64,
    pub ty: Ty,
    /// A bit-field's place in its storage unit; `None` for an ordinary field. Unnamed bit-fields
    /// (`int : 0`) only pad and are not fields.
    pub bits: Option<BitField>,
}

/// A bit-field inside its storage unit, as clang lays it out (Itanium / SysV, little-endian: bit 0 is the
/// unit's least significant bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BitField {
    /// Bits below the field within the unit.
    pub shift: u32,
    pub width: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Signature {
    pub ret: Ty,
    pub params: Vec<Ty>,
    pub variadic: bool,
}

/// A C type; widths are this arch's. Typedef names are kept (`Typedef`) for printers that write C;
/// layout and identity questions look through them (`resolved`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ty {
    Void,
    Bool,
    Int {
        bits: u32,
        signed: bool,
        /// The builtin type: same bits are distinct types to C++ (`long` / `long long` on LP64, plain
        /// `char` / `signed char`), so a printed declaration must name this one.
        c: CInt,
    },
    Float {
        bits: u32,
    },
    Pointer {
        /// This arch's pointer width.
        bits: u32,
        pointee: Box<Ty>,
        /// `const` pointee.
        is_const: bool,
        nullability: Nullability,
    },
    /// A C++ reference (`T&`, `T&&`): passed and stored as a pointer of this arch's width.
    Reference {
        bits: u32,
        pointee: Box<Ty>,
        /// `const` referent.
        is_const: bool,
    },
    /// A record defined by this interface, by value.
    Record {
        name: String,
    },
    /// A record defined elsewhere (or never): only usable behind a pointer.
    Opaque {
        name: String,
        /// `struct` or `union`: C names the type by it.
        record: RecordKind,
    },
    Function(Box<Signature>),
    Array {
        elem: Box<Ty>,
        len: u64,
    },
    /// A typedef name as written (`uint32_t`, `prop_info`) and the type it stands for.
    Typedef {
        name: String,
        ty: Box<Ty>,
    },
}

impl Ty {
    /// The type behind any typedef names.
    pub fn resolved(&self) -> &Ty {
        match self {
            Ty::Typedef { ty, .. } => ty.resolved(),
            t => t,
        }
    }
}

/// C builtin integer types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CInt {
    Char,
    SignedChar,
    UnsignedChar,
    Short,
    UnsignedShort,
    Int,
    UnsignedInt,
    Long,
    UnsignedLong,
    LongLong,
    UnsignedLongLong,
    Int128,
    UnsignedInt128,
    Char16,
    Char32,
    /// signedness per target (`Ty::Int::signed`): AAPCS makes it unsigned, x86_64 signed
    WChar,
}

impl CInt {
    /// The type's C spelling.
    pub fn c_name(self) -> &'static str {
        match self {
            CInt::Char => "char",
            CInt::SignedChar => "signed char",
            CInt::UnsignedChar => "unsigned char",
            CInt::Short => "short",
            CInt::UnsignedShort => "unsigned short",
            CInt::Int => "int",
            CInt::UnsignedInt => "unsigned int",
            CInt::Long => "long",
            CInt::UnsignedLong => "unsigned long",
            CInt::LongLong => "long long",
            CInt::UnsignedLongLong => "unsigned long long",
            CInt::Int128 => "__int128",
            CInt::UnsignedInt128 => "unsigned __int128",
            CInt::Char16 => "char16_t",
            CInt::Char32 => "char32_t",
            CInt::WChar => "wchar_t",
        }
    }

    /// Suffix that gives an integer literal this type, where C has one.
    pub fn literal_suffix(self) -> Option<&'static str> {
        match self {
            CInt::Int => Some(""),
            CInt::UnsignedInt => Some("U"),
            CInt::Long => Some("L"),
            CInt::UnsignedLong => Some("UL"),
            CInt::LongLong => Some("LL"),
            CInt::UnsignedLongLong => Some("ULL"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Nullability {
    NonNull,
    Nullable,
    Unspecified,
}
