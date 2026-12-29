// SPDX-License-Identifier: AGPL-3.0-or-later
//! The protocol of `atl-artd`, the one-shot dexopt helper (AOSP's `Artd`, one call per process): the [`Command`] is its one argument as JSON, the [`Reply`] its one line of stdout as JSON.
//! [`Reply::Err`] exits non-zero. Paths are as the helper's sandbox shows them; fields follow `IArtd.aidl`.

use serde::{Deserialize, Serialize};

/// The dex file and how it is compiled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub dex: String,
    pub isa: String,
    /// compiler filter (`verify`, `speed-profile`, ...)
    pub filter: String,
    /// class loader context (`PCL[]`)
    pub context: String,
}

/// A profile `dexopt` or `merge` reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Profile {
    /// the package's reference profile
    Ref,
    /// an uncommitted one that `merge` or `rewrite` wrote, by its id
    Tmp(String),
}

/// What `rewrite` copies the reference profile from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    /// `assets/art-profile/baseline.prof` in the APK
    Embedded,
    /// `primary.prof` in the `.dm` beside the APK
    Dm,
    /// the current reference profile (after an update: only what still matches the dex passes)
    Ref,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// `getDexoptNeeded` with AOSP Dexopter's default triggers.
    Needed(Target),
    Dexopt {
        target: Target,
        package: String,
        profile: Option<Profile>,
        /// read the `.dm` beside the dex
        dm: bool,
        /// reuse the vdex of the dex's current artifacts
        input_vdex: bool,
        reason: String,
        target_sdk: i32,
        /// background priority, else interactive
        background: bool,
        debuggable: bool,
        /// write an app image (`base.art`), as AOSP does for a profile-guided filter
        app_image: bool,
    },
    /// `isProfileUsable` of the dex's reference profile: it exists and matches the dex.
    Usable { package: String, dex: String },
    /// Merges the current profile of user 0 (and `base`) into a tmp profile.
    Merge {
        package: String,
        dex: String,
        base: Option<Profile>,
    },
    /// Writes a tmp profile from `source`, keeping what matches the dex.
    Rewrite {
        package: String,
        dex: String,
        source: Source,
    },
    /// Makes the tmp profile `id` the dex's reference profile.
    Commit {
        package: String,
        dex: String,
        id: String,
    },
}

/// `ArtifactsLocation.aidl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Location {
    NoneOrError,
    DalvikCache,
    NextToDex,
    Dm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Needed {
        needed: bool,
        vdex_usable: bool,
        location: Location,
        has_dex_code: bool,
    },
    Dexopt {
        cancelled: bool,
        wall_ms: i64,
        cpu_ms: i64,
        size: i64,
        size_before: i64,
    },
    /// None: no new information, nothing written.
    Merge {
        tmp: Option<String>,
    },
    /// The id of the written tmp profile.
    Rewrite(String),
    /// `rewrite`: the source holds no profile.
    NoProfile,
    /// `rewrite`: the source's profile does not fit the dex.
    BadProfile(String),
    Commit,
    Usable(bool),
    Err(String),
}

/// What the services know of an install that the helper's caller (atld) cannot read from the files: the compile of one package ahead of its commit. Names are the commit's (`base.apk`, `split_<name>.apk`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub isa: String,
    pub target_sdk: i32,
    pub debuggable: bool,
    /// the manifest or the platform forbids compiled code (debuggable, VM safe mode, embedded dex): `verify` whatever the profile
    pub verify_only: bool,
    pub apks: Vec<PlanApk>,
    /// the Java shared libraries the contexts name (Android paths), dex2oat reads them
    pub libraries: Vec<String>,
}

/// One installed package the idle compile may work on (control `DexoptQueue`): its plan as an install would make it now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub package: String,
    pub plan: Plan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanApk {
    pub name: String,
    /// class loader context (AOSP PrimaryDexUtils.computeClassLoaderContexts)
    pub context: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: Serialize + for<'a> Deserialize<'a> + PartialEq + std::fmt::Debug>(value: T) {
        let text = serde_json::to_string(&value).unwrap();
        // one line: the reply is read as a line, the command is one argument
        assert!(!text.contains('\n'), "{text}");
        assert_eq!(serde_json::from_str::<T>(&text).unwrap(), value, "{text}");
    }

    #[test]
    fn commands_and_replies_round_trip() {
        let target = Target {
            dex: "base.apk".into(),
            isa: "x86_64".into(),
            filter: "verify".into(),
            context: "PCL[]".into(),
        };
        round_trip(Command::Needed(target.clone()));
        round_trip(Command::Dexopt {
            target,
            package: "a.b".into(),
            profile: Some(Profile::Tmp("7".into())),
            dm: true,
            input_vdex: false,
            reason: "install\nx".into(),
            target_sdk: 35,
            background: false,
            debuggable: false,
            app_image: true,
        });
        round_trip(Command::Merge {
            package: "a.b".into(),
            dex: "base.apk".into(),
            base: Some(Profile::Ref),
        });
        round_trip(Command::Rewrite {
            package: "a.b".into(),
            dex: "base.apk".into(),
            source: Source::Dm,
        });
        round_trip(Command::Usable {
            package: "a.b".into(),
            dex: "base.apk".into(),
        });
        round_trip(Command::Commit {
            package: "a.b".into(),
            dex: "base.apk".into(),
            id: "7".into(),
        });
        round_trip(Reply::Needed {
            needed: true,
            vdex_usable: false,
            location: Location::NextToDex,
            has_dex_code: true,
        });
        round_trip(Reply::Merge { tmp: None });
        round_trip(Reply::Rewrite("7".into()));
        round_trip(Reply::Err("a\nb".into()));
        assert!(serde_json::from_str::<Command>(r#"{"Nope":{}}"#).is_err());
    }
}
