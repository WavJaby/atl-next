// SPDX-License-Identifier: AGPL-3.0-or-later
//! Backend: a C header declaring a chosen part of an interface for code built against another C library
//! (bionic-only API for glibc builds). Prints the functions and constants asked for, the interface's
//! typedefs and forward declarations they use, and the standard headers their other types come from --
//! none of the source's own includes or `sys/cdefs.h` macros unless the caller keeps them (`Kept`: an
//! API whose callers rely on what its header brings in). Needs no include at all when only builtin types
//! are used and nothing is kept, so such a header can be force-included without running libc headers
//! early.
//!
//! A typedef naming an anonymous record of the interface (`typedef struct { … } android_dlextinfo;`) is
//! printed with its definition -- callers build it -- followed by static asserts of clang's size, alignment
//! and offsets in the source's view: field types are printed by name (`off64_t`), so a host typedef of
//! another width fails the caller's compile instead of shifting a field.
//!
//! Linkage: a function the source declares at file scope is printed `extern "C"`, whatever the source's language (the exports are C symbols); one it declares in a namespace (`android::egl_get_init_count`) keeps the namespace and C++ linkage, printed after the `extern "C"` block, so its callers link against the mangled name the source's callers expect.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use anyhow::{Context, Result, bail, ensure};

use crate::ir::{ArchView, Constant, Interface, Nullability, RecordKind, Ty};

/// Standard C / POSIX / Khronos typedef names and the header that declares each; the printer includes these
/// instead of the source's own includes. A typedef from outside the interface that is not listed fails.
const STD_TYPEDEFS: &[(&str, &str)] = &[
    // AOSP libEGL's private/EGL/display.h
    ("EGLDisplay", "EGL/egl.h"),
    ("size_t", "stddef.h"),
    ("ptrdiff_t", "stddef.h"),
    ("wchar_t", "stddef.h"),
    ("int8_t", "stdint.h"),
    ("int16_t", "stdint.h"),
    ("int32_t", "stdint.h"),
    ("int64_t", "stdint.h"),
    ("uint8_t", "stdint.h"),
    ("uint16_t", "stdint.h"),
    ("uint32_t", "stdint.h"),
    ("uint64_t", "stdint.h"),
    ("intptr_t", "stdint.h"),
    ("uintptr_t", "stdint.h"),
    ("intmax_t", "stdint.h"),
    ("uintmax_t", "stdint.h"),
    ("ssize_t", "sys/types.h"),
    ("off_t", "sys/types.h"),
    ("off64_t", "sys/types.h"),
    ("pid_t", "sys/types.h"),
    ("uid_t", "sys/types.h"),
    ("gid_t", "sys/types.h"),
    ("mode_t", "sys/types.h"),
    ("pthread_t", "sys/types.h"),
    ("va_list", "stdarg.h"),
    ("FILE", "stdio.h"),
];

/// What a printed header keeps of its source as written, for callers relying on it.
#[derive(Default)]
pub struct Kept<'a> {
    /// Includes of the source, as written (`<android/log.h>`, whose `ANDROID_LOG_*` async_safe/log.h's
    /// callers pass), printed in the
    /// source's order before the printer's own; one the source lacks fails. A `"…"` one resolves through
    /// the caller's include path: the printed header's own directory holds only generated files.
    pub includes: &'a [&'a str],
    /// Function-like macros of the source (`async_safe_fatal`), printed as it defines them.
    pub macros: &'a [&'a str],
    /// Typedefs of the interface callers use that no printed function names (`android_mallopt_leak_info_t`).
    pub types: &'a [&'a str],
    /// Tagged records of the interface callers read by layout (`pt_regs`), printed as `struct x { … };` with
    /// layout asserts.
    pub records: &'a [&'a str],
}

