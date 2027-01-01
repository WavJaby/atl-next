// SPDX-License-Identifier: AGPL-3.0-or-later
//! The one category rule behind the per-app engine switches whose `auto` means games (`--cas16`, `--relaxed-float`).

use atl_platform_host::{AppCategory, app_category};

/// Is a package with this `ApplicationInfo.category` and `.flags` a game, and the category, for the log.
pub(crate) fn game(category: i32, flags: i32) -> (bool, String) {
    let c = app_category(category, flags.cast_unsigned());
    let why = c.map_or_else(
        || "category undefined".into(),
        |c| format!("category {c:?}"),
    );
    (c == Some(AppCategory::Game), why)
}
