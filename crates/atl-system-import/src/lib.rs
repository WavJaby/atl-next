// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]
//! User-supplied Google apps (plan U1b, D-G3 a, D-G5, D-G6: "user-supplied Google apps (uncertified)"). [`import`] maps a GApps zip or directory the user already has into the data root's
//! partition sources (`partitions/{product,system_ext}`, [`atl_data_root::partitions`]), which atld places at every start. Nothing is fetched (L4): the package is the user's.
//! - Layout: `system/product/**` and `system/system_ext/**` are placed. The flashable zip's installer entries are skipped, never read or placed: `META-INF/**`, the top-level `build.prop` and `toybox`, and `system/addon.d/**`. Any other entry refuses, naming it.
//!   Symlinks, special files and absolute or `..` names refuse.
//! - Signer: a core app ([`CORE_PACKAGES`], matched by manifest package name) must be signed by a digest of the trusted set (the shipped command binds [`GOOGLE_SIGNERS`]; the gate binds the platform role's).
//!   Any other `.apk` the set signed is placed. One it did not sign, or whose signer cannot be read, is skipped with its app dir (see [`app_dir`]) and listed in [`Imported::skipped`]. An APK whose manifest cannot be read is not a core app.
//!   Identity only: AOSP's ApkSignatureVerifier still verifies each signature at the scan.
//! - Refused, nothing written: a core app not signed by the set, microG installed (`apps/<gms|gsf>/apk/base.apk` signed outside the set), `partitions/` present (`remove` first), an atld holding the data root ([`atl_data_root::lock`]),
//!   native code (`lib/<abi>/` of the placed APKs, taken together) for none of the device's ABIs: the installer would refuse it at the scan. The package file is the only source of which ABIs it is built for.
//!   The Play Store is not checked for microG: ATL's billing stub has its name and is signed by the platform role.
//! - Writes: staged in `partitions.import/`, then renamed to `partitions/` (one rename; a crash leaves only the staging dir, which the next import or `remove` clears).

pub use atl_apk_sig as apk_sig;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use atl_data_root::{Item, package_dir, partitions, partitions_dir};
use sha2::{Digest as _, Sha256};

/// A signer's SHA-256 over its DER signing certificate (`PackageManager.hasSigningCertificate(CERT_INPUT_SHA256)`, FW/core/java/android/content/pm/PackageManager.java:11130).
pub type Fingerprint = [u8; 32];

/// The Google certificate AOSP names `PLAY_STORE_USER_CERT` (packages/modules/AdServices pin a6ee8245, adservices/tests/test-util/java/com/android/adservices/common/AdServicesSupportHelper.java:44-46).
/// Any other Google key needs its own citable public source before it joins this set.
pub const GOOGLE_SIGNERS: &[Fingerprint] = &[[
    0xf0, 0xfd, 0x6c, 0x5b, 0x41, 0x0f, 0x25, 0xcb, 0x25, 0xc3, 0xb5, 0x33, 0x46, 0xc8, 0x97, 0x2f,
    0xae, 0x30, 0xf8, 0xee, 0x74, 0x11, 0xdf, 0x91, 0x04, 0x80, 0xad, 0x6b, 0x2d, 0x60, 0xdb, 0x83,
]];

/// The core apps by manifest package name: Google Play services, Google Services Framework, Play Store. Each one present must be signed by [`GOOGLE_SIGNERS`]; a missing one is not an error.
pub const CORE_PACKAGES: &[&str] = &[
    "com.google.android.gms",
    "com.google.android.gsf",
    "com.android.vending",
];
/// The staging dir below the data root: renamed to `partitions/` once complete.
const STAGING: &str = "partitions.import";
/// microG's packages (GmsCore, GsfProxy) by data-root package name.
const MICROG: [&str; 2] = ["com.google.android.gms", "com.google.android.gsf"];
/// The `st_mode` file-type bits of a symlink, in a zip entry's unix mode.
const S_IFLNK: u32 = 0o120000;
const S_IFMT: u32 = 0o170000;

