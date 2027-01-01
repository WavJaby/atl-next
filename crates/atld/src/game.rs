// SPDX-License-Identifier: AGPL-3.0-or-later
//! The per-app engine switches (`--cas16`, `--relaxed-float`, `--code-clear`): the one category rule behind their `auto` and the environment entry that tells the app's engine.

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

/// Is the package a game, and its category, for the log.
fn game(category: i32, flags: i32) -> (bool, String) {
    let c = app_category(category, flags.cast_unsigned());
    let why = c.map_or_else(
        || "category undefined".into(),
        |c| format!("category {c:?}"),
    );
    (c == Some(AppCategory::Game), why)
}
