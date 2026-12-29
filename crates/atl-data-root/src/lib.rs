// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]
//! The data root's layout (`--data-root`, default `$XDG_DATA_HOME/atl`, kept across runs) and the one-time move of the old single device tree into it.
//! - `apps/<package>/`: one host root per package (maintainer layout 2026-10-29): `apk` (code, ro at `/data/app/<package>`), `data` (`/data/user/0/<package>`, its `cache`/`code_cache` inside as on AOSP),
//!   `data_de` (device-protected `/data/user_de/0/<package>`), `external/{data,obb}` (`/storage/emulated/0/Android/{data,obb}/<package>`). System packages' data lives here like any package's.
//! - `device/data/`: what is not yet per package: `system/` (SettingsProvider's /data/system), `dalvik-cache/`, `app/vmdl<session>.tmp` install staging (same filesystem as `apps/`, so commit is a rename), and `misc_ce/0/checkin` for GMS check-in metadata.
//!   Later slices move them (system state -> `system/`, regenerable state -> the XDG cache root).
//! - `system/`: the services' own state, no Android path (atl-services `--system-dir`): `shortcut_service/`, user 0's shortcuts (atl_services::shortcut); `package-state.json`, user 0's component enabled settings (atl_services::package_state);
//!   `system_ce/0/accounts_ce.db` and `system_de/0/accounts_de.db`, the account service's AccountsDb databases at AOSP's relative paths (atl_services::account_store);
//!   `packages.json`, every package's appId, code path, version and flags and the shared users' appIds (atl_services::package_settings, packages.xml's role).
//! - `package_cache/<partitions fingerprint>/`: atld's package parses (AOSP's /data/system/package_cache). In no process's view, `system/` and `device/data/system` being writable in some: an entry decides a package's signers and uid.
//! - `code_view/`: the packages' code as an app sees it at /data/app, derived: hard links to `apps/<package>/apk`, so no second copy and the same filesystem ([`code_view_dir`]). Deleting it loses nothing.
//! - `partitions/{product,system_ext}/`: the per-user partition sources (plan U1a, D-G3 a): every file below them is placed at the same path in the runtime root's /product or /system_ext at start ([`partitions`]).
//!   Nothing else is a source: a file under another name, a link or a special file refuses the start. Read-only in every process that sees a partition.
//! - `.format`: the layout version ([`stamp`]); an unstamped root is format 1.
//! - `.lock`: held by the one atld using the root ([`lock`]), its pid inside.
//! - `run/`: `atl run`'s own; `run/root` is the runtime root of the product's atld, its control socket inside ([`holder`]).
//!
//! Beside it, the cache root ([`cache_root`], `$XDG_CACHE_HOME/atl` for the user's data root): `apps/<package>/xdg-cache`, the package's host libraries' cache home ([`xdg_cache_dir`]),
//! and `apps/<package>/profiles/{cur,ref}`, its ART profiles ([`profile_cur_dir`], [`profile_ref_dir`]). Deleting it loses time, the current profile (made again by the app) and the reference profile (not made again: a cloud profile put there is lost).

pub mod holder;

pub use holder::{control_socket, run_root};

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use atl_android_paths::valid_package_name;
use atl_flock::{Flock, Mode};

/// The Android partitions a per-user partition source may hold, as their paths in the runtime root (`/product`, `/system_ext`); the source dir names are these without `/`.
pub const PARTITION_SOURCES: [&str; 2] =
    [atl_android_paths::PRODUCT, atl_android_paths::SYSTEM_EXT];

const MISC_CE_ROOT_MODE: u32 = 0o551;
const MISC_CE_USER_MODE: u32 = 0o1771;
const CHECKIN_DIR_MODE: u32 = 0o770;

/// One per-package dir: its name under `apps/<package>/` and where the old device tree (`device/`, before 2026-11-17's per-package layout) kept it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Apk,
    Data,
    DataDe,
    External,
}

impl Item {
    pub const ALL: [Item; 4] = [Item::Apk, Item::Data, Item::DataDe, Item::External];

    pub fn name(self) -> &'static str {
        match self {
            Item::Apk => "apk",
            Item::Data => "data",
            Item::DataDe => "data_de",
            Item::External => "external",
        }
    }

    /// The parent dir of this item's per-package dirs in the old device tree, relative to the data root.
    fn legacy_parent(self) -> &'static str {
        match self {
            Item::Apk => "device/data/app",
            Item::Data => "device/data/user/0",
            Item::DataDe => "device/data/user_de/0",
            Item::External => "device/external",
        }
    }
}

