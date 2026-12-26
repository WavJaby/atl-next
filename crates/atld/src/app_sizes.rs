// SPDX-License-Identifier: AGPL-3.0-or-later
//! installd's size measure for StorageStatsService (InstalldNativeService getAppSize / getUserSize, manual mode: no quota) over `apps/<package>/`, and the data root filesystem's size.
//! The package's XDG cache home (atl_data_root::xdg_cache_dir) counts as cache, as the driver's blob cache in an app's own cache dir does on a device.
//! ATL has no per-package profile or dalvik-cache dirs outside the code dir, so those of installd's terms are empty; shared storage outside the package dirs is the user's own files, not counted.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use atl_android_paths::valid_package_name;
use atl_broker::control::{AppSizes, SizedPackage};
use atl_data_root::{Item, package_dir, xdg_cache_dir};

/// st_blocks' unit.
const BLOCK: u64 = 512;

/// (size, free) bytes of the filesystem holding `data_root`; free is what an unprivileged writer can use (f_bavail).
pub fn disk_space(data_root: &Path) -> Result<(u64, u64)> {
    let s = rustix::fs::statvfs(data_root)
        .with_context(|| format!("statvfs {}", data_root.display()))?;
    Ok((
        s.f_blocks.saturating_mul(s.f_frsize),
        s.f_bavail.saturating_mul(s.f_frsize),
    ))
}

pub fn app_size(
    data_root: &Path,
    cache_root: &Path,
    packages: &[SizedPackage],
) -> Result<AppSizes> {
    let mut sizes = AppSizes::default();
    for p in packages {
        ensure!(
            valid_package_name(&p.package),
            "{:?}: not a package name",
            p.package
        );
        measure(data_root, cache_root, &p.package, p.code, &mut sizes);
    }
    Ok(sizes)
}

/// Every package dir of the data root.
pub fn user_size(data_root: &Path, cache_root: &Path) -> Result<AppSizes> {
    let apps = data_root.join("apps");
    let mut sizes = AppSizes::default();
    let entries = match std::fs::read_dir(&apps) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(sizes),
        Err(e) => return Err(e).with_context(|| format!("reading {}", apps.display())),
    };
    for entry in entries {
        let name = entry?.file_name();
        if let Some(package) = name.to_str().filter(|n| valid_package_name(n)) {
            measure(data_root, cache_root, package, true, &mut sizes);
        }
    }
    Ok(sizes)
}

fn measure(data_root: &Path, cache_root: &Path, package: &str, code: bool, sizes: &mut AppSizes) {
    let dir = |item| package_dir(data_root, package, item);
    if code {
        let apk = dir(Item::Apk);
        sizes.code += tree_size(&apk);
        sizes.apk += files_length(&apk, ".apk");
        sizes.dm += files_length(&apk, ".dm");
        sizes.lib += dir_length(&apk.join("lib"));
    }
    for item in [Item::Data, Item::DataDe] {
        collect(&dir(item), &mut sizes.data, &mut sizes.cache);
    }
    let xdg_cache = tree_size(&xdg_cache_dir(cache_root, package));
    sizes.data += xdg_cache;
    sizes.cache += xdg_cache;
    let external = dir(Item::External);
    sizes.obb += tree_size(&external.join("obb"));
    collect(
        &external.join("data"),
        &mut sizes.external_data,
        &mut sizes.external_cache,
    );
}

/// calculate_tree_size: the allocated bytes of `path` and all under it, symlinks not followed, other filesystems not entered; an absent or unreadable entry counts nothing.
/// Iterative: the depth is the app's to choose.
fn tree_size(path: &Path) -> u64 {
    let Ok(root) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    let device = root.dev();
    let mut total = 0;
    let mut pending: Vec<(std::path::PathBuf, Metadata)> = vec![(path.to_owned(), root)];
    while let Some((path, meta)) = pending.pop() {
        total += meta.blocks() * BLOCK;
        if !meta.is_dir() || meta.dev() != device {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                pending.push((entry.path(), meta));
            }
        }
    }
    total
}

/// collectManualStats of one data dir: the dir itself and everything in it is data; its `cache` and `code_cache` dirs are cache too; the legacy `lib` link is not counted.
fn collect(dir: &Path, data: &mut u64, cache: &mut u64) {
    let (Ok(own), Ok(entries)) = (std::fs::symlink_metadata(dir), std::fs::read_dir(dir)) else {
        return;
    };
    *data += own.blocks() * BLOCK;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let name = entry.file_name();
        if meta.is_symlink() && name == "lib" {
            continue;
        }
        let size = if meta.is_dir() {
            tree_size(&entry.path())
        } else {
            meta.blocks() * BLOCK
        };
        if meta.is_dir() && (name == "cache" || name == "code_cache") {
            *cache += size;
        }
        *data += size;
    }
}

