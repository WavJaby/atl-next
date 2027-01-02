// SPDX-License-Identifier: AGPL-3.0-or-later
//! The per-app switches (`--cas16`, `--relaxed-float`, `--code-clear`, `--gl-name`): the one category rule behind their `auto` and the environment entry that tells the app's process.

use atl_launch::AutoSwitch;
use atl_platform_host::{AppCategory, app_category};
use std::ffi::OsString;

/// `on` / `off` of the atld `option` decide; `auto` leaves it open.
pub(crate) fn forced(mode: AutoSwitch, option: &str) -> Option<(bool, String)> {
    match mode {
        AutoSwitch::On => Some((true, format!("{option} on"))),
        AutoSwitch::Off => Some((false, format!("{option} off"))),
        AutoSwitch::Auto => None,
    }
}

/// What the app process of a package with this `ApplicationInfo.category` and `.flags` gets: the entry `env`=1 asking its engine for a switch (none: off), and why, for the log. `decided` is what an option or a stored setting said; none: on for games.
pub(crate) fn entry(
    env: &str,
    decided: Option<(bool, String)>,
    category: i32,
    flags: i32,
) -> (Option<(OsString, OsString)>, String) {
    let (on, why) = decided.unwrap_or_else(|| game(category, flags));
    (on.then(|| (env.into(), "1".into())), why)
}

/// [`entry`] of a switch with a stored per-app setting (`--relaxed-float`, `--gl-name`): `mode` on / off wins; `auto` takes `stored` (`apps.toml`), else games by category.
pub(crate) fn stored_entry(
    env: &str,
    option: &str,
    mode: AutoSwitch,
    stored: Option<bool>,
    category: i32,
    flags: i32,
) -> (Option<(OsString, OsString)>, String) {
    let decided = forced(mode, option).or_else(|| stored.map(|on| (on, "apps.toml".to_owned())));
    entry(env, decided, category, flags)
}

/// Is the package a game, and its category, for the log.
fn game(category: i32, flags: i32) -> (bool, String) {
    let c = app_category(category, flags.cast_unsigned());
    let why = c.map_or_else(
        || "category undefined".into(),
        |c| format!("category {c:?}"),
    );
    (c == Some(AppCategory::Game), why)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every option value x stored value x category: a game by category (CATEGORY_GAME = 0), a legacy game (FLAG_IS_GAME = 1 << 25, category unset = -1), another category (CATEGORY_SOCIAL = 4, also with the flag) and none.
    #[test]
    fn resolution_table() {
        const FLAG: i32 = 1 << 25;
        let categories = [
            (0, 0, true, "category Game"),
            (-1, FLAG, true, "category Game"),
            (4, 0, false, "category Social"),
            (4, FLAG, false, "category Social"),
            (-1, 0, false, "category undefined"),
        ];
        for (category, flags, game, category_why) in categories {
            for stored in [None, Some(true), Some(false)] {
                for (mode, on, why) in [
                    (AutoSwitch::On, true, "--x on"),
                    (AutoSwitch::Off, false, "--x off"),
                    (
                        AutoSwitch::Auto,
                        stored.unwrap_or(game),
                        if stored.is_some() {
                            "apps.toml"
                        } else {
                            category_why
                        },
                    ),
                ] {
                    let entry = on.then(|| ("ATL_X".into(), "1".into()));
                    assert_eq!(
                        stored_entry("ATL_X", "--x", mode, stored, category, flags),
                        (entry, why.to_owned()),
                        "{mode:?} stored {stored:?} category {category} flags {flags:#x}"
                    );
                }
            }
        }
    }
}