/// `apps/<package>/<item>` under `data_root`.
pub fn package_dir(data_root: &Path, package: &str, item: Item) -> PathBuf {
    data_root.join("apps").join(package).join(item.name())
}

/// The root of what can be made again, for `data_root`: the user's data root has the desktop's cache dir (`$XDG_CACHE_HOME/atl`); any other root keeps its own inside it (`cache/`), so a test's or a second root neither reads nor leaves anything in the user's.
pub fn cache_root(data_root: &Path) -> PathBuf {
    let user = atl_platform_host::user_data_root();
    cache_root_in(
        data_root,
        user.as_deref(),
        atl_platform_host::user_cache_root(),
    )
}

fn cache_root_in(
    data_root: &Path,
    user_data: Option<&Path>,
    user_cache: Option<PathBuf>,
) -> PathBuf {
    user_cache
        .filter(|_| user_data == Some(data_root))
        .unwrap_or_else(|| data_root.join("cache"))
}

/// `apps/<package>/xdg-cache` under `cache_root`: the cache home of the host libraries in `package`'s processes (Mesa's shader cache), bound at `atl_android_paths::DATA_XDG_CACHE`.
/// One per package and in no other package's view: the package can write it, and its driver runs what it reads there.
pub fn xdg_cache_dir(cache_root: &Path, package: &str) -> PathBuf {
    cache_root.join("apps").join(package).join("xdg-cache")
}

/// `apps/<package>/profiles/cur` under `cache_root`: the profile the app's ART saver writes while it runs, bound writable at `atl_android_paths::PROFILES_CUR/<package>`.
/// AOSP's "clear cache" empties it; a new one is made by the saver, so deleting it loses only the profile.
pub fn profile_cur_dir(cache_root: &Path, package: &str) -> PathBuf {
    profiles_dir(cache_root, package).join("cur")
}

/// `apps/<package>/profiles/ref` under `cache_root`: the reference profile, written only by atld's compile step and bound read-only at `atl_android_paths::PROFILES_REF/<package>`.
pub fn profile_ref_dir(cache_root: &Path, package: &str) -> PathBuf {
    profiles_dir(cache_root, package).join("ref")
}

/// `apps/<package>/used` under `cache_root`: empty, its modification time = when the app was last started (AOSP PackageUsage), the idle compile's order.
pub fn dexopt_used_file(cache_root: &Path, package: &str) -> PathBuf {
    cache_root.join("apps").join(package).join("used")
}

/// `apps/<package>/dexopt-seen` under `cache_root`: what the idle compile's last finished look at the package ran on, compiled, nothing to do or failed, so it looks again only once that changes.
pub fn dexopt_record_file(cache_root: &Path, package: &str) -> PathBuf {
    cache_root.join("apps").join(package).join("dexopt-seen")
}

fn profiles_dir(cache_root: &Path, package: &str) -> PathBuf {
    cache_root.join("apps").join(package).join("profiles")
}

/// Makes both profile dirs of `package` (mode 0700, as AOSP's `cur` dir is 0700 under the app uid) and returns them as (cur, ref).
/// Called before the app starts: the saver opens `primary.prof` with `O_CREAT` but does not make its directory.
pub fn prepare_profiles(cache_root: &Path, package: &str) -> Result<(PathBuf, PathBuf)> {
    use std::os::unix::fs::DirBuilderExt;
    let cur = profile_cur_dir(cache_root, package);
    let rf = profile_ref_dir(cache_root, package);
    for dir in [&cur, &rf] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    Ok((cur, rf))
}

/// The tree not yet split per package: `device/data`, Android's /data minus the packages' dirs.
pub fn device_data(data_root: &Path) -> PathBuf {
    data_root.join("device").join("data")
}

/// Creates AOSP's user-0 check-in storage path before app processes start; ATL keeps host ownership and mirrors AOSP's permission bits.
pub fn prepare_checkin(data_root: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    // init.rc: misc_ce 0551 system:misc; FsCrypt.cpp: user dir 01771 system:misc; vold_prepare_subdirs.cpp: checkin 0770 system:cache.
    let misc_ce = device_data(data_root).join("misc_ce");
    let user = misc_ce.join("0");
    let checkin = user.join("checkin");
    // Create every child before 0551 removes write access to misc_ce.
    std::fs::create_dir_all(&checkin).with_context(|| format!("creating {}", checkin.display()))?;
    for (path, mode) in [
        (&misc_ce, MISC_CE_ROOT_MODE),
        (&user, MISC_CE_USER_MODE),
        (&checkin, CHECKIN_DIR_MODE),
    ] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("setting mode on {}", path.display()))?;
    }
    Ok(checkin)
}

