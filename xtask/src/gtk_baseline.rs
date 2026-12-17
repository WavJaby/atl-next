// SPDX-License-Identifier: AGPL-3.0-or-later
//! The GTK baseline's symbol source: the deb of `gtk-baseline.toml`, downloaded and verified into the cache and extracted. The names its library exports are the GTK 4.14 set that gtk_imports.rs checks against.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use object::read::elf::ElfFile64;
use object::{Architecture, Endianness, Object, ObjectSymbol};
use serde::Deserialize;

use crate::deps::Deps;
use crate::test_apks;
use atl_layout::Layout;

pub const FILE: &str = "gtk-baseline.toml";
/// The one row: the baseline.
const ROW: &str = "gtk-4-14";
const CACHE_DIR: &str = "gtk-baseline";

/// One row of gtk-baseline.toml; each field is documented in the file's header.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub package: String,
    pub version: String,
    pub arch: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub library: String,
}

/// The baseline row, schema-checked. No download.
pub fn load(root: &Path) -> Result<Row> {
    let text =
        std::fs::read_to_string(root.join(FILE)).with_context(|| format!("reading {FILE}"))?;
    parse(&text)
}

fn parse(text: &str) -> Result<Row> {
    let mut rows: BTreeMap<String, Row> =
        toml::from_str(text).with_context(|| format!("in {FILE}"))?;
    let found = rows.keys().cloned().collect::<Vec<_>>().join(", ");
    ensure!(
        rows.len() == 1,
        "{FILE}: one row `{ROW}` expected, found: {found}"
    );
    let row = rows
        .remove(ROW)
        .with_context(|| format!("{FILE}: no row `{ROW}` (found: {found})"))?;
    check_fields(&row)?;
    Ok(row)
}

/// The row's own fields: https, the file name the url must end in, the digest's shape, and a library under usr/ named libgtk-4.so.N.
fn check_fields(row: &Row) -> Result<()> {
    let file = format!("{}_{}_{}.deb", row.package, row.version, row.arch);
    ensure!(
        row.url.starts_with("https://"),
        "{FILE} {ROW}: url is not https"
    );
    ensure!(
        row.url.rsplit('/').next() == Some(file.as_str()),
        "{FILE} {ROW}: url must end in {file}"
    );
    ensure!(
        row.sha256.len() == 64
            && row
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{FILE} {ROW}: sha256 is not 64 lowercase hex digits"
    );
    ensure!(row.size > 0, "{FILE} {ROW}: size is 0");
    let library = Path::new(&row.library);
    ensure!(
        library.starts_with("usr")
            && library
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("libgtk-4.so.")),
        "{FILE} {ROW}: library must be usr/.../libgtk-4.so.N"
    );
    Ok(())
}

/// The row's series against `[gtk4] min` in deps.toml: the table names the baseline the gate enforces, so the two must agree.
pub fn check(root: &Path, deps: &Deps) -> Result<()> {
    let row = load(root)?;
    let min = deps
        .get("gtk4")
        .and_then(|dep| dep.min.as_deref())
        .context("deps.toml: [gtk4] has no min")?;
    ensure!(
        series(&row.version) == series(min),
        "{FILE} {ROW}: version {} is not in the series of deps.toml [gtk4] min {min}",
        row.version
    );
    Ok(())
}

/// `4.14.5+ds-0ubuntu0.10` and `4.14.0` -> `4.14`.
fn series(version: &str) -> &str {
    let upstream = version.split(['+', '-']).next().unwrap_or(version);
    match upstream.match_indices('.').nth(1) {
        Some((end, _)) => &upstream[..end],
        None => upstream,
    }
}

/// The names the baseline library exports (defined, global, dynamic): the GTK 4.14 set, cached per deb sha ([`symbols_in`]). A miss extracts the deb into a per-process dir of the cache, removed after reading; nothing in it is run.
pub fn symbols(root: &Path) -> Result<BTreeSet<String>> {
    let row = load(root)?;
    symbols_in(&cache_dir(root)?, &row, || deb(root), extracted_symbols)
}

/// [`symbols`] over an injected cache dir, deb source and extractor. The set is cached per deb sha (`symbols-<sha>.txt`): a hit skips the deb and the extraction; a miss runs `deb` then `extract` on a per-process dir, removed after reading. `deb` runs on a miss only; `extract` gets the row, the deb and the dir it may use.
fn symbols_in(
    cache: &Path,
    row: &Row,
    deb: impl FnOnce() -> Result<PathBuf>,
    extract: impl FnOnce(&Row, &Path, &Path) -> Result<BTreeSet<String>>,
) -> Result<BTreeSet<String>> {
    let file = cache.join(format!("symbols-{}.txt", row.sha256));
    if let Some(names) = read_cache(&file, row) {
        return Ok(names);
    }
    let deb = deb()?;
    let dir = cache.join(format!("x-{}-{}", row.sha256, std::process::id()));
    let names = extract(row, &deb, &dir);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).with_context(|| dir.display().to_string())?;
    }
    let names = names?;
    write_cache(cache, &file, row, &names)?;
    Ok(names)
}

