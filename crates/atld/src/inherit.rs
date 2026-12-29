// SPDX-License-Identifier: AGPL-3.0-or-later
//! The inherit step of a MODE_INHERIT_EXISTING install session (PackageInstallerSession.validateApkInstallLocked): which files of the installed package carry over into the session's staging dir.
//! The installed base and splits stay unless the session names them: a staged split of the same name replaces it, a staged base replaces the base, a `<split>.removed` marker (Session.removeSplit) drops one.
//! A staged APK's split name is its manifest's `split` attribute (atl-apk-sig), the one fact read here; package name, versionCode and signers across the whole dir are the installer's parse
//! and the services' update check. The carried files are linked in under `inherited.<installed name>`; the commit's rename gives them their parsed names like every staged file. A carried APK's `<stem>.dm` comes along as `inherited.<stem>.dm`, beside its APK: the commit pairs them (`rename_staged`).
//! A carried APK's `.digests` (+ `.signature`) come along under their final names.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context, Result};

/// The marker file Session.removeSplit writes (`REMOVE_MARKER_EXTENSION`).
const REMOVE_MARKER: &str = ".removed";
/// The staged name prefix of an inherited file: a store's own file names never start so (the session's files are renamed to `<name>.apk` by the services).
const INHERITED: &str = "inherited.";
/// An installed split's file name is `split_<name>.apk` (the commit's uniform naming).
const SPLIT_PREFIX: &str = "split_";

/// What the step did.
#[derive(Debug, PartialEq, Eq)]
pub enum Inherit {
    /// the installed files linked into the stage, by installed name
    Linked(Vec<String>),
    /// INSTALL_FAILED_INVALID_APK: the session is inconsistent with the installed package
    Refused(String),
}

/// A staged APK's split name: None for a base.
fn split_name(apk: &Path) -> Result<Option<String>> {
    let mut zip = zip::ZipArchive::new(File::open(apk)?).context("not a zip")?;
    let mut manifest = Vec::new();
    zip.by_name("AndroidManifest.xml")
        .context("no AndroidManifest.xml")?
        .read_to_end(&mut manifest)?;
    atl_apk_sig::manifest_split(&manifest)
}

