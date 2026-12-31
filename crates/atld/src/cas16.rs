// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--cas16`: how a translated app's 16-byte cmpxchg runs on a host CPU without one (the engine's [`atl_engine_api::HOST_CAS16_LOCK`]).

use atl_engine_api::CAS16_LOCK_ENV;
use atl_platform_host::{AppCategory, app_category};
use std::ffi::OsString;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Cas16 {
    /// The lock for games only: it is faster, but not atomic against 8-byte and narrower accesses of the same 16 bytes.
    Auto,
    /// The lock for every app.
    Lock,
    /// No lock: the other threads stop for the operation, the exact behaviour.
    Stop,
}

impl Cas16 {
    /// What the app process of a package with this `ApplicationInfo.category` and `.flags` gets: the environment entry asking its engine for the lock (none: stop), and why, for the log.
    pub(crate) fn resolve(
        self,
        category: i32,
        flags: i32,
    ) -> (Option<(OsString, OsString)>, String) {
        let (lock, why) = match self {
            Self::Lock => (true, "--cas16 lock".to_owned()),
            Self::Stop => (false, "--cas16 stop".to_owned()),
            Self::Auto => {
                let c = app_category(category, flags.cast_unsigned());
                let why = c.map_or_else(
                    || "category undefined".into(),
                    |c| format!("category {c:?}"),
                );
                (c == Some(AppCategory::Game), why)
            }
        };
        (lock.then(|| (CAS16_LOCK_ENV.into(), "1".into())), why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every mode against a game by category (CATEGORY_GAME = 0), another category (CATEGORY_SOCIAL = 4), a legacy game (FLAG_IS_GAME = 1 << 25, category unset = -1) and neither.
    #[test]
    fn resolution_table() {
        const GAME_FLAG: i32 = 1 << 25;
        for (mode, category, flags, lock, why) in [
            (Cas16::Auto, 0, 0, true, "category Game"),
            (Cas16::Auto, 4, 0, false, "category Social"),
            // a declared category wins over the legacy flag
            (Cas16::Auto, 4, GAME_FLAG, false, "category Social"),
            (Cas16::Auto, -1, GAME_FLAG, true, "category Game"),
            (Cas16::Auto, -1, 0, false, "category undefined"),
            (Cas16::Lock, 4, 0, true, "--cas16 lock"),
            (Cas16::Lock, -1, 0, true, "--cas16 lock"),
            (Cas16::Stop, 0, GAME_FLAG, false, "--cas16 stop"),
        ] {
            let entry = lock.then(|| (OsString::from("ATL_CAS16_LOCK"), OsString::from("1")));
            assert_eq!(
                mode.resolve(category, flags),
                (entry, why.to_owned()),
                "{mode:?} category {category} flags {flags:#x}"
            );
        }
    }
}