/// First line of a cache file: format version, deb sha, name count. Then one name per line, sorted; the file ends with a newline.
const CACHE_HEADER: &str = "# gtk-baseline symbols v1";

/// The cached set, or None when the file is absent or fails the check: header with this row's sha and the count, the count's number of unique non-empty names, the final newline (a cut file has neither the count nor the newline).
fn read_cache(path: &Path, row: &Row) -> Option<BTreeSet<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let body = text.strip_suffix('\n')?;
    let mut lines = body.split('\n');
    let want = format!("{CACHE_HEADER} sha256={} count=", row.sha256);
    let count: usize = lines.next()?.strip_prefix(&want)?.parse().ok()?;
    let names: Vec<&str> = lines.collect();
    if names.len() != count || names.iter().any(|n| n.is_empty()) {
        return None;
    }
    let set: BTreeSet<String> = names.iter().map(|n| (*n).to_owned()).collect();
    (set.len() == count).then_some(set)
}

/// Writes the cache file atomically: a `.<pid>.part` beside it, then rename, so a reader never sees a partial file; concurrent misses each write, the last rename wins with the same content.
fn write_cache(cache: &Path, path: &Path, row: &Row, names: &BTreeSet<String>) -> Result<()> {
    ensure!(
        names.iter().all(|n| !n.contains('\n')),
        "{}: a symbol name holds a newline",
        path.display()
    );
    let mut text = format!(
        "{CACHE_HEADER} sha256={} count={}\n",
        row.sha256,
        names.len()
    );
    for name in names {
        text.push_str(name);
        text.push('\n');
    }
    std::fs::create_dir_all(cache).with_context(|| cache.display().to_string())?;
    let part = PathBuf::from(format!("{}.{}.part", path.display(), std::process::id()));
    let result = std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result.with_context(|| path.display().to_string())
}

/// [`symbols`] of `deb` extracted into `dir`.
fn extracted_symbols(row: &Row, deb: &Path, dir: &Path) -> Result<BTreeSet<String>> {
    if dir.exists() {
        std::fs::remove_dir_all(dir).with_context(|| dir.display().to_string())?;
    }
    std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    let status = Command::new("dpkg-deb")
        .arg("-x")
        .arg(deb)
        .arg(dir)
        .status()
        .context("running dpkg-deb -x")?;
    ensure!(status.success(), "dpkg-deb -x {}: {status}", deb.display());
    let lib = dir.join(&row.library);
    let data = std::fs::read(&lib).with_context(|| lib.display().to_string())?;
    let elf = ElfFile64::<Endianness>::parse(&*data)
        .with_context(|| format!("{}: not a 64-bit ELF", lib.display()))?;
    let machine = machine(&row.arch)?;
    ensure!(
        elf.architecture() == machine,
        "{}: ELF machine {:?}, row arch {}",
        lib.display(),
        elf.architecture(),
        row.arch
    );
    let mut names = BTreeSet::new();
    for sym in elf
        .dynamic_symbols()
        .filter(|s| !s.is_undefined() && s.is_global())
    {
        names.insert(sym.name()?.to_owned());
    }
    ensure!(
        !names.is_empty(),
        "{}: no exported dynamic symbols",
        lib.display()
    );
    Ok(names)
}

/// The ELF machine of a Debian arch name, for the arches the tables name.
fn machine(arch: &str) -> Result<Architecture> {
    Ok(match arch {
        "amd64" => Architecture::X86_64,
        "arm64" => Architecture::Aarch64,
        "riscv64" => Architecture::Riscv64,
        other => bail!("{FILE}: arch {other} has no ELF machine mapping"),
    })
}

