// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/pm/InstallSource.java, frameworks/base/services/core/java/com/android/server/pm/InstallPackageHelper.java
//! Who installed a package (AOSP InstallSource). Made by the session (createSessionInternal), completed at its commit ([`InstallSource::committed`]), kept on the package's record and in its packages.json row.
//! Not carried: the installer's uid (one user), its attribution tag (the session's alone here) and isOrphaned (read by a silent uninstall only; there is none).

use serde::{Deserialize, Serialize};

/// PackageInstallerService.SHELL_PACKAGE_NAME: the initiating package of an adb install.
pub const SHELL_PACKAGE: &str = "com.android.shell";
/// PackageInstaller.PACKAGE_SOURCE_OTHER: what `pm install` sets (PackageManagerShellCommand.makeInstallParams).
const PACKAGE_SOURCE_OTHER: i32 = 1;

/// The default is InstallSource.EMPTY: a system package, or a row written before the field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstallSource {
    /// mInitiatingPackageName: who made the session
    pub initiating: Option<String>,
    /// mInitiatingPackageSignatures, taken at the commit: it outlives the initiating package
    pub initiating_signing: Option<Signing>,
    /// mIsInitiatingPackageUninstalled
    pub initiating_uninstalled: bool,
    /// mOriginatingPackageName: the package that asked the initiating one
    pub originating: Option<String>,
    /// mInstallerPackageName: the installer of record
    pub installer: Option<String>,
    /// mUpdateOwnerPackageName
    pub update_owner: Option<String>,
    /// PackageInstaller.PACKAGE_SOURCE_*
    pub package_source: i32,
}

/// A known SigningDetails (packages.xml `<install-initiator-sigs>`): certificates in lowercase hex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signing {
    pub certificates: Option<Vec<String>>,
    pub scheme_version: i32,
    /// the parcel words of each serialized key, None a null key; only an app's ART deserializes one
    pub public_keys: Option<Vec<Option<Vec<i32>>>>,
    pub past_certificates: Option<Vec<String>>,
}

impl InstallSource {
    /// A file or command-line install: AOSP's `adb install`, no installer of record.
    pub fn adb() -> Self {
        InstallSource {
            initiating: Some(SHELL_PACKAGE.to_owned()),
            package_source: PACKAGE_SOURCE_OTHER,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// PackageManagerServiceUtils.isInstalledByAdb
    pub fn by_adb(&self) -> bool {
        self.initiating
            .as_deref()
            .is_none_or(|p| p == SHELL_PACKAGE)
    }

    /// The session's source as its commit stores it (InstallPackageHelper.commitPackageSettings :324-393). `old` = the replaced package's source, None for a new package; `signing` = the initiating
    /// package's now. The update owner is the installer only when it asked at the first install, and stays only while that installer updates. The update-ownership denylist is not modelled.
    pub fn committed(
        mut self,
        old: Option<&InstallSource>,
        requests_ownership: bool,
        signing: Option<Signing>,
    ) -> Self {
        self.initiating_signing = signing.filter(|_| !self.by_adb());
        let owned = match old {
            None => requests_ownership,
            Some(old) => old.update_owner.is_some() && old.update_owner == self.installer,
        };
        if !owned {
            self.update_owner = None;
        }
        self
    }

    /// removeInstallerPackage: `package` was uninstalled. The initiating name and its signing stay, for the installed app itself.
    pub fn package_gone(&mut self, package: &str) {
        let is = |name: &Option<String>| name.as_deref() == Some(package);
        self.initiating_uninstalled |= is(&self.initiating);
        for name in [
            &mut self.originating,
            &mut self.installer,
            &mut self.update_owner,
        ] {
            if is(name) {
                *name = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(installer: &str) -> InstallSource {
        InstallSource {
            initiating: Some(installer.to_owned()),
            installer: Some(installer.to_owned()),
            update_owner: Some(installer.to_owned()),
            package_source: 2,
            ..InstallSource::default()
        }
    }

    fn signing() -> Signing {
        Signing {
            certificates: Some(vec!["0a".to_owned()]),
            scheme_version: 3,
            public_keys: None,
            past_certificates: None,
        }
    }

    /// commitPackageSettings' update-owner rules: asked for at the first install only, kept by the same installer, cleared for good by another.
    #[test]
    fn update_owner_follows_the_first_installer() {
        let owner = |s: &InstallSource| s.update_owner.clone();
        assert_eq!(owner(&session("a").committed(None, false, None)), None);
        let first = session("a").committed(None, true, None);
        assert_eq!(owner(&first).as_deref(), Some("a"));
        let same = session("a").committed(Some(&first), false, None);
        assert_eq!(owner(&same).as_deref(), Some("a"));
        let other = session("b").committed(Some(&same), true, None);
        assert_eq!(
            (owner(&other), other.installer.as_deref()),
            (None, Some("b"))
        );
        let back = session("a").committed(Some(&other), true, None);
        assert_eq!(owner(&back), None);
    }

    /// An adb install stores no initiating signatures, and replaces a store's source whole.
    #[test]
    fn an_adb_update_leaves_no_installer() {
        let store = session("a").committed(None, true, Some(signing()));
        assert_eq!(store.initiating_signing, Some(signing()));
        let adb = InstallSource::adb().committed(Some(&store), false, Some(signing()));
        assert_eq!(adb, InstallSource::adb());
        assert_eq!(adb.installer, None);
    }

    #[test]
    fn an_uninstalled_installer_leaves_its_initiating_name() {
        let mut s = session("a").committed(None, true, Some(signing()));
        s.package_gone("b");
        assert!(!s.initiating_uninstalled);
        s.package_gone("a");
        assert_eq!(
            s,
            InstallSource {
                initiating: Some("a".to_owned()),
                initiating_signing: Some(signing()),
                initiating_uninstalled: true,
                package_source: 2,
                ..InstallSource::default()
            }
        );
    }
}