/// getFileBytesInDir: the lengths of the files directly in `dir` ending in `suffix`.
fn files_length(dir: &Path, suffix: &str) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(suffix))
        .filter_map(|e| std::fs::metadata(e.path()).ok())
        .filter(Metadata::is_file)
        .map(|m| m.len())
        .sum()
}

/// getDirBytes: the lengths of every file under `dir` (the code dir: installd writes it, apps cannot).
fn dir_length(dir: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                pending.push(entry.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atld-app-sizes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn plant(root: &Path, rel: &str, len: usize) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![1; len]).unwrap();
    }

    /// The expected side: the allocated bytes of exactly the listed entries.
    fn allocated(root: &Path, entries: &[&str]) -> u64 {
        entries
            .iter()
            .map(|e| std::fs::symlink_metadata(root.join(e)).unwrap().blocks() * BLOCK)
            .sum()
    }

    #[test]
    fn a_package_is_measured_as_installd_does() {
        let r = scratch("package");
        let app = r.join("apps/p.q");
        plant(&app, "apk/base.apk", 3);
        plant(&app, "apk/base.dm", 2);
        plant(&app, "apk/lib/x86_64/a.so", 5);
        plant(&app, "data/files/save", 10_000);
        plant(&app, "data/cache/tmp", 20_000);
        plant(&app, "data/code_cache/oat", 100);
        plant(&app, "data_de/x", 1);
        plant(&app, "external/data/cache/c", 30_000);
        plant(&app, "external/obb/o", 40_000);
        plant(
            &r,
            "cache/apps/p.q/xdg-cache/mesa_shader_cache_db/part0",
            50_000,
        );
        plant(&r, "outside/big", 1 << 20);
        // neither link is followed; the data dir's own `lib` link is not counted at all
        std::os::unix::fs::symlink(r.join("outside/big"), app.join("data/files/escape")).unwrap();
        std::os::unix::fs::symlink(r.join("outside"), app.join("data/lib")).unwrap();

        let sized = |code| {
            app_size(
                &r,
                &r.join("cache"),
                &[SizedPackage {
                    package: "p.q".into(),
                    code,
                }],
            )
            .unwrap()
        };
        let xdg_cache = allocated(
            &r.join("cache/apps/p.q"),
            &[
                "xdg-cache",
                "xdg-cache/mesa_shader_cache_db",
                "xdg-cache/mesa_shader_cache_db/part0",
            ],
        );
        let s = sized(true);
        assert_eq!(
            s.code,
            allocated(
                &app,
                &[
                    "apk",
                    "apk/base.apk",
                    "apk/base.dm",
                    "apk/lib",
                    "apk/lib/x86_64",
                    "apk/lib/x86_64/a.so"
                ]
            )
        );
        assert_eq!((s.apk, s.dm, s.lib), (3, 2, 5));
        assert_eq!(
            s.data,
            allocated(
                &app,
                &[
                    "data",
                    "data/files",
                    "data/files/save",
                    "data/files/escape",
                    "data/cache",
                    "data/cache/tmp",
                    "data/code_cache",
                    "data/code_cache/oat",
                    "data_de",
                    "data_de/x"
                ]
            ) + xdg_cache
        );
        assert_eq!(
            s.cache,
            allocated(
                &app,
                &[
                    "data/cache",
                    "data/cache/tmp",
                    "data/code_cache",
                    "data/code_cache/oat"
                ]
            ) + xdg_cache
        );
        assert_eq!(s.obb, allocated(&app, &["external/obb", "external/obb/o"]));
        assert_eq!(
            s.external_data,
            allocated(
                &app,
                &[
                    "external/data",
                    "external/data/cache",
                    "external/data/cache/c"
                ]
            )
        );
        assert_eq!(
            s.external_cache,
            allocated(&app, &["external/data/cache", "external/data/cache/c"])
        );
        let system = sized(false);
        assert_eq!(
            (system.code, system.apk, system.lib, system.dm),
            (0, 0, 0, 0)
        );
        assert_eq!(system.data, s.data);
        assert_eq!(user_size(&r, &r.join("cache")).unwrap(), s);
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn a_path_is_not_a_package() {
        let bad = SizedPackage {
            package: "../p.q".into(),
            code: true,
        };
        assert!(
            app_size(
                Path::new("/nonexistent"),
                Path::new("/nonexistent/cache"),
                &[bad]
            )
            .is_err()
        );
    }
}
