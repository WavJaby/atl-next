// SPDX-License-Identifier: AGPL-3.0-or-later
//! libclang front end: one source parsed once per target -> that arch's view. Every size, alignment,
//! offset and constant value is clang's, never computed here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clang::diagnostic::Severity;
use clang::source::File;
use clang::{
    Clang, Entity, EntityKind, EvaluationResult, Index, Linkage, StorageClass, TranslationUnit,
    Type, TypeKind, Unsaved,
};

use crate::ir::{
    ArchView, BitField, CInt, Constant, Field, Nullability, Record, RecordKind, Signature, Ty,
};

/// One target to parse the source for.
pub struct Target {
    /// arches.toml key.
    pub arch: String,
    /// clang target triple.
    pub triple: String,
    /// Further compiler arguments: include directories, `-nostdlibinc` for a non-host sysroot.
    pub args: Vec<String>,
}

/// Language the source is parsed as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    /// GNU C11, as AOSP builds C: strict C hides POSIX types (siginfo_t) in glibc headers.
    C,
    /// GNU C++23: bionic's C++-only layouts (prop_area.h) include `<stdatomic.h>` next to `<atomic>`,
    /// which libc++ accepts only from C++23; layouts do not depend on the dialect.
    Cxx,
}

/// What to parse and which of its declarations form the interface.
pub struct Source<'a> {
    /// File parsed as the translation unit; its declarations belong to the interface.
    pub path: &'a Path,
    pub lang: Lang,
    /// Further files whose declarations belong to the interface (the headers a C++ source keeps its
    /// types in); each must be included by `path`.
    pub also: &'a [PathBuf],
    /// Object-like macros to evaluate: a name, or a `*` glob over the macros the interface's files
    /// define. Integer ones become constants, string literals strings; a name that is neither, or a
    /// glob matching nothing, fails.
    pub macros: &'a [&'a str],
}

impl<'a> Source<'a> {
    /// A C header, nothing else owned.
    pub fn c(path: &'a Path, macros: &'a [&'a str]) -> Self {
        Source {
            path,
            lang: Lang::C,
            also: &[],
            macros,
        }
    }
}

/// libclang allows one `Clang` per process at a time.
static CLANG: Mutex<()> = Mutex::new(());

/// Prefix of the probe variables that evaluate requested macros; nothing in a C header uses it.
const MACRO_PROBE: &str = "__atl_bridgegen_macro_";

/// A `Clang` for this thread. clang-sys loads libclang per thread once its `runtime` feature is on, and bindgen turns that feature on for the whole build (pipewire-sys's bindings, plan A0), so each thread loads it before `Clang::new`.
fn new_clang() -> Result<Clang> {
    if !clang_sys::is_loaded() {
        clang_sys::load().map_err(|e| anyhow!("libclang: {e}"))?;
    }
    Clang::new().map_err(|e| anyhow!("libclang: {e}"))
}

/// The source's records, functions, typedefs and constants as each target sees them.
pub fn parse(src: &Source, targets: &[Target]) -> Result<BTreeMap<String, ArchView>> {
    let _one_at_a_time = CLANG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let clang = new_clang()?;
    let index = Index::new(&clang, false, false);
    targets
        .iter()
        .map(|t| {
            let view = parse_one(&index, src, t)
                .with_context(|| format!("{} for {}", src.path.display(), t.triple))?;
            Ok((t.arch.clone(), view))
        })
        .collect()
}

/// The file clang includes for `#include <name>` with these arguments: asks the compiler's own search
/// rules (e.g. where the distro keeps libc++), never a path of ours.
pub fn resolve_include(lang: Lang, target: &Target, name: &str) -> Result<PathBuf> {
    let _one_at_a_time = CLANG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let clang = new_clang()?;
    let index = Index::new(&clang, false, false);
    let probe = std::env::temp_dir().join(match lang {
        Lang::C => "__atl_bridgegen_include.c",
        Lang::Cxx => "__atl_bridgegen_include.cc",
    });
    let tu = index
        .parser(&probe)
        .arguments(&args(lang, target)?)
        .unsaved(&[Unsaved::new(&probe, format!("#include <{name}>\n"))])
        .detailed_preprocessing_record(true)
        .parse()
        .map_err(|e| anyhow!("libclang could not parse the include probe: {e:?}"))?;
    errors(&tu).with_context(|| format!("resolving <{name}>"))?;
    tu.get_entity()
        .get_children()
        .iter()
        .find(|e| e.get_kind() == EntityKind::InclusionDirective)
        .and_then(Entity::get_file)
        .map(|f| f.get_path())
        .with_context(|| format!("<{name}> resolved to no file"))
}

/// What `#include <name>` alone brings in for one target.
#[derive(Debug, Default)]
pub struct Probe {
    /// The file `<name>` resolves to; `None`: the target has no such header (nothing is read then).
    pub file: Option<PathBuf>,
    /// The header's own `#error`, when it refuses this target (bionic's `time64.h` on LP64); nothing
    /// is read then either.
    pub refused: Option<String>,
    /// Every file the include reaches, itself included.
    pub files: BTreeMap<PathBuf, Reached>,
}

impl Probe {
    /// The target has the header and can include it.
    pub fn usable(&self) -> bool {
        self.file.is_some() && self.refused.is_none()
    }
}

/// One file a probe reaches.
#[derive(Debug, Default)]
pub struct Reached {
    /// Its include directives taken in the probe, also those an include guard then skipped.
    pub includes: Vec<Include>,
    /// Identifiers it declares (functions, variables, typedefs, enumerators, macros) and the tags it
    /// defines, as `struct x` / `union x` / `enum x`.
    pub names: BTreeSet<String>,
    /// Its macro definitions as written (`NAME body`, `NAME(args) body`), by name.
    pub macros: BTreeMap<String, String>,
    /// Functions it declares with C++ language linkage: C++ probes only, outside any linkage
    /// specification, not `static` (internal linkage has no language linkage that matters). A C header
    /// meant for C++ callers declares none (`__BEGIN_DECLS`); `extern "C++"` ones are deliberate.
    pub cxx_linkage: BTreeSet<String>,
    /// Parameter names of the function declarations it holds: byte offset of the name -> name. A macro defined empty leaves such a name harmless in a prototype (shape.rs `HostText::clashes`); every other use of it still clashes.
    pub params: BTreeMap<usize, String>,
}

/// One include directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Include {
    /// As written, without the delimiters.
    pub name: String,
    /// `<name>`, not `"name"`.
    pub angled: bool,
    pub file: PathBuf,
}

