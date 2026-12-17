// SPDX-License-Identifier: AGPL-3.0-or-later
//! Android's system font list from the desktop's (plan C7). fontconfig (through the platform layer's [`FontSource`]) answers which faces, in what order, for which language; the font's own tables answer what a face is (face.rs).
//! Inputs: the tracked `fonts.toml` (named families), AOSP's `alias.json` and `fallback_order.json` (frameworks/base/data/fonts, read as-is). Output: [`Model`], written as `font_fallback.xml` (SystemFonts.FONTS_XML, the Java/minikin path) and the legacy `fonts.xml` (NDK ASystemFontIterator, bundled Skia's SkFontMgr_android) by xml.rs.
//! Faces are named `<k>/<basename>` below /system/fonts/ (FontListParser.readFont: path = fontDir + text, so subdirectories work), k = index of the face's directory in [`Model::dirs`], which the sandbox binds read-only at /system/fonts/<k>.
//! Every named family's chain = its own fonts + every unnamed lang family in document order (SystemFonts.buildSystemFallback): fallback is one global list.
#![forbid(unsafe_code)]

mod face;
mod lang;
mod xml;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use atl_fonts_table::{Accept, Alias, DEFAULT_FAMILY, Group, Table};
use atl_platform_host::{Face, FontQuery, FontSource};

pub use face::{Axis, FaceInfo, Style};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The tables (fonts.toml, alias.json, fallback_order.json): atl-fonts-table.
    #[error(transparent)]
    Table(#[from] atl_fonts_table::Error),
    #[error(transparent)]
    Source(#[from] atl_platform_host::FontError),
    #[error("font table: {0}")]
    Face(String),
    /// Not a TrueType/OpenType file or collection (a desktop also lists Type 1 faces): minikin loads none of it, so the face is skipped like an unnameable one.
    #[error("not an sfnt font file")]
    NotSfnt,
    #[error("{0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("the desktop has no font for `{0}` (fontconfig answers no face for `{1}`)")]
    Required(String, String),
}

/// One `<font>`: a face with what its tables say.
#[derive(Debug, Clone, PartialEq)]
pub struct Font {
    /// Index into [`Model::dirs`].
    pub dir: usize,
    pub file: String,
    pub index: u32,
    pub info: FaceInfo,
    /// The styles of [`FaceInfo::styles`] no earlier font of the family has: no two fonts of a family share one.
    pub styles: Vec<Style>,
}

/// One `<family>`: named (`name`) or a lang fallback (`lang`, AOSP's string verbatim).
#[derive(Debug, Clone, PartialEq)]
pub struct Family {
    pub name: Option<String>,
    pub lang: Option<String>,
    pub fonts: Vec<Font>,
}

/// The system font list: named families first (sans-serif first), then the lang fallbacks in fallback_order.json's order.
#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub families: Vec<Family>,
    pub aliases: Vec<Alias>,
    /// Host directories of every listed face, canonical and sorted: dir k is /system/fonts/<k>.
    pub dirs: Vec<PathBuf>,
    pub missing: Missing,
}

/// What the desktop lacks, as [`build`] met it: the fallback langs and named families that got no face.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Missing {
    /// AOSP's fallback lang strings (`fallback_order.json`, verbatim) with no desktop face, in order.
    pub langs: Vec<String>,
    /// Named families whose row emitted nothing although it has a query (`none` rows are by design, not missing).
    pub families: Vec<String>,
}

impl Model {
    /// `/system/etc/font_fallback.xml`.
    pub fn font_fallback_xml(&self) -> String {
        xml::write(self, xml::Flavor::Fallback)
    }

    /// The legacy `/system/etc/fonts.xml`.
    pub fn fonts_xml(&self) -> String {
        xml::write(self, xml::Flavor::Legacy)
    }
}

/// Reads a face's tables; the file is read through `read` (tests feed synthetic bytes).
pub trait FaceReader {
    fn info(&self, face: &Face) -> Result<FaceInfo, Error>;
}

/// Reads font files from the host filesystem.
pub struct FileReader;

impl FaceReader for FileReader {
    fn info(&self, face: &Face) -> Result<FaceInfo, Error> {
        let data = std::fs::read(&face.path).map_err(|e| Error::Io(face.path.clone(), e))?;
        face::read(&data, face.index)
    }
}

/// FontListParser removes whitespace from the file text (FILENAME_WHITESPACE_PATTERN), so a file whose name holds any cannot be named.
fn nameable(f: &Face) -> bool {
    f.path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| !n.chars().any(char::is_whitespace))
}

/// A face of a family with the styles it keeps ([`one_per_style`]).
type Styled = (Face, FaceInfo, Vec<Style>);