/// The data root's lock (shared-atld T3): `flock(LOCK_EX | LOCK_NB)` on `<data_root>/.lock`, held while the returned [`Flock`] lives and free as soon as it drops (the kernel drops it with the process: a crash leaves no stale lock).
/// The holder's pid is written into the file; a second atld on the root fails naming it.
pub fn lock(data_root: &Path) -> Result<Flock> {
    std::fs::create_dir_all(data_root)?;
    let path = holder::lock_file(data_root);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let Some(mut lock) = Flock::try_take(file, Mode::Exclusive)
        .with_context(|| format!("flock {}", path.display()))?
    else {
        let holder = std::fs::read_to_string(&path).unwrap_or_default();
        anyhow::bail!(
            "data root {}: in use by atld pid {} ({} is locked); {} ends it",
            data_root.display(),
            holder.trim(),
            path.display(),
            holder::stop_command(data_root)
        );
    };
    let file = lock.file();
    file.set_len(0)?;
    write!(file, "{}", std::process::id())?;
    file.flush()?;
    Ok(lock)
}

/// The layout version this build reads and writes; bumped by a change an older build cannot read.
pub const FORMAT: u32 = 1;

/// Stamps the data root with [`FORMAT`] (`.format`): an absent stamp is a root from before stamping, which is format 1, so it gets written; a newer stamp refuses, naming both versions, because this build would misread or damage the layout.
/// The caller runs it before atld takes the root (`atl run`).
pub fn stamp(data_root: &Path) -> Result<()> {
    let path = data_root.join(".format");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let found: u32 = text.trim().parse().with_context(|| {
                format!("{}: not a format number: {:?}", path.display(), text.trim())
            })?;
            anyhow::ensure!(
                found <= FORMAT,
                "data root {} has format {found}, this build reads format {FORMAT}: use the newer atl, or another data root",
                data_root.display()
            );
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(data_root)?;
            std::fs::write(&path, format!("{FORMAT}\n"))
                .with_context(|| format!("writing {}", path.display()))
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// `system`: the services' state dir (`--system-dir`), seen by no app.
pub fn system_dir(data_root: &Path) -> PathBuf {
    data_root.join("system")
}

/// `package_cache`: atld's alone; no spawn may mount it or a parent of it.
pub fn package_cache_dir(data_root: &Path) -> PathBuf {
    data_root.join("package_cache")
}

/// `code_view`: every /data package's code in one dir (atld's code_view.rs), hard links to `apps/<package>/apk`, made anew at each start.
pub fn code_view_dir(data_root: &Path) -> PathBuf {
    data_root.join("code_view")
}

/// `partitions`: the per-user partition sources, `<data_root>/partitions/{product,system_ext}/`.
pub fn partitions_dir(data_root: &Path) -> PathBuf {
    data_root.join("partitions")
}

/// The regular files below the partition sources: (host path, path relative to the root, i.e. the Android path without `/`), each dir in name order.
/// Absent `partitions/`: none. Any other entry below it (a file outside a source, a link, a special file) refuses the start, naming its host path.
pub fn partitions(data_root: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let base = partitions_dir(data_root);
    let mut out = Vec::new();
    if base.is_dir() {
        walk(&base, &base, &mut out)?;
    }
    Ok(out)
}

/// [`partitions`]' walk of `dir` below `base`.
fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, PathBuf)>) -> Result<()> {
    let mut entries = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let host = e.path();
        let kind = e.file_type()?;
        if kind.is_dir() {
            walk(base, &host, out)?;
            continue;
        }
        let rel = host.strip_prefix(base)?.to_path_buf();
        let in_source = rel.components().count() > 1
            && rel.components().next().is_some_and(|first| {
                PARTITION_SOURCES
                    .iter()
                    .any(|s| first.as_os_str() == s.trim_start_matches('/'))
            });
        if kind.is_file() && in_source {
            out.push((host, rel));
        } else {
            anyhow::bail!(
                "{}: not a plain file below a partition source ({})",
                host.display(),
                PARTITION_SOURCES.join(", ")
            );
        }
    }
    Ok(())
}

