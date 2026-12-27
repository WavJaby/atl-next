// SPDX-License-Identifier: AGPL-3.0-or-later
//! The desktop's application launcher ([`LauncherEntries`]): one entry (+ icon) per launcher activity of an installed package, the desktop-side image of AOSP's LauncherApps activity list.
//! Inputs are plain data the caller resolved (labels, icon PNG, settings); the implementation owns the desktop's file formats and places, and keeps a per-root record of its inputs so a setting change re-renders without the caller.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A launcher call failed: a name that is not safe in a file name, a value the entry format cannot carry, another root's entry in the way, or the file system.
#[derive(Debug, thiserror::Error)]
#[error("launcher entries: {0}")]
pub struct LauncherError(
    /// The reason.
    pub String,
);

/// `ApplicationInfo.category` values (CATEGORY_GAME..CATEGORY_ACCESSIBILITY, 0..8); CATEGORY_UNDEFINED (-1) is `None` in [`app_category`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppCategory {
    /// CATEGORY_GAME.
    Game,
    /// CATEGORY_AUDIO.
    Audio,
    /// CATEGORY_VIDEO.
    Video,
    /// CATEGORY_IMAGE.
    Image,
    /// CATEGORY_SOCIAL.
    Social,
    /// CATEGORY_NEWS.
    News,
    /// CATEGORY_MAPS.
    Maps,
    /// CATEGORY_PRODUCTIVITY.
    Productivity,
    /// CATEGORY_ACCESSIBILITY.
    Accessibility,
}

/// Each category with its `ApplicationInfo.java` constant name and value; `xtask check` step `tables` compares this to the pinned source.
pub const APP_CATEGORIES: [(AppCategory, &str, i32); 9] = [
    (AppCategory::Game, "CATEGORY_GAME", 0),
    (AppCategory::Audio, "CATEGORY_AUDIO", 1),
    (AppCategory::Video, "CATEGORY_VIDEO", 2),
    (AppCategory::Image, "CATEGORY_IMAGE", 3),
    (AppCategory::Social, "CATEGORY_SOCIAL", 4),
    (AppCategory::News, "CATEGORY_NEWS", 5),
    (AppCategory::Maps, "CATEGORY_MAPS", 6),
    (AppCategory::Productivity, "CATEGORY_PRODUCTIVITY", 7),
    (AppCategory::Accessibility, "CATEGORY_ACCESSIBILITY", 8),
];

/// `ApplicationInfo.FLAG_IS_GAME` (1<<25, deprecated for CATEGORY_GAME); `xtask check` step `tables` compares it to the pinned source.
pub const FLAG_IS_GAME: u32 = 1 << 25;

/// The category AOSP's own readers use (`ApplicationInfo.getCategory` semantics): the declared category, else [`AppCategory::Game`] for a package with `FLAG_IS_GAME`; `None` for CATEGORY_UNDEFINED or an unknown value.
pub fn app_category(category: i32, flags: u32) -> Option<AppCategory> {
    APP_CATEGORIES
        .iter()
        .find(|(_, _, v)| *v == category)
        .map(|(c, _, _)| *c)
        .or_else(|| (flags & FLAG_IS_GAME != 0).then_some(AppCategory::Game))
}

/// One launcher activity of a package.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherEntry {
    /// The activity's class name; entries after the first start `<package>/<activity>`, the first starts the package's launch intent.
    pub activity: String,
    /// The label in the default configuration.
    pub label: String,
    /// The label per BCP-47 tag of the APK's locales (`zh-TW`, `sr-Latn`); a tag with no POSIX form is dropped.
    pub labels: BTreeMap<String, String>,
    /// The icon as a PNG; `None` keeps the icon already installed for this entry. Not part of the record.
    #[serde(skip)]
    pub icon_png: Option<Vec<u8>>,
}

/// What the launcher shows for one package; the first entry is the package's launch activity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherApp {
    /// The desktop identity (`atl_platform_types::app_id`): file id, icon name and window class of the first entry; further entries append `.<index>` to the file id and icon.
    pub app_id: String,
    /// The Android package name.
    pub package: String,
    /// The package's category.
    pub category: Option<AppCategory>,
    /// The installed code's identity: a changed stamp means the icon needs a new render.
    pub stamp: String,
    /// The absolute path of the `atl` client the entries run.
    pub atl: PathBuf,
    /// The launcher activities, none = no entry.
    pub entries: Vec<LauncherEntry>,
}

/// The user's settings for one package, resolved by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LauncherPrefs {
    /// An entry is wanted at all (the global and the per-app setting).
    pub enabled: bool,
    /// The app runs on the desktop's non-default GPU.
    pub discrete_gpu: bool,
}

/// The desktop's launcher entries for the apps of one data root. A root's files are told apart by the entry's `X-ATL-DataRoot`; calls never touch another root's.
pub trait LauncherEntries: Send + Sync {
    /// Writes `app`'s record, icons (when given) and entries; an app with no entries is [`Self::remove`]. `prefs.enabled == false` writes the record and icons only.
    /// True: a file was written or removed. A file that already holds what would be written is left alone (no desktop rescan on a repeated publish).
    fn publish(
        &self,
        root: &Path,
        app: &LauncherApp,
        prefs: LauncherPrefs,
    ) -> Result<bool, LauncherError>;

    /// Does a record of `root` carry `stamp` with every entry's icon installed: the code of that stamp needs no new icon render.
    fn rendered(&self, root: &Path, stamp: &str) -> Result<bool, LauncherError>;

    /// Re-renders `package`'s entries from its record under `prefs`; false when the root holds no record of it.
    fn apply(
        &self,
        root: &Path,
        package: &str,
        prefs: LauncherPrefs,
    ) -> Result<bool, LauncherError>;

    /// Removes `package`'s entries, icons and record (entry before icon).
    fn remove(&self, root: &Path, package: &str) -> Result<(), LauncherError>;

    /// ATL's own two entries for `root`, "ATL (background)" (`<atl> start`) and "Stop ATL" (`<atl> stop`): written when `enabled`, else this root's removed.
    /// Another root's or a foreign file keeps its place, as with app entries. True: a file was written or removed.
    fn publish_atl(&self, root: &Path, atl: &Path, enabled: bool) -> Result<bool, LauncherError>;

    /// Removes every entry, icon and record of `root` whose package is not in `packages`; the removed package names.
    fn retain(&self, root: &Path, packages: &[String]) -> Result<Vec<String>, LauncherError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_is_the_declared_one_else_the_game_flag() {
        assert_eq!(app_category(3, 0), Some(AppCategory::Image));
        assert_eq!(
            app_category(8, FLAG_IS_GAME),
            Some(AppCategory::Accessibility)
        );
        assert_eq!(app_category(-1, FLAG_IS_GAME), Some(AppCategory::Game));
        assert_eq!(app_category(-1, 0), None);
        assert_eq!(app_category(99, 1), None);
    }
}