/// `#include <name>` alone, per name, for one target: what each brings in. Fails on clang errors in an
/// existing header -- each must compile on its own -- unless every error is an `#error` directive: the
/// header refusing the target (`Probe::refused`).
pub fn probe_includes(
    lang: Lang,
    target: &Target,
    names: &[&str],
) -> Result<BTreeMap<String, Probe>> {
    let _one_at_a_time = CLANG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let clang = new_clang()?;
    let index = Index::new(&clang, false, false);
    let path = probe_path(lang, "__atl_bridgegen_probe");
    // file contents for macro definitions, shared by the probes
    let mut texts = BTreeMap::new();
    let mut out = BTreeMap::new();
    for name in names {
        let text = format!("#if __has_include(<{name}>)\n#include <{name}>\n#endif\n");
        let tu = index
            .parser(&path)
            .arguments(&args(lang, target)?)
            .unsaved(&[Unsaved::new(&path, text)])
            .skip_function_bodies(true)
            .detailed_preprocessing_record(true)
            .parse()
            .map_err(|e| anyhow!("libclang could not parse the probe of <{name}>: {e:?}"))?;
        let one = match refusal(&tu).with_context(|| format!("<{name}> for {}", target.triple))? {
            Some(msg) => Probe {
                file: included(&tu, &path)?.first().map(File::get_path),
                refused: Some(msg),
                files: BTreeMap::new(),
            },
            None => probe(&tu, &path, lang, &mut texts)?,
        };
        out.insert((*name).to_owned(), one);
    }
    Ok(out)
}

/// `#include <name>` alone, per name, for one target: the clang errors (`file:line: text`), none for a
/// header that compiles.
pub fn include_errors(
    lang: Lang,
    target: &Target,
    names: &[&str],
) -> Result<BTreeMap<String, Vec<String>>> {
    let units: Vec<String> = names.iter().map(|n| format!("#include <{n}>\n")).collect();
    let errs = source_errors(lang, target, &units)?;
    Ok(names.iter().map(|n| (*n).to_owned()).zip(errs).collect())
}

/// Each source text compiled as its own unit for one target: its clang errors (`file:line: text`).
pub fn source_errors(lang: Lang, target: &Target, units: &[String]) -> Result<Vec<Vec<String>>> {
    let _one_at_a_time = CLANG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let clang = new_clang()?;
    let index = Index::new(&clang, false, false);
    let path = probe_path(lang, "__atl_bridgegen_errors");
    units
        .iter()
        .map(|text| {
            let tu = index
                .parser(&path)
                .arguments(&args(lang, target)?)
                .unsaved(&[Unsaved::new(&path, text)])
                .skip_function_bodies(true)
                .parse()
                .map_err(|e| anyhow!("libclang could not parse {text:?}: {e:?}"))?;
            Ok(error_lines(&tu))
        })
        .collect()
}

/// The files the probe unit's main file includes.
fn included<'tu>(tu: &'tu TranslationUnit, main: &Path) -> Result<Vec<File<'tu>>> {
    let main = tu.get_file(main).context("probe: no main file")?;
    Ok(main
        .get_includes()
        .iter()
        .filter_map(Entity::get_file)
        .collect())
}

/// `None` without errors; the messages when every error is an `#error` directive; fails otherwise.
fn refusal(tu: &TranslationUnit) -> Result<Option<String>> {
    let errs: Vec<_> = tu
        .get_diagnostics()
        .into_iter()
        .filter(|d| matches!(d.get_severity(), Severity::Error | Severity::Fatal))
        .collect();
    if errs.is_empty() {
        return Ok(None);
    }
    let directive = |d: &clang::diagnostic::Diagnostic| {
        let loc = d.get_location().get_file_location();
        let Some(file) = loc.file else { return false };
        std::fs::read_to_string(file.get_path()).is_ok_and(|text| {
            text.lines()
                .nth(loc.line.saturating_sub(1) as usize)
                .is_some_and(|l| {
                    l.trim_start()
                        .strip_prefix('#')
                        .is_some_and(|rest| rest.trim_start().starts_with("error"))
                })
        })
    };
    if errs.iter().all(directive) {
        let msgs: Vec<String> = errs.iter().map(|d| d.get_text()).collect();
        return Ok(Some(msgs.join("; ")));
    }
    errors(tu).map(|()| None)
}

/// Where each `<name>` resolves for one target, without reading the headers (they need not compile on
/// their own); names the target lacks are absent.
pub fn resolve_includes(
    lang: Lang,
    target: &Target,
    names: &[&str],
) -> Result<BTreeMap<String, PathBuf>> {
    let _one_at_a_time = CLANG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let clang = new_clang()?;
    let index = Index::new(&clang, false, false);
    let path = probe_path(lang, "__atl_bridgegen_resolve");
    let text: String = names
        .iter()
        .map(|n| format!("#if __has_include(<{n}>)\n#include <{n}>\n#endif\n"))
        .collect();
    let tu = index
        .parser(&path)
        .arguments(&args(lang, target)?)
        .unsaved(&[Unsaved::new(&path, text)])
        .single_file_parse(true)
        .detailed_preprocessing_record(true)
        .parse()
        .map_err(|e| anyhow!("libclang could not parse the resolve probe: {e:?}"))?;
    let main = tu.get_file(&path).context("resolve probe: no main file")?;
    let mut out = BTreeMap::new();
    for inc in main.get_includes() {
        if let (Some(name), Some(file)) = (inc.get_name(), inc.get_file()) {
            out.insert(name, file.get_path());
        }
    }
    Ok(out)
}

fn probe_path(lang: Lang, stem: &str) -> PathBuf {
    std::env::temp_dir().join(match lang {
        Lang::C => format!("{stem}.c"),
        Lang::Cxx => format!("{stem}.cc"),
    })
}

/// The probe unit's include graph from its main file, and what each reached file declares.
fn probe(
    tu: &TranslationUnit,
    main: &Path,
    lang: Lang,
    texts: &mut BTreeMap<PathBuf, String>,
) -> Result<Probe> {
    let roots = included(tu, main)?;
    let mut out = Probe {
        file: roots.first().map(File::get_path),
        refused: None,
        files: BTreeMap::new(),
    };
    let mut todo = roots;
    while let Some(f) = todo.pop() {
        let path = f.get_path();
        if out.files.contains_key(&path) {
            continue;
        }
        let mut reached = Reached::default();
        for e in f.get_includes() {
            let (Some(name), Some(file)) = (e.get_name(), e.get_file()) else {
                continue;
            };
            reached.includes.push(Include {
                name,
                angled: is_angled(&e),
                file: file.get_path(),
            });
            todo.push(file);
        }
        out.files.insert(path, reached);
    }
    // C has no linkage specifications: every function there has C linkage
    declared(&tu.get_entity(), lang == Lang::Cxx, &mut out, texts)?;
    Ok(out)
}

