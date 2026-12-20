// SPDX-License-Identifier: AGPL-3.0-or-later
//! The launcher entries of the installed packages, decided here and written by atld (control `LauncherEntries` / `LauncherSync`: the sandboxed services have neither the desktop's dirs nor its bus).
//! The list is LauncherApps' activity list, [`Packages::launchers`] (MAIN + LAUNCHER, enabled), with the installer's labels. Sent at the boot's end (every package + the sync), at a running
//! session's publish and at PACKAGE_CHANGED.
//! Icons do not fit a control packet: each install or scan whose installer drew them puts them in the icon store (`<system dir>/launcher_icons/<package>/<activity>.png`), atld reads them there.
//! A parse without icons (an unchanged installed package) keeps the stored ones.

use std::collections::BTreeSet;
use std::path::Path;

use atl_broker::control::{LauncherActivityEntry, launcher_icon_file};

use crate::activity::log;
use crate::installed::LauncherActivity;
use crate::packages::{PackageRecord, Packages};

/// Moves the drawn icons out of `launcher` into the store `dir`, replacing `package`'s. No icon drawn: the stored ones stay. A failed write is logged: the entry goes without that icon.
pub fn store_icons(dir: Option<&Path>, package: &str, launcher: &mut [LauncherActivity]) {
    let drawn: Vec<(&str, Vec<u8>)> = launcher
        .iter_mut()
        .filter_map(|a| a.icon.take().map(|png| (a.name.as_str(), png)))
        .collect();
    let Some(dir) = dir.filter(|_| !drawn.is_empty()) else {
        return;
    };
    remove_package(dir, package);
    for (activity, png) in drawn {
        let Some(file) = launcher_icon_file(package, activity) else {
            log(format_args!(
                "launcher icon of {package}: {activity:?} is no file name"
            ));
            continue;
        };
        let path = dir.join(file);
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, png));
        if let Err(e) = written {
            log(format_args!("launcher icon {}: {e}", path.display()));
        }
    }
}

fn remove_package(dir: &Path, package: &str) {
    match std::fs::remove_dir_all(dir.join(package)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            log(format_args!("launcher icons of {package}: {e}"));
        }
        _ => {}
    }
}

/// Drops the store's icons of every package not in `installed`.
pub fn prune_icons(dir: &Path, installed: &Packages) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let gone: BTreeSet<String> = read
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| installed.by_name(name).is_none())
        .collect();
    for package in gone {
        remove_package(dir, &package);
    }
}

/// `p`'s launcher activities now, resolve order. `labels` keeps the locales whose label differs from the default.
pub fn entries(packages: &Packages, p: &PackageRecord) -> Vec<LauncherActivityEntry> {
    packages
        .launchers(p)
        .filter_map(|a| {
            let name = a.component.item.name.as_deref()?;
            let labels = &p.launcher.iter().find(|l| l.name == name)?.labels;
            let label = labels.first().map(|(_, l)| l.clone())?;
            Some(LauncherActivityEntry {
                activity: name.to_owned(),
                labels: labels
                    .iter()
                    .skip(1)
                    .filter(|(_, l)| *l != label)
                    .cloned()
                    .collect(),
                label,
            })
        })
        .collect()
}
