// SPDX-License-Identifier: AGPL-3.0-or-later
//! The package parse cache (AOSP PackageCacher, services/core/java/com/android/server/pm/parsing/PackageCacher.java): the installer's frames of each package the boot scan parsed, under
//! `<data root>/package_cache/<partitions fingerprint>/` (AOSP: `/data/system/package_cache/<fingerprint>/`); a dir of another fingerprint goes at start (PackageManagerServiceUtils.preparePackageParserCache).
//! Only atld reaches it: no spawn mounts it or a parent of it. /data/system is not the place: every system-uid process has that writable, and an entry decides a package's signers and uid.
//! Hit = everything the installer read is unchanged ([`Key`]). AOSP compares the package's mtime with the entry's, in seconds; here every file's size and mtime (ns) must be equal, and the runtime's
//! files too: a dirty checkout rewrites APKs, jars and libraries in place under one fingerprint.
//! Only a parse that succeeded is stored. No failure here fails a scan: the package is parsed instead.

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use atl_broker::installer_end::InstallerEnd;
use atl_services_types::installer_output::{Kind, frames, write_frame};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::log;

/// One file or dir the installer reads, links followed. A dir carries no size or mtime: its entries are listed themselves, and an empty one still counts (a package's `lib/<isa>` steers its ABI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stat {
    path: String,
    /// (size, mtime in ns); None: a dir
    file: Option<(u64, i64)>,
}

/// The package dir's top-level `oat/` (AOSP `oat/<isa>/`): compiled files, written by install and idle compile. The parse does not read them, so they stay out of [`Key`].
const COMPILED_DIR: &str = "oat";