/// A declaration carrying `__attribute__((weak))` spelled in it (bionic writes `__attribute__((__weak__))` after
/// `__INTRODUCED_IN`); libclang exposes the attribute only as an unexposed one, so its tokens tell. A weak attribute
/// hidden in a macro is not seen.
fn is_weak(decl: &Entity) -> bool {
    decl.get_children().iter().any(|a| {
        a.get_kind() == EntityKind::UnexposedAttr
            && a.get_range().is_some_and(|r| {
                r.tokenize()
                    .iter()
                    .any(|t| matches!(t.get_spelling().as_str(), "weak" | "__weak__"))
            })
    })
}

/// `<name>`, not `"name"`: the directive's own tokens.
fn is_angled(directive: &Entity) -> bool {
    directive
        .get_range()
        .is_some_and(|r| r.tokenize().iter().any(|tok| tok.get_spelling() == "<"))
}

/// Macro definition `e` in `path` as written (`NAME body`, `NAME(args) body`). `texts`: file contents
/// read so far.
fn macro_text(e: &Entity, path: &Path, texts: &mut BTreeMap<PathBuf, String>) -> Result<String> {
    let name = e.get_name().context("unnamed macro")?;
    let range = e.get_range().context("macro definition without a range")?;
    if !texts.contains_key(path) {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        texts.insert(path.to_path_buf(), text);
    }
    let text = &texts[path];
    let offset = |l: clang::source::SourceLocation| l.get_file_location().offset as usize;
    let start = offset(range.get_start());
    // the range ends at the start of the last token; the text, at that token's end
    let end = range
        .tokenize()
        .last()
        .map_or(start, |t| offset(t.get_range().get_end()));
    let def = text
        .get(start..end)
        .with_context(|| format!("{}: macro {name} out of range", path.display()))?;
    Ok(def.to_owned())
}

/// Names `parent`'s children declare, into the reached file each is declared in; `extern "C"` blocks
/// looked into. `cxx_linkage`: a function child gets C++ language linkage (C++ unit, `parent` outside
/// every linkage specification). `texts`: file contents read so far, for macro definitions.
fn declared(
    parent: &Entity,
    cxx_linkage: bool,
    out: &mut Probe,
    texts: &mut BTreeMap<PathBuf, String>,
) -> Result<()> {
    for e in parent.get_children() {
        let kind = e.get_kind();
        if kind == EntityKind::LinkageSpec {
            declared(&e, false, out, texts)?;
            continue;
        }
        let Some(path) = e
            .get_location()
            .and_then(|l| l.get_file_location().file)
            .map(|f| f.get_path())
        else {
            continue;
        };
        let Some(reached) = out.files.get_mut(&path) else {
            continue;
        };
        match kind {
            EntityKind::MacroDefinition => {
                let name = e.get_name().context("unnamed macro")?;
                let def = macro_text(&e, &path, texts)?;
                reached.macros.insert(name.clone(), def);
                reached.names.insert(name);
            }
            EntityKind::EnumDecl => {
                for c in e.get_children() {
                    if c.get_kind() == EntityKind::EnumConstantDecl {
                        reached.names.extend(c.get_name());
                    }
                }
                if e.is_definition() && !e.is_anonymous() {
                    reached
                        .names
                        .extend(e.get_name().map(|n| format!("enum {n}")));
                }
            }
            EntityKind::StructDecl | EntityKind::UnionDecl => {
                if e.is_definition() && !e.is_anonymous() {
                    let k = if kind == EntityKind::UnionDecl {
                        "union"
                    } else {
                        "struct"
                    };
                    reached
                        .names
                        .extend(e.get_name().map(|n| format!("{k} {n}")));
                }
            }
            EntityKind::FunctionDecl => {
                reached.names.extend(e.get_name());
                if cxx_linkage && e.get_storage_class() != Some(StorageClass::Static) {
                    reached.cxx_linkage.extend(e.get_name());
                }
                // parameter names by offset in this file; a name a macro expansion spells is located at the expansion, which spells the macro, not the name
                for p in e.get_arguments().unwrap_or_default() {
                    let (Some(name), Some(at)) = (p.get_name(), p.get_location()) else {
                        continue;
                    };
                    let at = at.get_file_location();
                    if at.file.as_ref().is_some_and(|f| f.get_path() == path) {
                        reached.params.insert(at.offset as usize, name);
                    }
                }
            }
            EntityKind::VarDecl | EntityKind::TypedefDecl => {
                reached.names.extend(e.get_name());
            }
            _ => {}
        }
    }
    Ok(())
}

fn args(lang: Lang, t: &Target) -> Result<Vec<String>> {
    let (x, std) = match lang {
        Lang::C => ("c", "-std=gnu11"),
        Lang::Cxx => ("c++", "-std=gnu++23"),
    };
    let mut args = vec!["-x".to_owned(), x.to_owned(), std.to_owned()];
    args.push(format!("--target={}", t.triple));
    if let Some(dir) = resource_dir() {
        args.push(format!("-resource-dir={}", dir.display()));
    }
    args.extend(t.args.iter().cloned());
    args.extend(extra_clang_args()?);
    Ok(args)
}

/// The pinned host sysroot args of this build script's target (buildscript::host_sysroot_args), derived once per script; the first derivation prints the reruns on the sysroot's stamp and deps.toml. Outside a build script (no TARGET: unit tests on fake trees): none.
fn extra_clang_args() -> Result<Vec<String>> {
    static ARGS: std::sync::OnceLock<std::result::Result<Vec<String>, String>> =
        std::sync::OnceLock::new();
    ARGS.get_or_init(|| {
        let derive = || -> Result<Vec<String>> {
            let Ok(target) = std::env::var("TARGET") else {
                return Ok(Vec::new());
            };
            let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
            let checkout = crate::buildscript::checkout(&manifest)?;
            Ok(
                match crate::buildscript::host_sysroot_args(&checkout, &target)? {
                    Some((args, inputs)) => {
                        for input in inputs {
                            crate::buildscript::rerun_if_changed(&input);
                        }
                        args
                    }
                    None => Vec::new(),
                },
            )
        };
        derive().map_err(|e| format!("{e:#}"))
    })
    .clone()
    .map_err(|e| anyhow!(e))
}