/// One APK placed: its path under the partition root (`product/priv-app/X/X.apk`) and its signer's SHA-256 in hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkSigner {
    pub path: String,
    pub sha256: String,
}

/// What [`import`] did: the APKs placed, and the ones skipped as not verified (listed, not copied), each with why; both in path order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub placed: Vec<ApkSigner>,
    pub skipped: Vec<Skipped>,
}

/// An APK not placed: its path under the partition root and why it is not verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: String,
    pub why: Unverified,
}

/// Why a skipped APK is not verified: its signer was read and is not in the trusted set, or no signer could be read (the reader's reason).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unverified {
    NotGoogle { sha256: String },
    NoSigner { reason: String },
}

impl Unverified {
    fn text(&self) -> String {
        match self {
            Unverified::NotGoogle { sha256 } => {
                format!("not Google-signed (signer sha256 {sha256})")
            }
            Unverified::NoSigner { reason } => format!("no signer read ({reason})"),
        }
    }
}

impl Skipped {
    /// The line the tools print: `skipped: <path>: <why>`.
    pub fn line(&self) -> String {
        format!("skipped: {}: {}", self.path, self.why.text())
    }
}

/// Imports `src` (a GApps zip or a directory) into `data_root`'s partition sources. A core app must be signed by a digest in `trusted`; another APK not signed by one is skipped with its app dir.
/// `abis`: the ABIs the ATL that will run this data root runs (its abilist).
/// Refused, nothing written: see the module doc.
pub fn import(
    src: &Path,
    data_root: &Path,
    trusted: &[Fingerprint],
    abis: &[&str],
) -> Result<Imported> {
    let _lock = atl_data_root::lock(data_root)?;
    ensure!(
        !partitions_dir(data_root).exists(),
        "{}: partitions/ exists (a previous import or a partition source); run `remove` first",
        data_root.display()
    );
    if let Some(pkg) = microg_installed(data_root, trusted)? {
        bail!(
            "microG installed: {pkg} (apps/{pkg}/apk/base.apk) is not signed by the Google signer set; remove microG before importing user-supplied Google apps"
        );
    }
    let mut input = open(src)?;
    let entries = collect(&mut input)?;
    let checked = check(&mut input, &entries, trusted)?;
    ensure!(
        checked.native_abis.is_empty()
            || checked
                .native_abis
                .iter()
                .any(|a| abis.contains(&a.as_str())),
        "{}: its native code is built for {} only, and this ATL install runs {}. Fix: use a package built for one of these, or install ATL with the arm64 engine (`--with engine-arm64`) and use an arm64 package",
        src.display(),
        checked
            .native_abis
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        abis.join(", ")
    );
    let placed: Vec<Entry> = entries
        .into_iter()
        .filter(|e| !checked.skipped_at.iter().any(|dir| e.rel.starts_with(dir)))
        .collect();
    stage(&mut input, &placed, data_root)?;
    Ok(checked.imported)
}

/// Removes the import: `partitions/`, and a staging dir a crash left. Returns whether anything was removed.
pub fn remove(data_root: &Path) -> Result<bool> {
    let _lock = atl_data_root::lock(data_root)?;
    let mut removed = false;
    for dir in [partitions_dir(data_root), data_root.join(STAGING)] {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
            removed = true;
        }
    }
    Ok(removed)
}

/// The files below `partitions/` as Android paths without the leading `/` (`product/priv-app/X/X.apk`); empty when there are none.
pub fn status(data_root: &Path) -> Result<Vec<String>> {
    Ok(partitions(data_root)?
        .into_iter()
        .map(|(_, rel)| rel.display().to_string())
        .collect())
}

/// The first of [`MICROG`] installed in `data_root` whose base APK is signed outside `trusted`.
fn microg_installed(data_root: &Path, trusted: &[Fingerprint]) -> Result<Option<&'static str>> {
    for pkg in MICROG {
        let apk = package_dir(data_root, pkg, Item::Apk).join("base.apk");
        if !apk.is_file() {
            continue;
        }
        let bytes = std::fs::read(&apk).with_context(|| format!("reading {}", apk.display()))?;
        let cert =
            apk_sig::signing_certificate(&bytes).with_context(|| apk.display().to_string())?;
        if !trusted.contains(&fingerprint(cert)) {
            return Ok(Some(pkg));
        }
    }
    Ok(None)
}