/// The header text: `functions` and `constants` (integer or string macros, enumerators) of `arch`'s view,
/// and what `kept` keeps of the source.
pub fn header(
    iface: &Interface,
    arch: &str,
    functions: &[&str],
    constants: &[&str],
    kept: &Kept,
) -> Result<String> {
    let view = iface
        .arches
        .get(arch)
        .with_context(|| format!("{}: no view for {arch}", iface.name))?;
    let mut p = Printer {
        view,
        includes: BTreeSet::new(),
        typedefs: Vec::new(),
        forwards: BTreeSet::new(),
        asserts: Vec::new(),
    };
    let mut decls = String::new();
    // namespace -> its functions' declarations, C++ linkage (front `namespaced_functions`)
    let mut scoped: BTreeMap<&str, String> = BTreeMap::new();
    for f in functions {
        let sig = view
            .functions
            .get(*f)
            .with_context(|| format!("{}: no function {f}", iface.header))?;
        let (ns, name) = match f.rsplit_once("::") {
            Some((ns, name)) => (Some(ns), name),
            None => (None, *f),
        };
        let text = p
            .decl(&Ty::Function(Box::new(sig.clone())), false, name)
            .with_context(|| (*f).to_owned())?;
        let into = match ns {
            Some(ns) => scoped.entry(ns).or_default(),
            None => &mut decls,
        };
        // weak as bionic declares it: callers test the address, which -Wpointer-bool-conversion flags on a strong one
        let weak = if view.weak.contains(*f) {
            " __attribute__((__weak__))"
        } else {
            ""
        };
        writeln!(into, "{text}{weak};")?;
    }
    for t in kept.types {
        let target = view
            .typedefs
            .get(*t)
            .with_context(|| format!("{}: no typedef {t}", iface.header))?;
        p.typedef(t, target).with_context(|| (*t).to_owned())?;
    }
    for r in kept.records {
        let text = p.definition(r, true).with_context(|| (*r).to_owned())?;
        p.typedefs.push(Typedef {
            name: format!("struct {r}"),
            text,
            target: Ty::Record {
                name: (*r).to_owned(),
            },
        });
    }
    let mut defines = String::new();
    for c in constants {
        let value = match (view.constants.get(*c), view.strings.get(*c)) {
            (Some(k), _) => literal(k).with_context(|| (*c).to_owned())?,
            (None, Some(s)) => string_literal(s),
            (None, None) => bail!("{}: no constant {c}", iface.header),
        };
        writeln!(defines, "#define {c} {value}")?;
    }
    for m in kept.macros {
        let def = view
            .function_macros
            .get(*m)
            .with_context(|| format!("{}: no function-like macro {m}", iface.header))?;
        writeln!(defines, "#define {def}")?;
    }

    let mut out = format!(
        "// generated by atl-bridgegen from {} for {arch} ({}), do not edit\n#pragma once\n",
        iface.header, view.triple
    );
    for i in kept.includes {
        ensure!(
            view.includes.iter().any(|s| s == i),
            "{}: kept include {i} is not one of the source's",
            iface.header
        );
    }
    // as written: `<name>` or `"name"`
    let mut includes: Vec<String> = view
        .includes
        .iter()
        .filter(|i| kept.includes.contains(&i.as_str()))
        .cloned()
        .collect();
    let own: Vec<String> = p
        .includes
        .iter()
        .map(|i| format!("<{i}>"))
        .filter(|i| !includes.contains(i))
        .collect();
    includes.extend(own);
    if !includes.is_empty() {
        out.push('\n');
        for i in includes {
            writeln!(out, "#include {i}")?;
        }
    }
    // the extern "C" block; `out` again below
    let (head, mut out) = (out, String::new());
    // `typedef struct x x;` declares `struct x` itself
    let typedef_records: BTreeSet<&str> = p
        .typedefs
        .iter()
        .filter_map(|t| match t.target.resolved() {
            Ty::Opaque { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let forwards: Vec<&(RecordKind, String)> = p
        .forwards
        .iter()
        .filter(|(_, n)| !typedef_records.contains(n.as_str()))
        .collect();
    if !p.typedefs.is_empty() || !forwards.is_empty() {
        out.push('\n');
    }
    for (kind, name) in forwards {
        writeln!(out, "{} {name};", keyword(*kind))?;
    }
    for t in &p.typedefs {
        writeln!(out, "{}", t.text)?;
    }
    if !p.asserts.is_empty() {
        // C++ and C11 spell it differently; clang accepts each only as an extension in the other
        for (open, kw) in [
            ("#ifdef __cplusplus", "static_assert"),
            ("#else", "_Static_assert"),
        ] {
            writeln!(out, "{open}")?;
            for a in &p.asserts {
                writeln!(
                    out,
                    "{kw}({a}, \"{}: layout differs from the source's\");",
                    iface.header
                )?;
            }
        }
        writeln!(out, "#endif")?;
    }
    if !defines.is_empty() {
        out.push('\n');
        out.push_str(&defines);
    }
    if !decls.is_empty() {
        out.push('\n');
        out.push_str(&decls);
    }
    let (block, mut out) = (out, head);
    // a header of namespaced functions only has no C part
    if !block.is_empty() || scoped.is_empty() {
        write!(
            out,
            "\n#ifdef __cplusplus\nextern \"C\" {{\n#endif\n{block}\n#ifdef __cplusplus\n}}\n#endif\n"
        )?;
    }
    // C++ only, as its source: a C includer fails here rather than link against a mangled name
    for (ns, text) in scoped {
        write!(out, "\nnamespace {ns} {{\n{text}}}\n")?;
    }
    Ok(out)
}

struct Printer<'a> {
    view: &'a ArchView,
    /// Standard headers the printed types need.
    includes: BTreeSet<&'static str>,
    /// Interface typedefs, dependencies before users.
    typedefs: Vec<Typedef>,
    /// Records used behind pointers, declared incomplete.
    forwards: BTreeSet<(RecordKind, String)>,
    /// Layout conditions of the records printed with their definition (`sizeof(x) == 56`).
    asserts: Vec<String>,
}

struct Typedef {
    name: String,
    /// `typedef …;`
    text: String,
    target: Ty,
}

impl Printer<'_> {
    /// `ty` declaring `inner` (a name, or a declarator built so far); `konst`: the type itself is const.
    fn decl(&mut self, ty: &Ty, konst: bool, inner: &str) -> Result<String> {
        let base = |s: &str| words(&[if konst { "const" } else { "" }, s, inner]);
        Ok(match ty {
            Ty::Typedef { name, ty: target } => {
                self.typedef(name, target)?;
                base(name)
            }
            Ty::Void => base("void"),
            Ty::Bool => {
                self.includes.insert("stdbool.h");
                base("bool")
            }
            Ty::Int { c, .. } => base(c.c_name()),
            Ty::Float { bits } => {
                bail!("{bits}-bit float: the C printer does not name float types yet")
            }
            Ty::Opaque { name, record: kind } => {
                self.forwards.insert((*kind, name.clone()));
                base(&format!("{} {name}", keyword(*kind)))
            }
            Ty::Record { name } => {
                bail!("record {name} by value: the C printer declares records only behind pointers")
            }
            Ty::Reference { .. } => bail!("C has no references"),
            Ty::Pointer {
                pointee,
                is_const,
                nullability,
                ..
            } => {
                let null = match nullability {
                    Nullability::NonNull => "_Nonnull",
                    Nullability::Nullable => "_Nullable",
                    Nullability::Unspecified => "",
                };
                let ptr = words(&["*", if konst { "const" } else { "" }, null, inner]);
                let ptr = if matches!(pointee.as_ref(), Ty::Function(_) | Ty::Array { .. }) {
                    format!("({ptr})")
                } else {
                    ptr
                };
                // a pointer to an interface record names it incomplete
                if let Ty::Record { name } = pointee.as_ref() {
                    let kind = self
                        .view
                        .records
                        .get(name)
                        .map_or(RecordKind::Struct, |r| r.kind);
                    self.forwards.insert((kind, name.clone()));
                    return Ok(words(&[
                        if *is_const { "const" } else { "" },
                        &format!("{} {name}", keyword(kind)),
                        &ptr,
                    ]));
                }
                self.decl(pointee, *is_const, &ptr)?
            }
            Ty::Function(sig) => {
                let mut params = sig
                    .params
                    .iter()
                    .map(|p| self.decl(p, false, ""))
                    .collect::<Result<Vec<_>>>()?;
                if sig.variadic {
                    params.push("...".to_owned());
                }
                let params = if params.is_empty() {
                    "void".to_owned()
                } else {
                    params.join(", ")
                };
                self.decl(&sig.ret, false, &format!("{inner}({params})"))?
            }
            Ty::Array { elem, len } => self.decl(elem, konst, &format!("{inner}[{len}]"))?,
        })
    }

    /// Records the typedef `name`: declared by the interface -> printed once; else a standard header.
    fn typedef(&mut self, name: &str, target: &Ty) -> Result<()> {
        if self.typedefs.iter().any(|t| t.name == name) {
            return Ok(());
        }
        if self.view.typedefs.contains_key(name) {
            // typedefs the target uses come out first
            let text = match target {
                Ty::Record { name: record } if record == name => self.definition(name, false)?,
                _ => format!("typedef {};", self.decl(target, false, name)?),
            };
            self.typedefs.push(Typedef {
                name: name.to_owned(),
                text,
                target: target.clone(),
            });
            return Ok(());
        }
        let header = STD_TYPEDEFS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, h)| *h)
            .with_context(|| format!("typedef {name} comes from outside the interface and is not a standard type (STD_TYPEDEFS)"))?;
        self.includes.insert(header);
        Ok(())
    }

    /// The definition of record `name` and its layout asserts: `typedef struct { fields } name;` for the
    /// anonymous record a typedef names, `struct name { fields };` when `tagged`. Attributes are not
    /// printed, so a packed or over-aligned record fails.
    fn definition(&mut self, name: &str, tagged: bool) -> Result<String> {
        let view = self.view;
        let record = view
            .records
            .get(name)
            .with_context(|| format!("{name} names no record of the interface"))?;
        ensure!(
            !record.packed && !record.aligned,
            "{name}: the C printer prints no record attributes (packed / aligned)"
        );
        ensure!(
            record.fields.iter().all(|f| f.bits.is_none()),
            "{name}: the C printer prints no bit-fields"
        );
        let kw = keyword(record.kind);
        let (mut text, ty) = if tagged {
            (format!("{kw} {name} {{\n"), format!("{kw} {name}"))
        } else {
            (format!("typedef {kw} {{\n"), name.to_owned())
        };
        for f in &record.fields {
            let field = self
                .decl(&f.ty, false, &f.name)
                .with_context(|| format!("{name}.{}", f.name))?;
            writeln!(text, "  {field};")?;
        }
        if tagged {
            text.push_str("};");
        } else {
            write!(text, "}} {name};")?;
        }
        self.asserts
            .push(format!("sizeof({ty}) == {}", record.size));
        self.asserts
            .push(format!("__alignof__({ty}) == {}", record.align));
        for f in &record.fields {
            self.asserts.push(format!(
                "__builtin_offsetof({ty}, {}) == {}",
                f.name, f.offset
            ));
        }
        Ok(text)
    }
}

fn keyword(kind: RecordKind) -> &'static str {
    match kind {
        RecordKind::Struct => "struct",
        RecordKind::Union => "union",
    }
}

/// Non-empty words joined by single spaces.
fn words(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|w| !w.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The constant as a C literal of its own type.
fn literal(c: &Constant) -> Result<String> {
    let Ty::Int {
        bits,
        signed,
        c: cint,
    } = c.ty
    else {
        bail!("constant of non-integer type {:?}", c.ty);
    };
    // types without a suffix are narrower than int and promote to it in any expression
    let suffix = cint.literal_suffix().unwrap_or("");
    if !signed {
        return Ok(format!("{}{suffix}", c.bits));
    }
    let shift = 64 - bits;
    let v = ((c.bits << shift) as i64) >> shift;
    Ok(if v < 0 {
        format!("({v}{suffix})")
    } else {
        format!("{v}{suffix}")
    })
}

fn string_literal(s: &str) -> String {
    let mut out = String::from("\"");
    for b in s.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\{b:03o}")),
        }
    }
    out.push('"');
    out
}