/// clang's resource dir (builtin headers: `stddef.h`, `stdarg.h` ...), from the clang binary `clang_sys::support::Clang::find` pairs with libclang (bindgen's lookup), `-print-resource-dir`.
/// Why: a dlopened libclang derives it from its own path, which fails on some distros (Arch libclang 23: `/usr/include/signal.h: 'stddef.h' file not found`).
/// `-resource-dir`, not bindgen's `-isystem <c_search_paths>`: those also carry the host's system dirs, which would leak glibc into `-nostdlibinc` (bionic) targets.
/// None (no clang binary): libclang's own guess stands.
fn resource_dir() -> Option<&'static Path> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let clang = clang_sys::support::Clang::find(None, &[])?;
        let out = std::process::Command::new(&clang.path)
            .arg("-print-resource-dir")
            .output()
            .ok()?;
        let dir = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
        (out.status.success() && dir.join("include/stddef.h").is_file()).then_some(dir)
    })
    .as_deref()
}

/// The unit's errors as `file:line: text`.
fn error_lines(tu: &TranslationUnit) -> Vec<String> {
    tu.get_diagnostics()
        .iter()
        .filter(|d| matches!(d.get_severity(), Severity::Error | Severity::Fatal))
        .map(|d| {
            let (file, line, _) = d.get_location().get_presumed_location();
            format!("{file}:{line}: {}", d.get_text())
        })
        .collect()
}

fn errors(tu: &TranslationUnit) -> Result<()> {
    let errors = error_lines(tu);
    ensure!(
        errors.is_empty(),
        "clang errors:\n  {}",
        errors.join("\n  ")
    );
    Ok(())
}

/// What every type question of one translation unit needs: the files whose declarations belong to the
/// interface (the source and `Source::also`), and the target's pointer width as clang reports it.
struct Unit<'tu> {
    files: Vec<File<'tu>>,
    /// Bits of a data pointer on this target (clang's TargetInfo): a C++ reference is passed and stored as one.
    pointer_bits: u32,
    /// Complete records `ty` met that the interface does not own, laid out (`ArchView::foreign` after the walk).
    foreign: std::cell::RefCell<BTreeMap<String, Record>>,
    /// Names of `foreign` begun: a record reached again through its own fields is not laid out twice.
    laying: std::cell::RefCell<BTreeSet<String>>,
}

impl Unit<'_> {
    /// By the file of the entity's own location (a declaration's name). Not libclang's "in main file",
    /// which says no for `bool f(void);` when `bool` is stdbool.h's macro.
    fn owns(&self, e: &Entity) -> bool {
        e.get_location()
            .and_then(|l| l.get_file_location().file)
            .is_some_and(|f| self.files.contains(&f))
    }
}

fn parse_one(index: &Index, src: &Source, t: &Target) -> Result<ArchView> {
    let tu = index
        .parser(src.path)
        .arguments(&args(src.lang, t)?)
        .skip_function_bodies(true)
        .detailed_preprocessing_record(true)
        .parse()
        .map_err(|e| anyhow!("libclang could not parse: {e:?}"))?;
    errors(&tu)?;
    let unit = Unit {
        files: std::iter::once(src.path)
            .chain(src.also.iter().map(PathBuf::as_path))
            .map(|p| {
                tu.get_file(p)
                    .with_context(|| format!("{} is not included by the source", p.display()))
            })
            .collect::<Result<_>>()?,
        pointer_bits: u32::try_from(tu.get_target().pointer_width)?,
        foreign: Default::default(),
        laying: Default::default(),
    };

    let mut view = ArchView {
        triple: t.triple.clone(),
        records: BTreeMap::new(),
        foreign: BTreeMap::new(),
        functions: BTreeMap::new(),
        weak: BTreeSet::new(),
        constants: BTreeMap::new(),
        strings: BTreeMap::new(),
        typedefs: BTreeMap::new(),
        includes: includes(&tu, src.path)?,
        function_macros: function_macros(&tu, &unit)?,
    };
    decls(&tu.get_entity(), &unit, &mut view)?;
    view.foreign = unit.foreign.take();
    let macros = macro_names(&tu, &unit, src.macros)?;
    if !macros.is_empty() {
        for (name, value) in macro_values(index, src, &macros, t)? {
            insert_value(&mut view, name, value)?;
        }
    }
    Ok(view)
}

/// `#include` directives of `path` as written: `<name>` or `"name"`.
fn includes(tu: &TranslationUnit, path: &Path) -> Result<Vec<String>> {
    let file = tu
        .get_file(path)
        .with_context(|| format!("{}: not in its own translation unit", path.display()))?;
    file.get_includes()
        .iter()
        .map(|e| {
            let name = e.get_name().context("include directive without a name")?;
            Ok(if is_angled(e) {
                format!("<{name}>")
            } else {
                format!("\"{name}\"")
            })
        })
        .collect()
}