/// Links into `stage` what session files do not replace of the package installed at `installed`. `package` names it in the refusals.
pub fn inherit(stage: &Path, installed: &Path, package: &str) -> Result<Inherit> {
    let mut staged = BTreeSet::new();
    let mut removed = BTreeSet::new();
    let mut markers = Vec::new();
    for entry in std::fs::read_dir(stage)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_file() {
            continue;
        }
        if let Some(split) = name.strip_suffix(REMOVE_MARKER) {
            removed.insert(split.to_owned());
            markers.push(entry.path());
        } else if name.ends_with(".apk") {
            match split_name(&entry.path()) {
                Ok(split) => {
                    if !staged.insert(split.clone()) {
                        return Ok(Inherit::Refused(format!(
                            "Split {} was defined multiple times",
                            split.as_deref().unwrap_or("null")
                        )));
                    }
                }
                Err(e) => return Ok(Inherit::Refused(format!("{name}: {e:#}"))),
            }
        }
    }
    let base = installed.join("base.apk");
    if !base.is_file() {
        return Ok(Inherit::Refused(format!(
            "Missing existing base package {package}"
        )));
    }
    let mut existing = Vec::new();
    for entry in std::fs::read_dir(installed)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(split) = name
            .strip_prefix(SPLIT_PREFIX)
            .and_then(|n| n.strip_suffix(".apk"))
        {
            existing.push((split.to_owned(), name));
        }
    }
    if let Some(gone) = removed
        .iter()
        .find(|r| !existing.iter().any(|(split, _)| split == *r))
    {
        return Ok(Inherit::Refused(format!("Split not found: {gone}")));
    }
    let mut carried = Vec::new();
    if !staged.contains(&None) {
        carried.push("base.apk".to_owned());
    }
    carried.extend(
        existing
            .into_iter()
            .filter(|(split, _)| !staged.contains(&Some(split.clone())) && !removed.contains(split))
            .map(|(_, name)| name),
    );
    for name in &carried {
        let to = stage.join(format!("{INHERITED}{name}"));
        anyhow::ensure!(!to.exists(), "{} is staged already", to.display());
        crate::stage_file(&installed.join(name), &to)?;
        // inheritFileLocked: the APK's dex metadata (`<stem>.dm`) beside it, so the commit's pairing names both
        let dm = format!("{}.dm", name.trim_end_matches(".apk"));
        if installed.join(&dm).is_file() {
            crate::stage_file(
                &installed.join(&dm),
                &stage.join(format!("{INHERITED}{dm}")),
            )?;
        }
        // inheritFileLocked: the digests of a carried APK and their signature, under the names the commit keeps (`<apk name>.digests`)
        let digests = format!("{}.digests", name.trim_end_matches(".apk"));
        for kept in [format!("{digests}.signature"), digests] {
            let from = installed.join(&kept);
            if from.is_file() {
                crate::stage_file(&from, &stage.join(&kept))?;
            }
        }
    }
    for marker in markers {
        std::fs::remove_file(&marker).with_context(|| format!("removing {}", marker.display()))?;
    }
    Ok(Inherit::Linked(carried))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// An APK-shaped zip holding the manifest of `package` (a split of `split` when given).
    fn apk(path: &Path, package: &str, split: Option<&str>) {
        let manifest = match split {
            Some(s) => atl_apk_sig::split_manifest_xml(package, s),
            None => atl_apk_sig::manifest_xml(package),
        };
        let mut zip = zip::ZipWriter::new(File::create(path).expect("apk"));
        zip.start_file(
            "AndroidManifest.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .expect("entry");
        zip.write_all(&manifest).expect("manifest");
        zip.finish().expect("zip");
    }

    /// An installed package `p` with `splits` and an empty stage, under a fresh temp dir; returns (stage, installed).
    fn fixture(tag: &str, splits: &[&str]) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("atld-inherit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (stage, installed) = (root.join("stage"), root.join("installed"));
        std::fs::create_dir_all(&stage).expect("stage");
        std::fs::create_dir_all(&installed).expect("installed");
        apk(&installed.join("base.apk"), "p", None);
        for s in splits {
            apk(&installed.join(format!("split_{s}.apk")), "p", Some(s));
        }
        (stage, installed)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A staged split of a new name is added: the base and the installed splits carry over.
    #[test]
    fn a_new_split_is_added_to_the_installed_files() {
        let (stage, installed) = fixture("add", &["a"]);
        apk(&stage.join("new.apk"), "p", Some("b"));
        std::fs::write(installed.join("base.digests"), "d").expect("digests");
        std::fs::write(installed.join("split_a.digests"), "d").expect("digests");
        std::fs::write(installed.join("split_a.digests.signature"), "s").expect("signature");
        let done = inherit(&stage, &installed, "p").expect("inherit");
        assert_eq!(
            done,
            Inherit::Linked(vec!["base.apk".into(), "split_a.apk".into()])
        );
        assert_eq!(
            names(&stage),
            [
                "base.digests",
                "inherited.base.apk",
                "inherited.split_a.apk",
                "new.apk",
                "split_a.digests",
                "split_a.digests.signature"
            ]
        );
    }

    /// The digests of a replaced or removed APK are not carried.
    #[test]
    fn digests_of_dropped_files_stay_behind() {
        let (stage, installed) = fixture("digests", &["a", "b"]);
        apk(&stage.join("x.apk"), "p", Some("a"));
        std::fs::write(stage.join("b.removed"), "").expect("marker");
        for name in ["split_a.digests", "split_b.digests"] {
            std::fs::write(installed.join(name), "d").expect("digests");
        }
        inherit(&stage, &installed, "p").expect("inherit");
        assert_eq!(names(&stage), ["inherited.base.apk", "x.apk"]);
    }

    /// A carried APK brings its `<stem>.dm` (inheritFileLocked) under `inherited.`, beside it for the commit's pairing; an installed `<package>.dm` (Play's name, not AOSP's) is not
    /// carried, nor the dm of a replaced APK.
    #[test]
    fn a_carried_apk_brings_its_dex_metadata() {
        let (stage, installed) = fixture("dm-carry", &["a"]);
        apk(&stage.join("new.apk"), "p", Some("b"));
        for name in ["base.dm", "split_a.dm", "p.dm"] {
            std::fs::write(installed.join(name), "d").expect("dm");
        }
        assert_eq!(
            inherit(&stage, &installed, "p").expect("inherit"),
            Inherit::Linked(vec!["base.apk".into(), "split_a.apk".into()])
        );
        assert_eq!(
            names(&stage),
            [
                "inherited.base.apk",
                "inherited.base.dm",
                "inherited.split_a.apk",
                "inherited.split_a.dm",
                "new.apk"
            ]
        );
        let (stage, installed) = fixture("dm-replaced", &["a"]);
        apk(&stage.join("x.apk"), "p", Some("a"));
        std::fs::write(stage.join("x.dm"), "d").expect("dm");
        std::fs::write(installed.join("split_a.dm"), "d").expect("dm");
        inherit(&stage, &installed, "p").expect("inherit");
        assert_eq!(names(&stage), ["inherited.base.apk", "x.apk", "x.dm"]);
    }

    /// A staged split of an installed name replaces it, a staged base replaces the base; a removal marker drops a split and is consumed.
    #[test]
    fn staged_files_replace_and_markers_remove() {
        let (stage, installed) = fixture("replace", &["a", "b", "c"]);
        apk(&stage.join("x.apk"), "p", Some("a"));
        apk(&stage.join("y.apk"), "p", None);
        std::fs::write(stage.join("b.removed"), "").expect("marker");
        let done = inherit(&stage, &installed, "p").expect("inherit");
        assert_eq!(done, Inherit::Linked(vec!["split_c.apk".into()]));
        assert_eq!(names(&stage), ["inherited.split_c.apk", "x.apk", "y.apk"]);
    }

    /// The refusals: a split staged twice, a removal of a split the package lacks, a package that is not installed.
    #[test]
    fn inconsistent_sessions_are_refused() {
        let (stage, installed) = fixture("refuse", &["a"]);
        apk(&stage.join("one.apk"), "p", Some("n"));
        apk(&stage.join("two.apk"), "p", Some("n"));
        assert_eq!(
            inherit(&stage, &installed, "p").expect("inherit"),
            Inherit::Refused("Split n was defined multiple times".into())
        );
        std::fs::remove_file(stage.join("two.apk")).expect("remove");
        std::fs::write(stage.join("zzz.removed"), "").expect("marker");
        assert_eq!(
            inherit(&stage, &installed, "p").expect("inherit"),
            Inherit::Refused("Split not found: zzz".into())
        );
        assert_eq!(
            inherit(&stage, &installed.join("nowhere"), "p").expect("inherit"),
            Inherit::Refused("Missing existing base package p".into())
        );
    }
}