/// The verified deb: the cached copy if it verifies, else a fresh download (curl, https, size cap) that is verified before it takes its sha256 name.
fn deb(root: &Path) -> Result<PathBuf> {
    let row = load(root)?;
    let dir = cache_dir(root)?;
    let path = dir.join(format!("{}.deb", row.sha256));
    if path.is_file() {
        match verify(&row, &path) {
            Ok(()) => return Ok(path),
            Err(e) => {
                println!("gtk-baseline: cached deb does not verify ({e:#}); downloading it again");
                std::fs::remove_file(&path).with_context(|| path.display().to_string())?;
            }
        }
    }
    std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
    let part = dir.join(format!("{}.{}.part", row.sha256, std::process::id()));
    println!("gtk-baseline: downloading {} ({} bytes)", row.url, row.size);
    let result =
        test_apks::curl_pinned(&row.url, row.size, &part).and_then(|()| verify(&row, &part));
    match result {
        Ok(()) => {
            std::fs::rename(&part, &path).with_context(|| path.display().to_string())?;
            Ok(path)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// Size and sha256 against the row, then the deb's control data against package, version and arch.
fn verify(row: &Row, path: &Path) -> Result<()> {
    let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
    ensure!(
        bytes.len() as u64 == row.size,
        "{}: {} bytes, row says {}",
        path.display(),
        bytes.len(),
        row.size
    );
    let sha256 = test_apks::sha256_hex(&bytes);
    ensure!(
        sha256 == row.sha256,
        "{}: sha256 {sha256}, row says {}",
        path.display(),
        row.sha256
    );
    let out = Command::new("dpkg-deb")
        .arg("-f")
        .arg(path)
        .args(["Package", "Version", "Architecture"])
        .output()
        .context("running dpkg-deb -f")?;
    ensure!(
        out.status.success(),
        "dpkg-deb -f {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let control = String::from_utf8_lossy(&out.stdout);
    for (field, want) in [
        ("Package", &row.package),
        ("Version", &row.version),
        ("Architecture", &row.arch),
    ] {
        let got = control
            .lines()
            .find_map(|line| line.strip_prefix(field)?.strip_prefix(": "));
        ensure!(
            got == Some(want.as_str()),
            "{}: control {field} is {got:?}, row says {want}",
            path.display()
        );
    }
    Ok(())
}

fn cache_dir(root: &Path) -> Result<PathBuf> {
    Ok(Layout::of(root)?.workspace().join("cache").join(CACHE_DIR))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const VALID: &str = r#"
[gtk-4-14]
package = "libgtk-4-1"
version = "4.14.5+ds-0ubuntu0.10"
arch = "riscv64"
url = "https://launchpad.net/ubuntu/+archive/primary/+files/libgtk-4-1_4.14.5+ds-0ubuntu0.10_riscv64.deb"
sha256 = "13ba8cb35de6478e677e09903f4ff5d125857dfa3f241a8ce0a9c0576401e98d"
size = 3531026
library = "usr/lib/riscv64-linux-gnu/libgtk-4.so.1"
"#;

    #[test]
    fn the_pinned_row_parses() {
        let row = parse(VALID).expect("well formed");
        assert_eq!(row.version, "4.14.5+ds-0ubuntu0.10");
        assert_eq!(row.size, 3_531_026);
    }

    #[test]
    fn the_url_must_name_the_deb() {
        // a url of another version's file, with the row's version unchanged
        let other = VALID.replace("libgtk-4-1_4.14.5", "libgtk-4-1_4.18.6");
        assert!(parse(&other).is_err());
    }

    #[test]
    fn the_series_is_major_minor() {
        assert_eq!(series("4.14.5+ds-0ubuntu0.10"), "4.14");
        assert_eq!(series("4.14.0"), "4.14");
        assert_ne!(series("4.18.6"), "4.14");
    }

    /// A cache dir of its own under the system temp dir, emptied first.
    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("xtask-gtk-baseline-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn gtk_names() -> BTreeSet<String> {
        ["gtk_alpha", "gtk_beta", "gtk_gamma"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_second_call_reads_the_cache_not_the_deb() {
        let cache = scratch("hit");
        let row = parse(VALID).expect("well formed");
        let (fetches, extracts) = (Cell::new(0), Cell::new(0));
        let call = || {
            symbols_in(
                &cache,
                &row,
                || {
                    fetches.set(fetches.get() + 1);
                    Ok(PathBuf::from("unused.deb"))
                },
                |_, _, _| {
                    extracts.set(extracts.get() + 1);
                    Ok(gtk_names())
                },
            )
        };
        assert_eq!(call().expect("first call"), gtk_names());
        assert_eq!(call().expect("second call"), gtk_names());
        assert_eq!(extracts.get(), 1, "second call extracted again");
        assert_eq!(fetches.get(), 1, "second call took the deb again");
    }

    #[test]
    fn a_truncated_cache_file_is_rejected_and_rebuilt() {
        let cache = scratch("trunc");
        let row = parse(VALID).expect("well formed");
        let file = cache.join(format!("symbols-{}.txt", row.sha256));
        // header claims 3 names; the cut lands mid-name, so no final newline
        let full = format!(
            "# gtk-baseline symbols v1 sha256={} count=3\ngtk_alpha\ngtk_beta\ngtk_gamma\n",
            row.sha256
        );
        std::fs::write(&file, &full[..full.len() - 6]).expect("write truncated");
        let extracts = Cell::new(0);
        let got = symbols_in(
            &cache,
            &row,
            || Ok(PathBuf::from("unused.deb")),
            |_, _, _| {
                extracts.set(extracts.get() + 1);
                Ok(gtk_names())
            },
        )
        .expect("rebuilt");
        assert_eq!(got, gtk_names());
        assert_eq!(extracts.get(), 1, "truncated cache file was trusted");
        assert_eq!(std::fs::read_to_string(&file).expect("rewritten"), full);
    }
}