/// The interface's declarations among `parent`'s children; `extern "C"` blocks are looked into, named namespaces for their functions only (`namespaced_functions`).
fn decls(parent: &Entity, unit: &Unit, view: &mut ArchView) -> Result<()> {
    for e in parent.get_children() {
        if e.get_kind() == EntityKind::LinkageSpec {
            decls(&e, unit, view)?;
            continue;
        }
        if !unit.owns(&e) {
            continue;
        }
        if e.get_kind() == EntityKind::Namespace {
            namespaced_functions(&e, "", unit, view)?;
            continue;
        }
        match e.get_kind() {
            EntityKind::StructDecl | EntityKind::UnionDecl | EntityKind::ClassDecl
                if e.is_definition() =>
            {
                // an anonymous record is named by its typedef (below) or by the field using it
                if !e.is_anonymous()
                    && let Some(name) = e.get_name()
                {
                    record(&e, &name, unit, &mut view.records)?;
                    // C++ `static constexpr` members
                    for m in e.get_children() {
                        if m.get_kind() == EntityKind::VarDecl
                            && let Some((member, value)) = var_constant(&m, unit)?
                        {
                            insert_value(view, format!("{name}::{member}"), value)?;
                        }
                    }
                }
            }
            EntityKind::TypedefDecl => {
                let name = e.get_name().context("unnamed typedef")?;
                let under = e
                    .get_typedef_underlying_type()
                    .with_context(|| format!("{name}: no underlying type"))?;
                let decl = under.get_canonical_type().get_declaration();
                if let Some(d) = decl
                    && is_record(d.get_kind())
                    && d.is_definition()
                    && d.is_anonymous()
                {
                    record(&d, &name, unit, &mut view.records)?;
                }
                let target = typedef_target(&under, &name, unit).with_context(|| name.clone())?;
                view.typedefs.insert(name, target);
            }
            EntityKind::EnumDecl => {
                let int = e
                    .get_enum_underlying_type()
                    .context("enum without underlying type")?;
                let ty = ty(&int, unit)?.resolved().clone();
                for c in e.get_children() {
                    if c.get_kind() != EntityKind::EnumConstantDecl {
                        continue;
                    }
                    let name = c.get_name().context("unnamed enumerator")?;
                    let (_, bits) = c
                        .get_enum_constant_value()
                        .with_context(|| format!("{name}: no value"))?;
                    insert_constant(&mut view.constants, name, ty.clone(), bits)?;
                }
            }
            // internal-linkage functions of a C++ source are not interface
            EntityKind::FunctionDecl if e.get_linkage() != Some(Linkage::Internal) => {
                let name = e.get_name().context("unnamed function")?;
                let t = e.get_type().with_context(|| format!("{name}: no type"))?;
                if is_weak(&e) {
                    view.weak.insert(name.clone());
                }
                view.functions.insert(
                    name.clone(),
                    signature(&t, unit).with_context(|| name.clone())?,
                );
            }
            EntityKind::VarDecl => {
                if let Some((name, value)) = var_constant(&e, unit)? {
                    insert_value(view, name, value)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Functions of the named namespace `ns` (nested in `outer`, `a::`), keyed by qualified name (`android::egl_get_init_count`): C++ linkage, so printers keep the namespace and exports carry the mangled name.
/// Only functions: no consumer reads a namespaced record, typedef or constant yet. Anonymous namespaces give internal linkage, never interface.
fn namespaced_functions(ns: &Entity, outer: &str, unit: &Unit, view: &mut ArchView) -> Result<()> {
    let Some(name) = ns.get_name() else {
        return Ok(());
    };
    let scope = format!("{outer}{name}::");
    for e in ns.get_children() {
        if !unit.owns(&e) {
            continue;
        }
        match e.get_kind() {
            EntityKind::Namespace => namespaced_functions(&e, &scope, unit, view)?,
            EntityKind::FunctionDecl if e.get_linkage() != Some(Linkage::Internal) => {
                let name = format!("{scope}{}", e.get_name().context("unnamed function")?);
                let t = e.get_type().with_context(|| format!("{name}: no type"))?;
                let sig = signature(&t, unit).with_context(|| name.clone())?;
                // one key per name: an overload set would need the signature in the key
                if let Some(old) = view.functions.insert(name.clone(), sig.clone())
                    && old != sig
                {
                    bail!("{name}: overloaded; the IR keys functions by name");
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn is_record(k: EntityKind) -> bool {
    matches!(
        k,
        EntityKind::StructDecl | EntityKind::UnionDecl | EntityKind::ClassDecl
    )
}

fn record_kind(k: EntityKind) -> RecordKind {
    match k {
        EntityKind::UnionDecl => RecordKind::Union,
        _ => RecordKind::Struct,
    }
}

/// A `const` variable clang can evaluate (C++ `constexpr`): an integer, or a `const char[]` string.
fn var_constant(e: &Entity, unit: &Unit) -> Result<Option<(String, MacroValue)>> {
    let Some(t) = e.get_type() else {
        return Ok(None);
    };
    // an array's constness is its element's
    let konst = t.is_const_qualified()
        || t.get_element_type()
            .is_some_and(|el| el.is_const_qualified());
    if !konst {
        return Ok(None);
    }
    let name = e.get_name().context("unnamed variable")?;
    let bits = match e.evaluate() {
        Some(EvaluationResult::SignedInteger(v)) => v as u64,
        Some(EvaluationResult::UnsignedInteger(v)) => v,
        Some(EvaluationResult::String(s)) if t.get_element_type().is_some() => {
            let s = s
                .into_string()
                .with_context(|| format!("{name}: not UTF-8"))?;
            return Ok(Some((name, MacroValue::Str(s))));
        }
        _ => return Ok(None),
    };
    let ty = ty(&t, unit)
        .with_context(|| name.clone())?
        .resolved()
        .clone();
    Ok(matches!(ty, Ty::Int { .. }).then_some((name, MacroValue::Int(Constant { ty, bits }))))
}

fn insert_value(view: &mut ArchView, name: String, value: MacroValue) -> Result<()> {
    match value {
        MacroValue::Int(c) => insert_constant(&mut view.constants, name, c.ty, c.bits),
        MacroValue::Str(s) => {
            if view.strings.insert(name.clone(), s).is_some() {
                bail!("{name} defined twice");
            }
            Ok(())
        }
    }
}

fn insert_constant(
    constants: &mut BTreeMap<String, Constant>,
    name: String,
    ty: Ty,
    bits: u64,
) -> Result<()> {
    let Ty::Int { bits: width, .. } = ty else {
        bail!("{name}: not an integer constant");
    };
    let mask = if width >= 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    let c = Constant {
        ty,
        bits: bits & mask,
    };
    if let Some(old) = constants.insert(name.clone(), c) {
        bail!("{name} defined twice (first as {old:?})");
    }
    Ok(())
}

/// The function-like macros the interface's files define, as written.
fn function_macros(tu: &TranslationUnit, unit: &Unit) -> Result<BTreeMap<String, String>> {
    let mut texts = BTreeMap::new();
    let mut out = BTreeMap::new();
    for e in tu.get_entity().get_children() {
        if e.get_kind() != EntityKind::MacroDefinition
            || !e.is_function_like_macro()
            || !unit.owns(&e)
        {
            continue;
        }
        let path = e
            .get_location()
            .and_then(|l| l.get_file_location().file)
            .map(|f| f.get_path())
            .context("owned macro without a file")?;
        let name = e.get_name().context("unnamed macro")?;
        out.insert(name, macro_text(&e, &path, &mut texts)?);
    }
    Ok(out)
}

/// Requested macro names with globs expanded over the object-like macros the interface's files define.
fn macro_names(tu: &TranslationUnit, unit: &Unit, requested: &[&str]) -> Result<Vec<String>> {
    let defined: Vec<String> = tu
        .get_entity()
        .get_children()
        .into_iter()
        .filter(|e| {
            e.get_kind() == EntityKind::MacroDefinition
                && !e.is_function_like_macro()
                && unit.owns(e)
        })
        .filter_map(|e| e.get_name())
        .collect();
    let mut out = Vec::new();
    for r in requested {
        if !r.contains('*') {
            out.push((*r).to_owned());
            continue;
        }
        let before = out.len();
        out.extend(defined.iter().filter(|d| glob(r, d)).cloned());
        ensure!(out.len() > before, "macro glob {r} matches nothing");
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// `*` matches any run of characters; everything else itself.
fn glob(pattern: &str, s: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = s.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for m in middle {
        match rest.find(m) {
            Some(i) => rest = &rest[i + m.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

enum MacroValue {
    Int(Constant),
    Str(String),
}

/// Each macro evaluated by clang in a probe unit that includes the source: a deduced type (`__auto_type`
/// in C, `auto` in C++) keeps the macro's own C type, so `3U << 9` stays unsigned and `(1 << 14) - 1`
/// stays int.
fn macro_values(
    index: &Index,
    src: &Source,
    macros: &[String],
    t: &Target,
) -> Result<Vec<(String, MacroValue)>> {
    let (probe_name, deduced) = match src.lang {
        Lang::C => ("__atl_bridgegen_macros.c", "__auto_type"),
        Lang::Cxx => ("__atl_bridgegen_macros.cc", "auto"),
    };
    let probe = src.path.with_file_name(probe_name);
    let mut text = format!("#include \"{}\"\n", src.path.display());
    for m in macros {
        // unparenthesised: libclang evaluates a string literal only as the initializer's direct operand
        text.push_str(&format!("static const {deduced} {MACRO_PROBE}{m} = {m};\n"));
    }
    let tu = index
        .parser(&probe)
        .arguments(&args(src.lang, t)?)
        .unsaved(&[Unsaved::new(&probe, &text)])
        .skip_function_bodies(true)
        .parse()
        .map_err(|e| anyhow!("libclang could not parse the macro probe: {e:?}"))?;
    errors(&tu).context("evaluating macros")?;
    let none = Unit {
        files: Vec::new(),
        pointer_bits: u32::try_from(tu.get_target().pointer_width)?,
        foreign: Default::default(),
        laying: Default::default(),
    };
    let mut out = Vec::new();
    for e in tu.get_entity().get_children() {
        let Some(name) = e
            .get_name()
            .and_then(|n| n.strip_prefix(MACRO_PROBE).map(str::to_owned))
        else {
            continue;
        };
        if e.get_kind() != EntityKind::VarDecl {
            continue;
        }
        let bits = match e.evaluate() {
            Some(EvaluationResult::SignedInteger(v)) => v as u64,
            Some(EvaluationResult::UnsignedInteger(v)) => v,
            Some(EvaluationResult::String(s)) => {
                let s = s
                    .into_string()
                    .with_context(|| format!("macro {name}: not UTF-8"))?;
                out.push((name, MacroValue::Str(s)));
                continue;
            }
            other => bail!("macro {name} is not an integer or string constant: {other:?}"),
        };
        let ty = ty(
            &e.get_type().with_context(|| format!("{name}: no type"))?,
            &none,
        )
        .with_context(|| name.clone())?
        .resolved()
        .clone();
        out.push((name, MacroValue::Int(Constant { ty, bits })));
    }
    ensure!(
        out.len() == macros.len(),
        "evaluated {} of {} macros",
        out.len(),
        macros.len()
    );
    Ok(out)
}

/// The record `e` under `name`, plus every record it defines inline (anonymous members, unnamed field
/// types, nested tagged definitions), into `records`.
fn record(
    e: &Entity,
    name: &str,
    unit: &Unit,
    records: &mut BTreeMap<String, Record>,
) -> Result<()> {
    if records.contains_key(name) {
        return Ok(());
    }
    let t = e.get_type().with_context(|| format!("{name}: no type"))?;
    let size = t
        .get_sizeof()
        .map_err(|err| anyhow!("{name}: sizeof: {err:?}"))?;
    let align = t
        .get_alignof()
        .map_err(|err| anyhow!("{name}: alignof: {err:?}"))?;
    let children = e.get_children();
    let has_attr = |k| children.iter().any(|c| c.get_kind() == k);
    // `alignas` on a member raises the record's alignment as an attribute on the record would
    let member_aligned = children.iter().any(|c| {
        c.get_kind() == EntityKind::FieldDecl
            && c.get_children()
                .iter()
                .any(|a| a.get_kind() == EntityKind::AlignedAttr)
    });
    let mut fields = Vec::new();
    let mut anon = 0;
    for c in &children {
        let (field, ft) = match c.get_kind() {
            EntityKind::FieldDecl => {
                // an unnamed bit-field (`int : 0`, `int : 3`) only pads: clang's offsets of the named ones carry its effect
                if c.is_bit_field() && c.get_name().is_none_or(|n| n.is_empty()) {
                    continue;
                }
                let field = c
                    .get_name()
                    .with_context(|| format!("{name}: unnamed field"))?;
                let ft = c
                    .get_type()
                    .with_context(|| format!("{name}.{field}: no type"))?;
                (field, ft)
            }
            EntityKind::StructDecl | EntityKind::UnionDecl if c.is_anonymous_record_decl() => {
                let field = format!("anon{anon}");
                anon += 1;
                let ft = c
                    .get_type()
                    .with_context(|| format!("{name}.{field}: no type"))?;
                (field, ft)
            }
            _ => continue,
        };
        let bit_offset =
            field_bit_offset(&t, c, &field).with_context(|| format!("{name}.{field}"))?;
        let (offset, bits) = if c.is_bit_field() {
            let unit_bytes = ft
                .get_canonical_type()
                .get_sizeof()
                .map_err(|err| anyhow!("{name}.{field}: sizeof: {err:?}"))?
                as u64;
            let width = c
                .get_bit_field_width()
                .with_context(|| format!("{name}.{field}: no bit-field width"))?
                as u64;
            let unit = storage_unit(bit_offset, width, unit_bytes)
                .with_context(|| format!("{name}.{field}"))?;
            (unit.0, Some(unit.1))
        } else {
            ensure!(
                bit_offset % 8 == 0,
                "{name}.{field}: offset is not whole bytes"
            );
            (bit_offset / 8, None)
        };
        let ty = match inline_record(&ft) {
            Some(d) => {
                let rec = if d.is_anonymous() {
                    let rec = format!("{name}_{field}");
                    ensure!(
                        !records.contains_key(&rec),
                        "{rec}: synthesized name collides"
                    );
                    rec
                } else {
                    d.get_name().context("nested record without name")?
                };
                record(&d, &rec, unit, records)?;
                Ty::Record { name: rec }
            }
            None => self::ty(&ft, unit).with_context(|| format!("{name}.{field}"))?,
        };
        fields.push(Field {
            name: field,
            offset,
            ty,
            bits,
        });
    }
    records.insert(
        name.to_owned(),
        Record {
            kind: record_kind(e.get_kind()),
            size: size as u64,
            align: align as u64,
            packed: has_attr(EntityKind::PackedAttr),
            aligned: has_attr(EntityKind::AlignedAttr) || member_aligned,
            fields,
        },
    );
    Ok(())
}

/// A field's record type when it is defined inside the enclosing record (and so has no top-level
/// declaration of its own).
fn inline_record<'tu>(ft: &Type<'tu>) -> Option<Entity<'tu>> {
    let c = ft.get_canonical_type();
    if c.get_kind() != TypeKind::Record {
        return None;
    }
    let d = c.get_declaration()?;
    let parent = d.get_lexical_parent()?;
    (d.is_anonymous() || is_record(parent.get_kind())).then_some(d)
}

/// Bit offset of a member in its parent, as clang laid it out. An anonymous member has no name to ask
/// clang about; its first leaf field is reachable by name from the parent (C11 anonymous members) and
/// sits at the member's own offset.
fn field_bit_offset(parent: &Type, member: &Entity, name: &str) -> Result<u64> {
    let leaf = if member.get_kind() == EntityKind::FieldDecl {
        name.to_owned()
    } else {
        first_leaf(member).context("anonymous member without named fields")?
    };
    let bits = parent
        .get_offsetof(&leaf)
        .map_err(|err| anyhow!("offsetof({leaf}): {err:?}"))?;
    Ok(bits as u64)
}

/// A bit-field at clang's `bit_offset` as (byte offset of its storage unit, place in it). The unit is
/// the declared type's size, at a multiple of that size (Itanium C++ ABI / SysV psABI: a bit-field of
/// type T lies within one T-sized, T-aligned unit; clang moves one that would straddle to the next).
/// Only a packed record or a 32-bit `long long` (4-aligned) can straddle; that fails here rather than
/// inventing a unit.
fn storage_unit(bit_offset: u64, width: u64, unit_bytes: u64) -> Result<(u64, BitField)> {
    ensure!(unit_bytes > 0, "bit-field of a zero-sized type");
    let unit_bits = unit_bytes * 8;
    let offset = bit_offset / unit_bits * unit_bytes;
    let shift = bit_offset - offset * 8;
    ensure!(
        shift + width <= unit_bits,
        "bit-field at bit {bit_offset}, width {width}, straddles its {unit_bytes}-byte storage unit"
    );
    Ok((
        offset,
        BitField {
            shift: u32::try_from(shift)?,
            width: u32::try_from(width)?,
        },
    ))
}

fn first_leaf(record: &Entity) -> Option<String> {
    record
        .get_children()
        .iter()
        .find_map(|c| match c.get_kind() {
            EntityKind::FieldDecl => c.get_name(),
            EntityKind::StructDecl | EntityKind::UnionDecl if c.is_anonymous_record_decl() => {
                first_leaf(c)
            }
            _ => None,
        })
}

/// A record the interface names but does not define here: `Ty::Opaque`; when complete (`c` has a size), laid out once into `Unit::foreign` (its own field records first, by the recursion through `ty`).
fn opaque(c: &Type, decl: Entity, name: String, unit: &Unit) -> Result<Ty> {
    if c.get_sizeof().is_ok()
        && let Some(def) = decl.get_definition()
        && unit.laying.borrow_mut().insert(name.clone())
    {
        let mut local = BTreeMap::new();
        record(&def, &name, unit, &mut local).with_context(|| format!("foreign {name}"))?;
        unit.foreign.borrow_mut().append(&mut local);
    }
    Ok(Ty::Opaque {
        name,
        record: record_kind(decl.get_kind()),
    })
}

/// What typedef `name` stands for; `typedef struct { … } name;` is the record known by `name`.
fn typedef_target(under: &Type, name: &str, unit: &Unit) -> Result<Ty> {
    let c = under.get_canonical_type();
    if c.get_kind() == TypeKind::Record
        && let Some(d) = c.get_declaration()
        && d.is_anonymous()
    {
        return Ok(if unit.owns(&d) && c.get_sizeof().is_ok() {
            Ty::Record {
                name: name.to_owned(),
            }
        } else {
            opaque(&c, d, name.to_owned(), unit)?
        });
    }
    ty(under, unit)
}

fn ty(t: &Type, unit: &Unit) -> Result<Ty> {
    // sugar: `struct x` looks through to the named type; a typedef name is kept, also when it is reached
    // through sugar libclang does not expose (C++ `using std::atomic_uint_least32_t;`: a using-type
    // with no declaration, only the typedef's name)
    if t.get_kind() == TypeKind::Unexposed
        && let Some(name) = t.get_typedef_name()
    {
        let target = ty(&t.get_canonical_type(), unit).with_context(|| name.clone())?;
        return Ok(Ty::Typedef {
            name,
            ty: Box::new(target),
        });
    }
    if t.get_kind() == TypeKind::Elaborated {
        let named = t
            .get_elaborated_type()
            .context("elaborated type without named type")?;
        return ty(&named, unit);
    }
    if let Some(decl) = t.get_declaration()
        && matches!(
            decl.get_kind(),
            EntityKind::TypedefDecl | EntityKind::TypeAliasDecl
        )
    {
        let name = decl.get_name().context("unnamed typedef")?;
        let under = decl
            .get_typedef_underlying_type()
            .with_context(|| format!("{name}: no underlying type"))?;
        return Ok(Ty::Typedef {
            ty: Box::new(typedef_target(&under, &name, unit).with_context(|| name.clone())?),
            name,
        });
    }
    let nullability = match t.get_nullability() {
        Some(clang::Nullability::NonNull) => Nullability::NonNull,
        Some(clang::Nullability::Nullable) => Nullability::Nullable,
        _ => Nullability::Unspecified,
    };
    let c = t.get_canonical_type();
    let bits = || -> Result<u32> {
        let bytes = c
            .get_sizeof()
            .map_err(|e| anyhow!("{}: sizeof: {e:?}", c.get_display_name()))?;
        Ok(u32::try_from(bytes * 8)?)
    };
    let int = |signed, c| -> Result<Ty> {
        Ok(Ty::Int {
            bits: bits()?,
            signed,
            c,
        })
    };
    Ok(match c.get_kind() {
        TypeKind::Void => Ty::Void,
        TypeKind::Bool => Ty::Bool,
        TypeKind::CharS => int(true, CInt::Char)?,
        TypeKind::CharU => int(false, CInt::Char)?,
        TypeKind::SChar => int(true, CInt::SignedChar)?,
        TypeKind::UChar => int(false, CInt::UnsignedChar)?,
        TypeKind::Short => int(true, CInt::Short)?,
        TypeKind::UShort => int(false, CInt::UnsignedShort)?,
        TypeKind::Int => int(true, CInt::Int)?,
        TypeKind::UInt => int(false, CInt::UnsignedInt)?,
        TypeKind::Long => int(true, CInt::Long)?,
        TypeKind::ULong => int(false, CInt::UnsignedLong)?,
        TypeKind::LongLong => int(true, CInt::LongLong)?,
        TypeKind::ULongLong => int(false, CInt::UnsignedLongLong)?,
        TypeKind::Int128 => int(true, CInt::Int128)?,
        TypeKind::UInt128 => int(false, CInt::UnsignedInt128)?,
        TypeKind::Char16 => int(false, CInt::Char16)?,
        TypeKind::Char32 => int(false, CInt::Char32)?,
        TypeKind::WChar => int(c.is_signed_integer(), CInt::WChar)?,
        TypeKind::Float | TypeKind::Double | TypeKind::LongDouble | TypeKind::Float128 => {
            Ty::Float { bits: bits()? }
        }
        TypeKind::Enum => {
            let decl = c.get_declaration().context("enum without declaration")?;
            let int = decl
                .get_enum_underlying_type()
                .context("enum without underlying type")?;
            ty(&int, unit)?.resolved().clone()
        }
        TypeKind::Pointer => {
            // the written pointee keeps typedef names and nullability; the canonical one is the fallback
            let pointee = t
                .get_pointee_type()
                .or_else(|| c.get_pointee_type())
                .context("pointer without pointee")?;
            Ty::Pointer {
                bits: bits()?,
                is_const: pointee.is_const_qualified(),
                pointee: Box::new(ty(&pointee, unit)?),
                nullability,
            }
        }
        TypeKind::Record => {
            let decl = c.get_declaration().context("record without declaration")?;
            let name = decl
                .get_name()
                .with_context(|| format!("anonymous record {}", c.get_display_name()))?;
            if unit.owns(&decl) && c.get_sizeof().is_ok() {
                Ty::Record { name }
            } else {
                opaque(&c, decl, name, unit)?
            }
        }
        TypeKind::LValueReference | TypeKind::RValueReference => {
            // clang's sizeof of a reference type is its referent's; the ABI passes and stores a pointer
            let pointee = t
                .get_pointee_type()
                .or_else(|| c.get_pointee_type())
                .context("reference without referent")?;
            #[cfg(not(atl_bridgegen_break))]
            let bits = unit.pointer_bits;
            #[cfg(atl_bridgegen_break)]
            let bits = bits()?;
            Ty::Reference {
                bits,
                is_const: pointee.is_const_qualified(),
                pointee: Box::new(ty(&pointee, unit)?),
            }
        }
        TypeKind::FunctionPrototype | TypeKind::FunctionNoPrototype => {
            Ty::Function(Box::new(signature(t, unit)?))
        }
        // a flexible array member (`char vreg[]`, riscv uapi ptrace.h) has no length in its type: zero-length, as C sizes it; clang's layout checks hold it to that
        TypeKind::ConstantArray | TypeKind::IncompleteArray => {
            // the written element type keeps typedef names
            let elem = t
                .get_element_type()
                .or_else(|| c.get_element_type())
                .context("array without element type")?;
            let len = match c.get_kind() {
                TypeKind::IncompleteArray => 0,
                _ => c.get_size().context("array without length")? as u64,
            };
            Ty::Array {
                elem: Box::new(ty(&elem, unit)?),
                len,
            }
        }
        other => bail!("{}: unsupported type kind {other:?}", t.get_display_name()),
    })
}

fn signature(t: &Type, unit: &Unit) -> Result<Signature> {
    let c = t.get_canonical_type();
    let ret = t
        .get_result_type()
        .or_else(|| c.get_result_type())
        .context("function without result type")?;
    // `()` in these headers means no parameters (they are written for C++ callers such as ART), not
    // C's unprototyped function
    if c.get_kind() == TypeKind::FunctionNoPrototype {
        return Ok(Signature {
            ret: ty(&ret, unit)?,
            params: Vec::new(),
            variadic: false,
        });
    }
    // written parameter types keep typedef names and nullability; fall back to canonical ones
    let params = t
        .get_argument_types()
        .or_else(|| c.get_argument_types())
        .unwrap_or_default();
    let adjusted = c.get_argument_types().unwrap_or_default();
    // C11 6.7.6.3p7: a parameter written as an array (`GLuint range[2]`, `char *const argv[]`) is a pointer; the canonical type is the adjusted one
    let adjusted_param = |i: usize| -> Result<Ty> {
        ty(adjusted.get(i).context("no adjusted parameter type")?, unit)
    };
    let param = |(i, p): (usize, &Type)| -> Result<Ty> {
        // an array without a size has no type of its own here, only its adjusted one
        if p.get_kind() == TypeKind::IncompleteArray {
            return adjusted_param(i);
        }
        let written = ty(p, unit)?;
        // a typedef of an array keeps its name: printers map the ones they know (`va_list`, an array on x86-64) as a whole
        if !matches!(written, Ty::Array { .. }) {
            return Ok(written);
        }
        adjusted_param(i)
    };
    Ok(Signature {
        ret: ty(&ret, unit)?,
        params: params
            .iter()
            .enumerate()
            .map(param)
            .collect::<Result<_>>()?,
        variadic: c.is_variadic(),
    })
}

#[cfg(test)]
mod tests {
    use super::glob;

    /// Every parse names clang's resource dir, so builtin headers resolve whatever libclang guesses.
    #[test]
    fn args_name_resource_dir() {
        let t = super::Target {
            arch: String::new(),
            triple: "x86_64-linux-gnu".to_owned(),
            args: vec![],
        };
        let args = super::args(crate::Lang::C, &t).unwrap();
        let dir = args
            .iter()
            .find_map(|a| a.strip_prefix("-resource-dir="))
            .expect("no -resource-dir argument (is a clang binary on PATH?)");
        assert!(std::path::Path::new(dir).join("include/stddef.h").is_file());
    }

    #[test]
    fn globs() {
        assert!(glob("__ANDROID_API_*__", "__ANDROID_API_FUTURE__"));
        assert!(glob("__ANDROID_API_*__", "__ANDROID_API_U__"));
        // the level the build targets is not a level name: `__ANDROID_API_` + `_` leaves no `*__`
        assert!(!glob("__ANDROID_API_*__", "__ANDROID_API__"));
        assert!(glob("M_*", "M_PURGE"));
        assert!(!glob("M_*", "X_PURGE"));
        assert!(glob("a*b*c", "a__b__c"));
        assert!(!glob("a*b*c", "a__c"));
        assert!(glob("exact", "exact"));
        assert!(!glob("exact", "exactly"));
    }
}
