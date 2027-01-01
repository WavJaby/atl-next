// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--relaxed-float` + `apps.toml` `relaxed_float`: whether a translated app's float may differ in NaN payloads, flags and estimates (the engine's [`atl_engine_api::HOST_RELAXED_FLOAT`]).

use atl_engine_api::RELAXED_FLOAT_ENV;
use atl_launch::RelaxedFloat;
use std::ffi::OsString;

/// What the app process gets: the environment entry asking its engine for relaxed float (none: exact), and why, for the log.
/// `mode` on / off wins; `auto` takes the app's `stored` setting, else games by category.
pub(crate) fn resolve(
    mode: RelaxedFloat,
    stored: Option<bool>,
    category: i32,
    flags: i32,
) -> (Option<(OsString, OsString)>, String) {
    let (on, why) = match (mode, stored) {
        (RelaxedFloat::On, _) => (true, "--relaxed-float on".to_owned()),
        (RelaxedFloat::Off, _) => (false, "--relaxed-float off".to_owned()),
        (RelaxedFloat::Auto, Some(on)) => (on, "apps.toml".to_owned()),
        (RelaxedFloat::Auto, None) => crate::game::game(category, flags),
    };
    (on.then(|| (RELAXED_FLOAT_ENV.into(), "1".into())), why)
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
                    (RelaxedFloat::On, true, "--relaxed-float on"),
                    (RelaxedFloat::Off, false, "--relaxed-float off"),
                    (
                        RelaxedFloat::Auto,
                        stored.unwrap_or(game),
                        if stored.is_some() {
                            "apps.toml"
                        } else {
                            category_why
                        },
                    ),
                ] {
                    let entry = on.then(|| ("ATL_RELAXED_FLOAT".into(), "1".into()));
                    assert_eq!(
                        resolve(mode, stored, category, flags),
                        (entry, why.to_owned()),
                        "{mode:?} stored {stored:?} category {category} flags {flags:#x}"
                    );
                }
            }
        }
    }
}