/// Everything below `root` (or `root` itself, a file), in path order, minus the top-level entries named in `skip`. A dir is entered once, so a link cycle ends.
fn tree(root: &Path, skip: &[&str]) -> Result<Vec<Stat>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut todo = vec![root.to_owned()];
    while let Some(path) = todo.pop() {
        if path.parent() == Some(root)
            && path
                .file_name()
                .is_some_and(|n| skip.iter().any(|s| n == *s))
        {
            continue;
        }
        let rel = path.strip_prefix(root)?.to_string_lossy().into_owned();
        let m = match std::fs::metadata(&path) {
            Ok(m) => m,
            // a dangling link: the installer cannot open it either, and one that resolves later is a change
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && path.is_symlink() => {
                out.push(Stat {
                    path: format!("{rel} (dangling)"),
                    file: None,
                });
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if m.is_dir() {
            if seen.insert((m.dev(), m.ino())) {
                for e in std::fs::read_dir(&path)
                    .with_context(|| format!("reading {}", path.display()))?
                {
                    todo.push(e?.path());
                }
            }
            out.push(Stat {
                path: rel,
                file: None,
            });
        } else {
            let ns = m.mtime() * 1_000_000_000 + m.mtime_nsec();
            out.push(Stat {
                path: rel,
                file: Some((m.len(), ns)),
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The digest of what every installer run of this start reads besides its package: `facts` (environment, properties) and the runtime's files `trees`, each as (the path the installer sees, the host path).
pub fn runtime_inputs(
    facts: impl IntoIterator<Item = String>,
    trees: impl IntoIterator<Item = (PathBuf, PathBuf)>,
) -> Result<String> {
    let mut digest = Sha256::new();
    let mut eat = |s: &str| {
        digest.update(s.len().to_le_bytes());
        digest.update(s);
    };
    for f in facts {
        eat(&f);
    }
    for (at, host) in trees.into_iter().collect::<BTreeSet<_>>() {
        eat(&at.to_string_lossy());
        for s in tree(&host, &[])? {
            eat(&s.path);
            eat(&format!("{:?}", s.file));
        }
    }
    Ok(hex(digest.finalize()))
}

/// What one parse depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    /// The package dir's Android path.
    dir: String,
    /// The installer's arguments, without `--launcher-icons` ([`Header::icons`]).
    args: Vec<String>,
    /// [`runtime_inputs`].
    runtime: String,
    files: Vec<Stat>,
}

impl Key {
    /// Read before the parse: a file changed while the installer runs then differs at the next start.
    pub fn of(dir: &str, args: Vec<String>, runtime: &str, host_dir: &Path) -> Result<Key> {
        Ok(Key {
            dir: dir.to_owned(),
            args,
            runtime: runtime.to_owned(),
            files: tree(host_dir, &[COMPILED_DIR])?,
        })
    }

    /// Why a parse under `self` does not stand for `now`; None: it does.
    fn differs(&self, now: &Key) -> Option<&'static str> {
        [
            (self.dir != now.dir, "another package dir"),
            (self.args != now.args, "installer options changed"),
            (self.runtime != now.runtime, "runtime changed"),
            (self.files != now.files, "package files changed"),
        ]
        .into_iter()
        .find_map(|(d, why)| d.then_some(why))
    }
}

/// The frames an entry holds: raised when the installer writes a new kind or another layout, so an older entry is never read as a package that lacks the fact.
const FORMAT: u32 = 1;

/// An entry's first line, JSON; the frames follow it.
#[derive(Serialize, Deserialize)]
struct Header {
    /// [`FORMAT`] of the atld that wrote the entry; a header without one does not decode, so its package is parsed again.
    format: u32,
    key: Key,
    /// The `--launcher-icons` argument the frames were drawn with: drawing is asked for per start (the desktop lacks the icons), not a property of the parse.
    icons: Option<String>,
    /// Of the frames: a cut or damaged entry is none.
    sha256: String,
}

pub struct PackageCache {
    dir: PathBuf,
}

impl PackageCache {
    /// The cache of partitions fingerprint `fingerprint` in `data_root`; every other entry of the cache's base dir goes.
    pub fn open(data_root: &Path, fingerprint: &str) -> PackageCache {
        let base = atl_data_root::package_cache_dir(data_root);
        let dir = base.join(fingerprint);
        if let Err(e) = Self::sweep(&base, &dir) {
            log(format_args!("package cache: {e:#}"));
        }
        PackageCache { dir }
    }

    fn sweep(base: &Path, keep: &Path) -> Result<()> {
        std::fs::create_dir_all(keep).with_context(|| format!("creating {}", keep.display()))?;
        for e in std::fs::read_dir(base)? {
            let e = e?;
            let path = e.path();
            if path == keep {
                continue;
            }
            if e.file_type()?.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            }
            .with_context(|| format!("removing {}", path.display()))?;
            log(format_args!("package cache: removed {}", path.display()));
        }
        Ok(())
    }

    /// One package's scan: the cached frames written to `out` and [`InstallerEnd::Parsed`], or `parse` (the installer, which writes `out`) and its end; a parse that succeeded is stored. The bool: served from the cache.
    /// `key` None: no cache for this package. `icons`: the installer's `--launcher-icons` argument of this start.
    pub fn scan(
        &self,
        key: Option<&Key>,
        icons: Option<&str>,
        out: &Path,
        parse: impl FnOnce() -> Result<InstallerEnd>,
    ) -> Result<(InstallerEnd, bool)> {
        let cached = key.and_then(|k| match self.load(k, icons) {
            Ok(frames) => Some(frames),
            Err(why) => {
                log(format_args!("scan {}: not cached: {why:#}", k.dir));
                None
            }
        });
        let hit = cached.is_some();
        let end = match cached {
            Some(frames) => {
                std::fs::write(out, frames)
                    .with_context(|| format!("writing {}", out.display()))?;
                InstallerEnd::Parsed
            }
            None => {
                let end = parse()?;
                if let (InstallerEnd::Parsed, Some(k)) = (&end, key)
                    && let Err(e) = self.store(k, icons, out)
                {
                    log(format_args!("scan {}: not stored: {e:#}", k.dir));
                }
                end
            }
        };
        Ok((end, hit))
    }

    /// `/data/app/a.b` -> `data@app@a.b`. Two dirs of one name are told apart by [`Key::dir`].
    fn entry(&self, key: &Key) -> PathBuf {
        self.dir
            .join(key.dir.trim_start_matches('/').replace('/', "@"))
    }

    /// The frames stored for `key`, their icons only when `icons` asks for them. An entry that does not serve is deleted; the error says why.
    fn load(&self, key: &Key, icons: Option<&str>) -> Result<Vec<u8>> {
        let path = self.entry(key);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!("no entry"),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Err(e).context("reading its entry");
            }
        };
        let served = Self::serve(&bytes, key, icons);
        if served.is_err() {
            // left behind, it is only judged again; `store` renames over it
            let _ = std::fs::remove_file(&path);
        }
        served
    }

    fn serve(bytes: &[u8], key: &Key, icons: Option<&str>) -> Result<Vec<u8>> {
        let end = bytes
            .iter()
            .position(|b| *b == b'\n')
            .context("damaged entry: no header")?;
        let header: Header =
            serde_json::from_slice(&bytes[..end]).context("damaged entry: header")?;
        let body = &bytes[end + 1..];
        ensure!(
            header.format == FORMAT,
            "entry of format {}, not {FORMAT}",
            header.format
        );
        ensure!(
            hex(Sha256::digest(body)) == header.sha256,
            "damaged entry: frames"
        );
        if let Some(why) = header.key.differs(key) {
            anyhow::bail!(why);
        }
        let parts = frames(body)?;
        if icons.is_some() && header.icons.as_deref() != icons {
            ensure!(
                parts.iter().all(|f| f.kind != Kind::LauncherActivity),
                "icons wanted"
            );
        }
        let mut out = Vec::with_capacity(body.len());
        for f in parts
            .iter()
            .filter(|f| icons.is_some() || f.kind != Kind::LauncherIcon)
        {
            write_frame(&mut out, f.kind, f.parcel)?;
        }
        Ok(out)
    }

    /// Stores the frames the installer wrote to `out`: a temporary file renamed into place, so a killed atld leaves no half entry. Not synced: [`Header::sha256`] finds one a power loss cut.
    fn store(&self, key: &Key, icons: Option<&str>, out: &Path) -> Result<()> {
        let body = std::fs::read(out).with_context(|| format!("reading {}", out.display()))?;
        let mut bytes = serde_json::to_vec(&Header {
            format: FORMAT,
            key: key.clone(),
            icons: icons.map(str::to_owned),
            sha256: hex(Sha256::digest(&body)),
        })?;
        bytes.push(b'\n');
        bytes.extend(body);
        let path = self.entry(key);
        let tmp = path.with_added_extension("tmp");
        std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("renaming to {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::{Duration, SystemTime};

    use super::*;

    const DIR_AT: &str = "/packages/a.b";
    const ICONS: Option<&str> = Some("--launcher-icons=256");

    /// A data root with one package dir (base.apk, an empty lib/x86_64) and the count of installer runs.
    struct Fixture {
        root: PathBuf,
        runs: Cell<u32>,
        launcher: bool,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let root =
                std::env::temp_dir().join(format!("atl-pkgcache-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("pkg/lib/x86_64")).unwrap();
            std::fs::write(root.join("pkg/base.apk"), b"one").unwrap();
            Fixture {
                root,
                runs: Cell::new(0),
                launcher: true,
            }
        }

        fn key(&self) -> Key {
            Key::of(DIR_AT, vec!["-Xa".into()], "rt", &self.root.join("pkg")).unwrap()
        }

        fn entry(&self) -> PathBuf {
            self.root.join("package_cache/fp/packages@a.b")
        }

        /// The frames of an installer run: a package, with a launcher activity its label and (asked for) icon.
        fn frames(&self, icons: bool) -> Vec<u8> {
            let mut b = Vec::new();
            write_frame(&mut b, Kind::Package, &[1, 2, 3, 4]).unwrap();
            if self.launcher {
                write_frame(&mut b, Kind::LauncherActivity, &[5]).unwrap();
                if icons {
                    write_frame(&mut b, Kind::LauncherIcon, &[6]).unwrap();
                }
            }
            b
        }

        /// One start's scan of the package under fingerprint `fp`: (served from the cache, the frames replied).
        fn start_as(&self, fp: &str, key: &Key, icons: Option<&str>) -> (bool, Vec<u8>) {
            let cache = PackageCache::open(&self.root, fp);
            let out = self.root.join("out.frames");
            let _ = std::fs::remove_file(&out);
            let before = self.runs.get();
            let (end, served) = cache
                .scan(Some(key), icons, &out, || {
                    self.runs.set(self.runs.get() + 1);
                    std::fs::write(&out, self.frames(icons.is_some()))?;
                    Ok(InstallerEnd::Parsed)
                })
                .expect("the scan goes on");
            assert_eq!(end, InstallerEnd::Parsed);
            let hit = self.runs.get() == before;
            assert_eq!(served, hit, "a hit is told as one");
            (hit, std::fs::read(&out).unwrap())
        }

        fn start(&self, icons: Option<&str>) -> (bool, Vec<u8>) {
            self.start_as("fp", &self.key(), icons)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn an_unchanged_package_is_served_without_a_parse() {
        let f = Fixture::new("hit");
        assert_eq!(f.start(None), (false, f.frames(false)));
        assert_eq!(f.start(None), (true, f.frames(false)));
    }

    #[test]
    fn a_same_size_rewrite_is_parsed() {
        let f = Fixture::new("rewrite");
        let apk = f.root.join("pkg/base.apk");
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let set = |t| {
            std::fs::File::options()
                .write(true)
                .open(&apk)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        set(at);
        f.start(None);
        std::fs::write(&apk, b"two").unwrap();
        // one nanosecond: AOSP's whole seconds would call it the same file
        set(at + Duration::from_nanos(1));
        assert!(!f.start(None).0);
        assert!(f.start(None).0);
    }

    #[test]
    fn an_added_or_removed_file_is_parsed() {
        let f = Fixture::new("files");
        f.start(None);
        let split = f.root.join("pkg/split_x.apk");
        std::fs::write(&split, b"x").unwrap();
        assert!(!f.start(None).0, "added");
        std::fs::remove_file(&split).unwrap();
        assert!(!f.start(None).0, "removed");
        // the installer picks the ABI by its library dir: an empty dir counts
        std::fs::remove_dir(f.root.join("pkg/lib/x86_64")).unwrap();
        assert!(!f.start(None).0, "removed library dir");
        assert!(f.start(None).0);
    }

    /// `oat/` beside the APK is compiled output, not an input of the parse: adding, rewriting and removing it serves the entry.
    #[test]
    fn compiled_files_do_not_cause_a_parse() {
        let f = Fixture::new("oat");
        f.start(None);
        let isa = f.root.join("pkg/oat/x86_64");
        std::fs::create_dir_all(&isa).unwrap();
        std::fs::write(isa.join("base.odex"), b"code").unwrap();
        std::fs::write(isa.join("base.vdex"), b"vdex").unwrap();
        assert!(f.start(None).0, "added");
        std::fs::write(isa.join("base.odex"), b"longer code").unwrap();
        assert!(f.start(None).0, "rewritten");
        std::fs::remove_dir_all(f.root.join("pkg/oat")).unwrap();
        assert!(f.start(None).0, "removed");
    }

    /// Only the top level is skipped: a nested `oat` dir is still an input.
    #[test]
    fn a_nested_oat_dir_is_still_parsed() {
        let f = Fixture::new("nested-oat");
        f.start(None);
        std::fs::create_dir_all(f.root.join("pkg/lib/x86_64/oat")).unwrap();
        assert!(!f.start(None).0);
    }

    #[test]
    fn changed_options_or_runtime_are_parsed() {
        let f = Fixture::new("inputs");
        f.start(None);
        let mut key = f.key();
        key.args.push("-Xb".into());
        assert!(!f.start_as("fp", &key, None).0, "options");
        key.runtime = "rt2".into();
        assert!(!f.start_as("fp", &key, None).0, "runtime");
        assert!(f.start_as("fp", &key, None).0);
    }

    /// The runtime digest moves with a fact and with a jar rewritten in place, and with nothing else.
    #[test]
    fn runtime_inputs_follow_facts_and_files() {
        let f = Fixture::new("runtime");
        let pkg = f.root.join("pkg");
        let of =
            |fact: &str| runtime_inputs([fact.to_owned()], [("/r".into(), pkg.clone())]).unwrap();
        let first = of("abilist=x86_64");
        assert_eq!(of("abilist=x86_64"), first);
        assert_ne!(of("abilist=x86_64,x86"), first);
        std::fs::write(pkg.join("base.apk"), b"longer").unwrap();
        assert_ne!(of("abilist=x86_64"), first);
    }

    #[test]
    fn another_fingerprint_wipes_the_old_dir() {
        let f = Fixture::new("fingerprint");
        f.start(None);
        assert!(f.entry().is_file());
        assert!(!f.start_as("fp2", &f.key(), None).0);
        assert!(!f.root.join("package_cache/fp").exists());
        assert!(f.start_as("fp2", &f.key(), None).0);
    }

    /// An entry from before the format field, or of another format, is parsed again: its frames may lack a kind this build decides by.
    #[test]
    fn an_entry_of_another_format_is_parsed() {
        let f = Fixture::new("format");
        f.start(None);
        let whole = String::from_utf8(std::fs::read(f.entry()).unwrap()).unwrap();
        assert!(whole.starts_with("{\"format\":1,"));
        for old in ["{", "{\"format\":0,"] {
            std::fs::write(f.entry(), whole.replacen("{\"format\":1,", old, 1)).unwrap();
            assert_eq!(f.start(None), (false, f.frames(false)), "{old}");
            assert!(f.start(None).0, "{old}: stored again");
        }
    }

    #[test]
    fn a_damaged_entry_is_deleted_and_parsed() {
        let f = Fixture::new("damaged");
        f.start(None);
        let whole = std::fs::read(f.entry()).unwrap();
        let mut flipped = whole.clone();
        *flipped.last_mut().unwrap() ^= 1;
        // a frame's boundary: what is left still splits into frames
        let launcher_frame = 8 + 1;
        for (what, bytes) in [
            ("flipped", flipped),
            ("cut in the header", whole[..20].to_vec()),
            (
                "cut at a frame",
                whole[..whole.len() - launcher_frame].to_vec(),
            ),
            ("empty", vec![]),
        ] {
            std::fs::write(f.entry(), bytes).unwrap();
            let cache = PackageCache::open(&f.root, "fp");
            assert!(cache.load(&f.key(), None).is_err(), "{what}");
            assert!(!f.entry().exists(), "{what}: deleted");
            assert_eq!(f.start(None), (false, f.frames(false)), "{what}");
            assert!(f.start(None).0, "{what}: stored again");
        }
    }

    #[test]
    fn a_failed_write_does_not_fail_the_scan() {
        let f = Fixture::new("write");
        // a file where the cache's dir belongs: neither the sweep nor a store succeeds
        std::fs::write(f.root.join("package_cache"), b"").unwrap();
        assert_eq!(f.start(None), (false, f.frames(false)));
        assert!(!f.start(None).0);
    }

    #[test]
    fn a_refused_parse_is_not_stored() {
        let f = Fixture::new("refused");
        let cache = PackageCache::open(&f.root, "fp");
        let refused = || InstallerEnd::Refused("parse error -108: x".into());
        let end = cache
            .scan(Some(&f.key()), None, &f.root.join("out.frames"), || {
                Ok(refused())
            })
            .unwrap();
        assert_eq!(end, (refused(), false));
        assert!(!f.entry().exists());
    }

    /// Icons are drawn once: a start that wants none drops them from the reply, one that wants them again gets the stored ones, and only an entry drawn without them is parsed for them.
    #[test]
    fn icons_are_served_only_when_asked() {
        let mut f = Fixture::new("icons");
        assert!(!f.start(None).0);
        assert_eq!(f.start(ICONS), (false, f.frames(true)));
        assert_eq!(f.start(None), (true, f.frames(false)));
        assert_eq!(f.start(ICONS), (true, f.frames(true)));
        // nothing to draw: a package without a launcher activity has no icon to miss
        f.launcher = false;
        std::fs::remove_file(f.entry()).unwrap();
        f.start(None);
        assert!(f.start(ICONS).0);
    }
}