/// The data root: `explicit` (`--data-root`) made absolute, else atl-platform-host's user data root (XDG, then HOME).
pub fn resolve(explicit: Option<&Path>) -> Result<PathBuf> {
    match explicit {
        Some(d) => Ok(std::path::absolute(d)?),
        None => atl_platform_host::user_data_root().context(
            "no default data root: neither XDG_DATA_HOME nor HOME names an absolute dir; pass an explicit data root",
        ),
    }
}

/// What [`migrate`] did: per package, the items moved, and the packages refused because an item exists in both trees.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Migration {
    pub moved: Vec<(String, Vec<Item>)>,
    pub refused: Vec<(String, Vec<Item>)>,
}

/// Moves each package's dirs from the old device tree to `apps/<package>/` by `rename` (one filesystem: both under `data_root`); never copies, merges or deletes.
/// Per package: an item present in both trees refuses the whole package (nothing of it moves; the caller refuses to start it); else every item still in the old tree moves.
/// Idempotent: a tree a crash left half-moved is finished by the next call. Install staging dirs (`vmdl<n>.tmp`) are not packages.
/// Delete this once the maintainer's tree is migrated and confirmed: the old tree then holds no package dirs.
pub fn migrate(data_root: &Path) -> Result<Migration> {
    let mut packages = std::collections::BTreeSet::new();
    for item in Item::ALL {
        let parent = data_root.join(item.legacy_parent());
        let Ok(entries) = std::fs::read_dir(&parent) else {
            continue;
        };
        for e in entries {
            let name = e?.file_name().to_string_lossy().into_owned();
            let staging = item == Item::Apk && name.starts_with("vmdl") && name.ends_with(".tmp");
            if valid_package_name(&name) && !staging {
                packages.insert(name);
            }
        }
    }
    let mut m = Migration::default();
    for package in packages {
        let pending: Vec<(Item, PathBuf, PathBuf)> = Item::ALL
            .into_iter()
            .map(|i| {
                let from = data_root.join(i.legacy_parent()).join(&package);
                (i, from, package_dir(data_root, &package, i))
            })
            .filter(|(_, from, _)| from.exists())
            .collect();
        let both: Vec<Item> = pending
            .iter()
            .filter(|(_, _, to)| to.exists())
            .map(|(i, _, _)| *i)
            .collect();
        if !both.is_empty() {
            m.refused.push((package, both));
            continue;
        }
        for (_, from, to) in &pending {
            let parent = to.parent().context("package dir has no parent")?;
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
            std::fs::rename(from, to)
                .with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
        }
        m.moved
            .push((package, pending.into_iter().map(|(i, _, _)| i).collect()));
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atl-data-root-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn plant(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn read(root: &Path, rel: &str) -> Option<String> {
        std::fs::read_to_string(root.join(rel)).ok()
    }

    /// Only the user's own data root uses the desktop's cache dir; another root, or a desktop that names none, keeps the cache inside the root.
    #[test]
    fn cache_root_follows_the_data_root() {
        let user = Path::new("/home/u/.local/share/atl");
        let cache = || Some(PathBuf::from("/home/u/.cache/atl"));
        let root = |r: &str, c| cache_root_in(Path::new(r), Some(user), c);
        assert_eq!(
            xdg_cache_dir(&root("/home/u/.local/share/atl", cache()), "p.q"),
            Path::new("/home/u/.cache/atl/apps/p.q/xdg-cache")
        );
        assert_eq!(root("/t/root", cache()), Path::new("/t/root/cache"));
        assert_eq!(
            root("/home/u/.local/share/atl", None),
            Path::new("/home/u/.local/share/atl/cache")
        );
    }

    /// Both profile dirs sit beside xdg-cache under the cache root, never in the data root; `prepare_profiles` makes them 0700 and is idempotent.
    #[test]
    fn profile_dirs_are_made_beside_xdg_cache() {
        use std::os::unix::fs::PermissionsExt;
        let cache = scratch("profiles");
        assert_eq!(
            profile_cur_dir(&cache, "p.q"),
            cache.join("apps/p.q/profiles/cur")
        );
        assert_eq!(
            profile_ref_dir(&cache, "p.q"),
            cache.join("apps/p.q/profiles/ref")
        );
        let (cur, rf) = prepare_profiles(&cache, "p.q").unwrap();
        assert!(cur.is_dir() && rf.is_dir());
        assert_eq!(
            std::fs::metadata(&cur).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&rf).unwrap().permissions().mode() & 0o777,
            0o700
        );
        prepare_profiles(&cache, "p.q").unwrap();
        // the cur dir of another package is not this package's
        assert!(!profile_cur_dir(&cache, "p.r").exists());
    }

    /// The old tree as app-data-xdg left it: each item moves to its apps/ name, content intact; staging is not a package and stays.
    #[test]
    fn clean_move() {
        let r = scratch("clean");
        plant(&r, "device/data/app/p.q/base.apk", "code");
        plant(&r, "device/data/user/0/p.q/files/save.txt", "save");
        plant(&r, "device/data/user_de/0/p.q/de.txt", "de");
        plant(&r, "device/external/p.q/data/x", "ext");
        plant(&r, "device/data/app/vmdl3.tmp/base.apk", "staged");
        plant(&r, "device/data/system/users/0/settings_global.xml", "s");
        let m = migrate(&r).unwrap();
        assert_eq!(m.moved, vec![("p.q".to_owned(), Item::ALL.to_vec())]);
        assert!(m.refused.is_empty());
        assert_eq!(read(&r, "apps/p.q/apk/base.apk").as_deref(), Some("code"));
        assert_eq!(
            read(&r, "apps/p.q/data/files/save.txt").as_deref(),
            Some("save")
        );
        assert_eq!(read(&r, "apps/p.q/data_de/de.txt").as_deref(), Some("de"));
        assert_eq!(read(&r, "apps/p.q/external/data/x").as_deref(), Some("ext"));
        assert!(!r.join("device/data/user/0/p.q").exists());
        assert!(r.join("device/data/app/vmdl3.tmp/base.apk").exists());
        assert!(
            r.join("device/data/system/users/0/settings_global.xml")
                .exists()
        );
        // a rerun finds nothing left
        assert_eq!(migrate(&r).unwrap(), Migration::default());
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// An item in both trees: the package is refused, nothing of it moves or is deleted; another package still moves.
    #[test]
    fn both_present_refuses_that_package() {
        let r = scratch("both");
        plant(&r, "device/data/user/0/p.q/files/a", "old");
        plant(&r, "device/external/p.q/data/e", "old-ext");
        plant(&r, "apps/p.q/data/files/b", "new");
        plant(&r, "device/data/user/0/o.k/f", "ok");
        let m = migrate(&r).unwrap();
        assert_eq!(m.refused, vec![("p.q".to_owned(), vec![Item::Data])]);
        assert_eq!(m.moved, vec![("o.k".to_owned(), vec![Item::Data])]);
        assert_eq!(
            read(&r, "device/data/user/0/p.q/files/a").as_deref(),
            Some("old")
        );
        assert_eq!(
            read(&r, "device/external/p.q/data/e").as_deref(),
            Some("old-ext")
        );
        assert_eq!(read(&r, "apps/p.q/data/files/b").as_deref(), Some("new"));
        assert!(!r.join("apps/p.q/data/files/a").exists());
        assert!(!r.join("apps/p.q/external").exists());
        assert_eq!(read(&r, "apps/o.k/data/f").as_deref(), Some("ok"));
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// A crash after some items moved: the rest move on the next start, no refusal (the moved items are gone from the old tree).
    #[test]
    fn half_migrated_rerun_finishes() {
        let r = scratch("half");
        plant(&r, "apps/p.q/apk/base.apk", "code");
        plant(&r, "apps/p.q/data/files/save.txt", "save");
        plant(&r, "device/data/user_de/0/p.q/de.txt", "de");
        plant(&r, "device/external/p.q/obb/o", "obb");
        let m = migrate(&r).unwrap();
        assert_eq!(
            m.moved,
            vec![("p.q".to_owned(), vec![Item::DataDe, Item::External])]
        );
        assert!(m.refused.is_empty());
        assert_eq!(read(&r, "apps/p.q/data_de/de.txt").as_deref(), Some("de"));
        assert_eq!(read(&r, "apps/p.q/external/obb/o").as_deref(), Some("obb"));
        assert_eq!(
            read(&r, "apps/p.q/data/files/save.txt").as_deref(),
            Some("save")
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// No old tree at all (a new user, or already migrated): nothing happens, nothing is created.
    #[test]
    fn nothing_to_migrate() {
        let r = scratch("none");
        assert_eq!(migrate(&r).unwrap(), Migration::default());
        assert_eq!(std::fs::read_dir(&r).unwrap().count(), 0);
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// AOSP init.rc, FsCrypt.cpp and vold_prepare_subdirs.cpp set these modes, in order; ATL keeps host ownership.
    #[test]
    fn fresh_checkin_storage_matches_aosp_modes() {
        use std::os::unix::fs::PermissionsExt;

        let r = scratch("checkin");
        let checkin = prepare_checkin(&r).unwrap();
        assert_eq!(checkin, r.join("device/data/misc_ce/0/checkin"));
        for (path, expected) in [
            (r.join("device/data/misc_ce"), 0o551),
            (r.join("device/data/misc_ce/0"), 0o1771),
            (checkin, 0o770),
        ] {
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                expected,
                "{}",
                path.display()
            );
        }
        // Restore owner write bits before scratch cleanup.
        for path in [
            r.join("device/data/misc_ce/0/checkin"),
            r.join("device/data/misc_ce/0"),
            r.join("device/data/misc_ce"),
        ] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// A package with only device-protected data (e.g. a direct-boot-aware app that never wrote CE data) is still found and moved.
    #[test]
    fn package_only_in_user_de() {
        let r = scratch("de-only");
        plant(&r, "device/data/user_de/0/d.e/x", "de");
        let m = migrate(&r).unwrap();
        assert_eq!(m.moved, vec![("d.e".to_owned(), vec![Item::DataDe])]);
        assert_eq!(read(&r, "apps/d.e/data_de/x").as_deref(), Some("de"));
        assert!(!r.join("apps/d.e/data").exists());
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// Each file below product/ or system_ext/ is listed with its path below `partitions/`, in name order at every level.
    #[test]
    fn partitions_lists_sources() {
        let r = scratch("sources");
        plant(&r, "partitions/system_ext/app/B/B.apk", "b");
        plant(&r, "partitions/product/priv-app/A/A.apk", "a");
        plant(&r, "partitions/product/etc/permissions/p.xml", "p");
        let found = partitions(&r).unwrap();
        let rels: Vec<PathBuf> = found.iter().map(|(_, rel)| rel.clone()).collect();
        assert_eq!(
            rels,
            [
                "product/etc/permissions/p.xml",
                "product/priv-app/A/A.apk",
                "system_ext/app/B/B.apk",
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            found[0].0,
            r.join("partitions/product/etc/permissions/p.xml")
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// A file under no source, and a link under a source, each refuse the start: the error names the host path.
    #[test]
    fn partitions_refuses_other_entries() {
        let r = scratch("refuse");
        plant(&r, "partitions/product/x.xml", "ok");
        plant(&r, "partitions/vendor/etc/permissions/v.xml", "v");
        let vendor = r.join("partitions/vendor/etc/permissions/v.xml");
        let err = partitions(&r).unwrap_err();
        assert!(
            format!("{err:#}").contains(&vendor.display().to_string()),
            "{err:#}"
        );
        std::fs::remove_dir_all(r.join("partitions/vendor")).unwrap();
        let link = r.join("partitions/product/link.xml");
        std::os::unix::fs::symlink(r.join("partitions/product/x.xml"), &link).unwrap();
        let err = partitions(&r).unwrap_err();
        assert!(
            format!("{err:#}").contains(&link.display().to_string()),
            "{err:#}"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// An unstamped root is format 1 and gets stamped; a stamped current root is untouched; a newer stamp refuses naming both versions and leaves the file.
    #[test]
    fn stamp_writes_accepts_refuses() {
        let r = scratch("stamp");
        stamp(&r).unwrap();
        assert_eq!(read(&r, ".format").as_deref(), Some("1\n"));
        stamp(&r).unwrap();
        plant(&r, ".format", "2\n");
        let err = format!("{:#}", stamp(&r).unwrap_err());
        assert!(
            err.contains("format 2") && err.contains("format 1"),
            "{err}"
        );
        assert_eq!(read(&r, ".format").as_deref(), Some("2\n"));
        plant(&r, ".format", "x\n");
        assert!(stamp(&r).is_err());
        std::fs::remove_dir_all(&r).unwrap();
    }

    /// No `partitions/` dir (a data root from before U1a): no sources, so nothing is placed.
    #[test]
    fn partitions_absent_is_empty() {
        let r = scratch("absent");
        assert!(partitions(&r).unwrap().is_empty());
        assert_eq!(partitions_dir(&r), r.join("partitions"));
        std::fs::remove_dir_all(&r).unwrap();
    }
}