/// The family's faces with each style once, the first face that has it keeping it (the head is first); a face left with none is dropped.
/// FontFamily.Builder.addFont throws on a second font of a style, and SystemFonts does not catch it: no app starts. A device's fonts.xml holds each style once; a desktop need not
/// (Noto Sans 2.x Thin and ExtraLight both state usWeightClass 250; two packages installing one family into two dirs).
fn one_per_style(faces: Vec<(Face, FaceInfo)>) -> Vec<Styled> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (f, info) in faces {
        let all = info.styles();
        let own: Vec<Style> = all.iter().copied().filter(|s| seen.insert(*s)).collect();
        // a wght range without a multiple of 100 has no style to clash on
        if all.is_empty() || !own.is_empty() {
            out.push((f, info, own));
        }
    }
    out
}

struct Builder<'a, S, R> {
    src: &'a S,
    read: &'a R,
    dirs: BTreeMap<PathBuf, ()>,
    raw: Vec<(Family, Vec<Styled>)>,
}

impl<S: FontSource, R: FaceReader> Builder<'_, S, R> {
    /// `f`'s tables when Android can load it: FontListParser keeps its name and it is an sfnt file; None otherwise.
    fn loadable(&self, f: &Face) -> Result<Option<FaceInfo>, Error> {
        if !nameable(f) {
            return Ok(None);
        }
        match self.read.info(f) {
            Ok(info) => Ok(Some(info)),
            Err(Error::NotSfnt) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The faces of `head`'s family at its width, head first, loadable ones only.
    fn family_faces(&self, head: &Face) -> Result<Vec<(Face, FaceInfo)>, Error> {
        let mut faces = self.src.list(&FontQuery {
            family: head.family.clone(),
            lang: None,
            width: Some(head.width),
        })?;
        faces.retain(|f| f != head);
        faces.insert(0, head.clone());
        let mut out = Vec::new();
        for f in faces {
            if let Some(info) = self.loadable(&f)? {
                out.push((f, info));
            }
        }
        Ok(out)
    }

    fn head(
        &self,
        family: &str,
        lang: Option<&str>,
        width: Option<i32>,
    ) -> Result<Option<Face>, Error> {
        let q = FontQuery {
            family: family.to_owned(),
            lang: lang.map(str::to_owned),
            width,
        };
        // an unloadable head (unnameable, not sfnt) is no answer: the row emits nothing, as on a device lacking the family
        match self.src.sorted(&q)?.into_iter().next() {
            Some(f) if self.loadable(&f)?.is_some() => Ok(Some(f)),
            _ => Ok(None),
        }
    }
}

/// Builds the model: one desktop query per named row, one per fallback lang.
pub fn build(
    src: &impl FontSource,
    read: &impl FaceReader,
    table: &Table,
    aliases: Vec<Alias>,
    order: &[String],
) -> Result<Model, Error> {
    let mut b = Builder {
        src,
        read,
        dirs: BTreeMap::new(),
        raw: Vec::new(),
    };
    let mut heads: BTreeMap<&str, Face> = BTreeMap::new();
    let mut missing = Missing::default();
    for (name, row) in &table.rows {
        let (Some(query), Some(accept)) = (&row.query, row.accept) else {
            continue;
        };
        let Some(head) = b.head(query, None, row.width)? else {
            if accept == Accept::Required {
                return Err(Error::Required(name.clone(), query.clone()));
            }
            missing.families.push(name.clone());
            continue;
        };
        let faces = b.family_faces(&head)?;
        let ok = match accept {
            Accept::Required => true,
            Accept::Differs => row
                .from
                .as_deref()
                .and_then(|f| heads.get(f))
                .is_none_or(|h| h != &head),
            Accept::Monospaced => faces[0].1.monospaced,
            Accept::Narrower => head.width < 100,
            Accept::Named => head.family.eq_ignore_ascii_case(query),
        };
        heads.insert(name, head);
        if ok {
            let fam = Family {
                name: Some(name.clone()),
                lang: None,
                fonts: vec![],
            };
            b.raw.push((fam, one_per_style(faces)));
        } else {
            missing.families.push(name.clone());
        }
    }
    let expander = icu_locale::LocaleExpander::new_common();
    let mut used: BTreeSet<(PathBuf, u32)> = b
        .raw
        .iter()
        .flat_map(|(_, fs)| fs.iter().map(|(f, ..)| (f.path.clone(), f.index)))
        .collect();
    for l in order {
        let Some(head) = lang_head(&b, &expander, l)? else {
            missing.langs.push(l.clone());
            continue;
        };
        if !used.insert((head.path.clone(), head.index)) {
            continue;
        }
        let mut faces = b.family_faces(&head)?;
        faces.retain(|(f, _)| f == &head || !used.contains(&(f.path.clone(), f.index)));
        let faces = one_per_style(faces);
        used.extend(faces.iter().map(|(f, ..)| (f.path.clone(), f.index)));
        let fam = Family {
            name: None,
            lang: Some(l.clone()),
            fonts: vec![],
        };
        b.raw.push((fam, faces));
    }
    for (_, faces) in &b.raw {
        for (f, ..) in faces {
            b.dirs.insert(dir_of(&f.path)?, ());
        }
    }
    let dirs: Vec<PathBuf> = b.dirs.into_keys().collect();
    let mut families = Vec::new();
    for (mut fam, faces) in b.raw {
        for (f, info, styles) in faces {
            let dir = dirs
                .binary_search(&dir_of(&f.path)?)
                .map_err(|_| Error::Face("dir vanished".into()))?;
            // the bound dir is the canonical one, so the name is the link target's
            let real = f.path.canonicalize().unwrap_or_else(|_| f.path.clone());
            let file = real
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            fam.fonts.push(Font {
                dir,
                file,
                index: f.index,
                info,
                styles,
            });
        }
        families.push(fam);
    }
    Ok(Model {
        families,
        aliases,
        dirs,
        missing,
    })
}

/// AOSP's text direction of a BCP-47 tag (TextUtils.getLayoutDirectionFromLocale, TextUtils.java:2131-2138): true when its script is right to left.
/// The CLDR expander is built once per thread: it holds Rc data, so it is not Sync and cannot be a static.
pub fn is_right_to_left(tag: &str) -> bool {
    thread_local! {
        static EXPANDER: icu_locale::LocaleExpander = const { icu_locale::LocaleExpander::new_common() };
    }
    EXPANDER.with(|e| lang::right_to_left(e, tag))
}

/// atld's start report: one line per fallback group with a missing lang (`no <name> face on this desktop (<langs> render as boxes); install: <cmds>`), then the counted `diag` line.
pub fn report(model: &Model, groups: &[Group]) -> Vec<String> {
    let e = icu_locale::LocaleExpander::new_common();
    let mut members: Vec<Vec<&str>> = vec![Vec::new(); groups.len()];
    for l in &model.missing.langs {
        let script = l.split(',').find_map(|t| lang::script(&e, t.trim()));
        if let Some(i) = script.and_then(|s| groups.iter().position(|g| g.covers.contains(&s))) {
            members[i].push(l.as_str());
        }
    }
    let mut lines = Vec::new();
    for (g, langs) in groups.iter().zip(&members) {
        if langs.is_empty() {
            continue;
        }
        let cmds: Vec<String> = g
            .debian
            .iter()
            .map(|p| format!("apt install {p}"))
            .chain(g.arch.iter().map(|p| format!("pacman -S {p}")))
            .collect();
        lines.push(format!(
            "no {} face on this desktop ({} render as boxes); install: {}",
            g.name,
            langs.join(", "),
            cmds.join(" | ")
        ));
    }
    let warned = lines.len();
    lines.push(format!(
        "diag missing_groups={warned} missing_langs={} missing_families={}",
        model.missing.langs.len(),
        model.missing.families.len()
    ));
    lines
}

fn dir_of(p: &Path) -> Result<PathBuf, Error> {
    let c = p.canonicalize().unwrap_or_else(|_| p.to_owned());
    Ok(c.parent().map(Path::to_owned).unwrap_or_default())
}

/// The face the desktop prefers for fallback lang `l` (a comma list), among faces that list the language: fontconfig's sorted answer always holds *something*, so membership is checked, never the head taken blindly.
fn lang_head<S: FontSource, R: FaceReader>(
    b: &Builder<'_, S, R>,
    e: &icu_locale::LocaleExpander,
    l: &str,
) -> Result<Option<Face>, Error> {
    for tag in l.split(',') {
        for fl in lang::candidates(e, tag.trim()) {
            let members: BTreeSet<(PathBuf, u32)> = b
                .src
                .list(&FontQuery {
                    family: String::new(),
                    lang: Some(fl.clone()),
                    width: None,
                })?
                .into_iter()
                .map(|f| (f.path, f.index))
                .collect();
            if members.is_empty() {
                continue;
            }
            let sorted = b.src.sorted(&FontQuery {
                family: DEFAULT_FAMILY.into(),
                lang: Some(fl),
                width: None,
            })?;
            for f in sorted {
                if members.contains(&(f.path.clone(), f.index)) && b.loadable(&f)?.is_some() {
                    return Ok(Some(f));
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
