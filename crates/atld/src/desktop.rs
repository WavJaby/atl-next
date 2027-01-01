// SPDX-License-Identifier: AGPL-3.0-or-later
//! atld's half of the desktop's launcher entries: the services name each package's launcher activities (control `LauncherEntries` / `LauncherSync`), the platform writer renders them for this data root.
//! `--desktop-home` is the XDG data home stand-in (`none`: the desktop is left alone); the per-app settings are `apps.toml` in ATL's config dir (atl-launch `Settings`).
//! A log line per change: `desktop: write <package>: ..`, `desktop: keep <package>: ..` (nothing differed), `desktop: removed <package>`, `desktop: render icons: <dir>` (the installer was asked to draw).

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use atl_broker::control::{LAUNCHER_ICON_DIR, LauncherActivityEntry, launcher_icon_file};
use atl_data_root::holder::IdleExit;
use atl_launch::{Gpu, Settings};
use atl_platform_host::{
    LauncherApp, LauncherEntries, LauncherEntry, LauncherPrefs, PlatformLauncherEntries,
    app_category, user_config_dir, user_data_home,
};
use rustix::fs::{Mode, OFlags, ResolveFlags};

use crate::log;

/// The size of the icons the installer is asked for: the one hicolor dir the writer fills (256x256/apps).
pub const ICON_PX: u32 = 256;
/// The user's `apps.toml`; None: no config dir.
fn settings_file() -> Option<PathBuf> {
    user_config_dir().map(|d| d.join("apps.toml"))
}

/// `[background] idle_exit`: atld's `--idle-exit setting`, what `atl start` sends.
pub fn idle_exit_setting() -> Result<IdleExit> {
    let settings = match settings_file() {
        Some(p) => Settings::load(&p)?,
        None => Settings::default(),
    };
    Ok(settings.background.idle_exit)
}

/// The most an icon file may hold: four times a raw RGBA [`ICON_PX`] square, above any PNG of it.
const ICON_MAX: u64 = 4 * 4 * (ICON_PX as u64) * (ICON_PX as u64);

pub struct Desktop {
    writer: Option<PlatformLauncherEntries>,
    settings: Option<PathBuf>,
    data_root: PathBuf,
    atl: PathBuf,
}

impl Desktop {
    /// `home`: `--desktop-home` (None: the user's data home; `none`: no writer). `atl`: the client the entries run.
    pub fn new(home: Option<&OsStr>, data_root: &Path, atl: PathBuf) -> Result<Self> {
        let home = match home {
            Some(h) if h == "none" => None,
            Some(h) => Some(std::path::absolute(h).context("--desktop-home")?),
            None => user_data_home(),
        };
        match &home {
            Some(h) => log(format_args!("desktop: entries in {}", h.display())),
            None => log(format_args!("desktop: no entries")),
        }
        Ok(Self {
            writer: home.map(PlatformLauncherEntries::new),
            settings: settings_file(),
            data_root: data_root.to_owned(),
            atl,
        })
    }

    /// Must the installer draw the icons of code with `stamp`: there is a desktop, and no record of this root carries the stamp with its icons installed.
    pub fn needs_icons(&self, stamp: &str) -> bool {
        self.writer.as_ref().is_some_and(|w| {
            !w.rendered(&self.data_root, stamp).unwrap_or_else(|e| {
                log(format_args!("{e}"));
                false
            })
        })
    }

    /// Every new code is drawn: there is a desktop.
    pub fn enabled(&self) -> bool {
        self.writer.is_some()
    }

    /// The user's `apps.toml` as it is now: a change applies to what starts after it.
    pub fn settings(&self) -> Result<Settings> {
        Ok(match &self.settings {
            Some(p) => Settings::load(p)?,
            None => Settings::default(),
        })
    }