/// Where a file's bytes are: a host file (directory input) or an entry index (zip input).
enum Source {
    Path(PathBuf),
    Index(usize),
}

/// The input: a directory, or an open zip archive read entry by entry.
enum Input {
    Dir(PathBuf),
    Zip(zip::ZipArchive<File>),
}

/// One file to place: its path under the partition root and the bytes' source.
struct Entry {
    rel: PathBuf,
    source: Source,
}

fn open(src: &Path) -> Result<Input> {
    let meta = std::fs::metadata(src).with_context(|| format!("reading {}", src.display()))?;
    if meta.is_dir() {
        return Ok(Input::Dir(src.to_path_buf()));
    }
    let file = File::open(src).with_context(|| format!("opening {}", src.display()))?;
    let archive = zip::ZipArchive::new(file)
        .with_context(|| format!("{}: neither a directory nor a zip file", src.display()))?;
    Ok(Input::Zip(archive))
}

impl Input {
    /// Writes the file's bytes to `out`.
    fn copy_to(&mut self, source: &Source, out: &mut dyn Write) -> Result<()> {
        match (self, source) {
            (Input::Dir(_), Source::Path(path)) => {
                std::io::copy(&mut File::open(path)?, out)?;
            }
            (Input::Zip(archive), Source::Index(i)) => {
                std::io::copy(&mut archive.by_index(*i)?, out)?;
            }
            _ => bail!("internal: a source does not belong to its input"),
        }
        Ok(())
    }

    fn read(&mut self, source: &Source) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.copy_to(source, &mut bytes)?;
        Ok(bytes)
    }
}

/// The files of `input` the import places, sorted by path. Refuses any entry outside the layout (see [`place`]), a symlink, a special file, an unsafe name, a duplicate.
fn collect(input: &mut Input) -> Result<Vec<Entry>> {
    let mut raw: Vec<(PathBuf, Source)> = Vec::new();
    match input {
        Input::Dir(base) => walk(base.as_path(), base.as_path(), &mut raw)?,
        Input::Zip(archive) => {
            for i in 0..archive.len() {
                let f = archive.by_index(i)?;
                if f.is_dir() {
                    continue;
                }
                let name = f.name()?.into_owned();
                ensure!(
                    f.unix_mode().is_none_or(|m| m & S_IFMT != S_IFLNK),
                    "{name}: symbolic link refused"
                );
                raw.push((plain(&name)?, Source::Index(i)));
            }
        }
    }
    let mut out = Vec::new();
    for (name, source) in raw {
        if let Some(rel) = place(&name)? {
            out.push(Entry { rel, source });
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    for pair in out.windows(2) {
        ensure!(
            pair[0].rel != pair[1].rel,
            "{}: given twice in the import",
            pair[0].rel.display()
        );
    }
    Ok(out)
}

/// Every regular file below `dir` (depth first, names sorted), as its path relative to `base` and its host path.
fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, Source)>) -> Result<()> {
    let mut entries = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let host = e.path();
        let kind = e.file_type()?;
        if kind.is_dir() {
            walk(base, &host, out)?;
        } else if kind.is_file() {
            let rel = host.strip_prefix(base)?.to_path_buf();
            out.push((rel, Source::Path(host)));
        } else {
            bail!("{}: symbolic link or special file refused", host.display());
        }
    }
    Ok(())
}

/// A zip entry name as a relative path: no leading `/`, no `..`, no `\`, no empty components.
fn plain(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.starts_with('/'),
        "{name}: absolute entry name refused"
    );
    let mut path = PathBuf::new();
    for part in name.split('/').filter(|s| !s.is_empty()) {
        ensure!(
            part != "." && part != ".." && !part.contains('\\'),
            "{name}: unsafe entry name refused"
        );
        path.push(part);
    }
    Ok(path)
}