    /// "ATL (background)" and "Stop ATL", under the same switch as the apps' entries (`[desktop] entries`).
    pub fn publish_atl(&self) -> Result<()> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let enabled = self.settings()?.desktop.entries;
        if writer.publish_atl(&self.data_root, &self.atl, enabled)? {
            log(format_args!(
                "desktop: {} ATL's entries",
                if enabled { "write" } else { "removed" }
            ));
        }
        Ok(())
    }

    /// `package`'s entries are `entries` now; icons from the services' store below `system_dir`.
    pub fn publish(
        &self,
        system_dir: &Path,
        package: &str,
        stamp: String,
        (category, flags): (i32, i32),
        entries: Vec<LauncherActivityEntry>,
    ) -> Result<()> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let settings = self.settings()?;
        let prefs = LauncherPrefs {
            enabled: settings.desktop_entry(package),
            discrete_gpu: settings.gpu(package) == Gpu::Discrete,
        };
        let entries: Vec<LauncherEntry> = entries
            .into_iter()
            .map(|e| LauncherEntry {
                icon_png: launcher_icon_file(package, &e.activity).and_then(|file| {
                    read_icon(system_dir, &Path::new(LAUNCHER_ICON_DIR).join(file)).unwrap_or_else(
                        |why| {
                            log(format_args!("desktop: no icon of {package}: {why:#}"));
                            None
                        },
                    )
                }),
                activity: e.activity,
                label: e.label,
                labels: e.labels,
            })
            .collect();
        let count = entries.len();
        let app = LauncherApp {
            app_id: atl_platform_types::app_id(package)?,
            package: package.to_owned(),
            category: app_category(category, flags.cast_unsigned()),
            stamp,
            atl: self.atl.clone(),
            entries,
        };
        let changed = writer.publish(&self.data_root, &app, prefs)?;
        if changed || count > 0 {
            log(format_args!(
                "desktop: {} {package}: {count} entries{}",
                if changed { "write" } else { "keep" },
                if prefs.enabled { "" } else { ", off" }
            ));
        }
        Ok(())
    }

    /// `packages` are all that have entries: this root's other entries go.
    pub fn sync(&self, packages: &[String]) -> Result<()> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        for package in writer.retain(&self.data_root, packages)? {
            log(format_args!("desktop: removed {package}"));
        }
        Ok(())
    }
}

/// The store's file `rel` below `dir`; None: no such file. The store is the sandboxed services' to write and atld reads it outside their sandbox: no symlink is followed, a regular file only, bounded.
fn read_icon(dir: &Path, rel: &Path) -> Result<Option<Vec<u8>>> {
    let dir = File::open(dir).with_context(|| dir.display().to_string())?;
    let fd = match rustix::fs::openat2(
        &dir,
        rel,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e).with_context(|| rel.display().to_string()),
    };
    let file = File::from(fd);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= ICON_MAX,
        "{}: not a file of at most {ICON_MAX} bytes",
        rel.display()
    );
    let mut png = Vec::new();
    file.take(ICON_MAX).read_to_end(&mut png)?;
    ensure!(png.starts_with(b"\x89PNG"), "{}: not a PNG", rel.display());
    Ok(Some(png))
}

#[cfg(test)]
mod tests {
    use super::read_icon;
    use std::path::Path;

    /// Break: a link planted in the store, to the file or on the way to it, reads nothing of the host's.
    #[test]
    fn the_icon_read_follows_no_link_and_takes_a_png_only() {
        let dir = std::env::temp_dir().join(format!("atl-desktop-icon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = dir.join("system");
        std::fs::create_dir_all(store.join("p")).unwrap();
        std::fs::write(dir.join("secret"), b"\x89PNG-host").unwrap();
        std::fs::write(store.join("p/a.png"), b"\x89PNG-ours").unwrap();
        std::fs::write(store.join("p/text.png"), b"text").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), store.join("p/link.png")).unwrap();
        std::os::unix::fs::symlink(&dir, store.join("up")).unwrap();
        let read = |p: &str| read_icon(&store, Path::new(p));
        assert_eq!(
            read("p/a.png").unwrap().as_deref(),
            Some(&b"\x89PNG-ours"[..])
        );
        assert_eq!(read("p/none.png").unwrap(), None);
        for bad in ["p/link.png", "up/secret", "p/text.png", "../secret"] {
            assert!(read(bad).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