/// The partition-relative path an entry of the layout places at, or None for an installer entry (skipped: `META-INF/**`, top-level `build.prop` and `toybox`, `system/addon.d/**`). Anything else refuses, naming it.
fn place(name: &Path) -> Result<Option<PathBuf>> {
    let parts = name
        .iter()
        .map(|p| {
            p.to_str()
                .with_context(|| format!("{}: name is not UTF-8", name.display()))
        })
        .collect::<Result<Vec<&str>>>()?;
    Ok(match parts.as_slice() {
        ["META-INF", ..] | ["build.prop"] | ["toybox"] | ["system", "addon.d", ..] => None,
        ["system", "product" | "system_ext", _, ..] => Some(parts[1..].iter().collect()),
        _ => bail!(
            "{}: refused, not in the GApps layout: only system/product and system/system_ext are imported; META-INF/, build.prop, toybox and system/addon.d are skipped",
            name.display()
        ),
    })
}

/// What [`check`] found: the outcome per APK, and the dirs (or lone files) the skipped APKs take with them.
struct Checked {
    imported: Imported,
    skipped_at: Vec<PathBuf>,
    /// The ABIs the placed APKs ship native libraries for; empty when they ship none.
    native_abis: BTreeSet<String>,
}

/// Reads each APK's signer and package name. An APK `trusted` signed is placed. Any other is skipped with its [`app_dir`], unless it is a core app by name: that refuses.
/// A placed APK sharing a dir with a skipped one refuses too: the skip would drop it with its dir. An unreadable name means not a core app, and an unreadable signer means not verified: both skip.
/// Refuses an input with no APK.
fn check(input: &mut Input, entries: &[Entry], trusted: &[Fingerprint]) -> Result<Checked> {
    let mut imported = Imported::default();
    let mut skipped_at = Vec::new();
    let mut placed_at = Vec::new();
    let mut native_abis = BTreeSet::new();
    for e in entries
        .iter()
        .filter(|e| e.rel.extension().is_some_and(|x| x == "apk"))
    {
        let path = e.rel.display().to_string();
        let bytes = input.read(&e.source)?;
        let signer = apk_sig::signing_certificate(&bytes)
            .map(fingerprint)
            .map_err(|e| format!("{e:#}"));
        let core = package_name(&bytes).is_ok_and(|p| CORE_PACKAGES.contains(&p.as_str()));
        let why = match signer {
            Ok(fp) if trusted.contains(&fp) => {
                placed_at.push(e.rel.clone());
                add_native_abis(&bytes, &mut native_abis).with_context(|| path.clone())?;
                imported.placed.push(ApkSigner {
                    path,
                    sha256: hex(&fp),
                });
                continue;
            }
            Ok(fp) => Unverified::NotGoogle { sha256: hex(&fp) },
            Err(reason) => Unverified::NoSigner { reason },
        };
        ensure!(
            !core,
            "{path}: {}; a core app must be signed by the Google signer set",
            why.text()
        );
        skipped_at.push(app_dir(&e.rel));
        imported.skipped.push(Skipped { path, why });
    }
    ensure!(
        !imported.placed.is_empty() || !imported.skipped.is_empty(),
        "no APK under system/product or system/system_ext: nothing to import"
    );
    if let Some(placed) = placed_at
        .iter()
        .find(|c| skipped_at.iter().any(|dir| c.starts_with(dir)))
    {
        bail!(
            "{}: shares its directory with an app that is not Google-signed (skipped); the import places this app, so it cannot skip that directory",
            placed.display()
        );
    }
    Ok(Checked {
        imported,
        skipped_at,
        native_abis,
    })
}

/// Adds the `<abi>` of every `lib/<abi>/lib*.so` of an APK: the entries PackageManager picks an app's ABI from (frameworks/base/core/jni/com_android_internal_content_NativeLibraryHelper.cpp findSupportedAbi).
fn add_native_abis(apk: &[u8], into: &mut BTreeSet<String>) -> Result<()> {
    let zip = zip::ZipArchive::new(Cursor::new(apk))?;
    for name in zip.file_names() {
        let name = name?;
        let Some((abi, file)) = name.strip_prefix("lib/").and_then(|n| n.split_once('/')) else {
            continue;
        };
        if !file.contains('/') && file.starts_with("lib") && file.ends_with(".so") {
            into.insert(abi.to_owned());
        }
    }
    Ok(())
}

/// The dir an app occupies: its first three parts (`product/app/X`). A path with three parts or fewer (`product/app/X.apk`) is its own unit.
fn app_dir(rel: &Path) -> PathBuf {
    let parts: Vec<Component> = rel.components().collect();
    if parts.len() > 3 {
        parts[..3].iter().collect()
    } else {
        rel.to_path_buf()
    }
}

/// The `package` of an APK's AndroidManifest.xml (binary XML, the zip entry read here).
fn package_name(apk: &[u8]) -> Result<String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(apk))?;
    let mut manifest = Vec::new();
    zip.by_name("AndroidManifest.xml")?
        .read_to_end(&mut manifest)?;
    apk_sig::manifest_package(&manifest)
}

/// Writes `entries` into a staging dir and renames it to `partitions/`. A failure removes the staging dir.
fn stage(input: &mut Input, entries: &[Entry], data_root: &Path) -> Result<()> {
    let staging = data_root.join(STAGING);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .with_context(|| format!("removing {}", staging.display()))?;
    }
    if let Err(e) = write_entries(input, entries, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    std::fs::rename(&staging, partitions_dir(data_root))
        .with_context(|| format!("placing {}", staging.display()))
}

/// Writes `entries` under `staging`, which exists after this even when nothing is placed (every APK skipped): the rename to `partitions/` needs it.
fn write_entries(input: &mut Input, entries: &[Entry], staging: &Path) -> Result<()> {
    std::fs::create_dir_all(staging)?;
    for e in entries {
        let dest = staging.join(&e.rel);
        std::fs::create_dir_all(dest.parent().context("a placed file has a parent dir")?)?;
        let mut out =
            File::create(&dest).with_context(|| format!("creating {}", dest.display()))?;
        input.copy_to(&e.source, &mut out)?;
    }
    Ok(())
}

fn fingerprint(der: &[u8]) -> Fingerprint {
    let digest = Sha256::digest(der);
    let mut fp = [0u8; 32];
    fp.copy_from_slice(&digest);
    fp
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_places_product_and_system_ext_only() {
        let at = |s: &str| place(Path::new(s)).map_err(|e| format!("{e:#}"));
        assert_eq!(at("META-INF/CERT.RSA"), Ok(None));
        assert_eq!(at("META-INF/com/google/android/update-binary"), Ok(None));
        assert_eq!(at("build.prop"), Ok(None));
        assert_eq!(at("toybox"), Ok(None));
        assert_eq!(at("system/addon.d/70-gapps.sh"), Ok(None));
        // installer names match exactly: below them, nested, or elsewhere, they refuse
        assert!(at("build.prop/x").is_err());
        assert!(at("toybox/x").is_err());
        assert!(at("tools/toybox").is_err());
        assert!(at("system/build.prop").is_err());
        assert_eq!(
            at("system/product/etc/permissions/x.xml"),
            Ok(Some(PathBuf::from("product/etc/permissions/x.xml")))
        );
        assert_eq!(
            at("system/system_ext/priv-app/Y/Y.apk"),
            Ok(Some(PathBuf::from("system_ext/priv-app/Y/Y.apk")))
        );
        let refused = at("system/app/Bad/Bad.apk").unwrap_err();
        assert!(refused.contains("system/app/Bad/Bad.apk"), "{refused}");
        assert!(at("system/product").is_err());
        assert!(at("readme.txt").is_err());
    }

    #[test]
    fn names_stay_below_the_root() {
        assert!(plain("../x").is_err());
        assert!(plain("/etc/x").is_err());
        assert!(plain("system/a\\..\\b").is_err());
        assert_eq!(
            plain("system//product/a").unwrap(),
            Path::new("system/product/a")
        );
    }

    #[test]
    fn fingerprint_is_sha256_of_the_der_bytes() {
        // SHA-256 of the empty string (FIPS 180-2 example): an independent value, not the code under test's output
        assert_eq!(
            hex(&fingerprint(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
