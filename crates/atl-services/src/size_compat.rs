// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/wm/AppCompatSizeCompatModePolicy.java
//! Size compat: which Task keeps the size and dpi it was launched with while its window changes; the window shows it scaled between bars.
//! AOSP AppCompatSizeCompatModePolicy.shouldCreateAppCompatDisplayInsets:443-485, decided by the Task's root activity (one window per Task).

use atl_parcelables::android::content::pm::ActivityInfo;
use atl_parcelables::codecs::android::content::pm::PackageManager_Property::PropertyValue;

use crate::config_diff::{
    CONFIG_ORIENTATION, CONFIG_SCREEN_LAYOUT, CONFIG_SCREEN_SIZE, CONFIG_SMALLEST_SCREEN_SIZE,
};
use crate::installed::Declared;
use crate::packages::{PackageRecord, is_resizeable_mode, real_config_changes};
use crate::tasks::{TaskId, Tasks};

/// ActivityInfo.FLAG_SUPPORTS_PICTURE_IN_PICTURE
const FLAG_SUPPORTS_PICTURE_IN_PICTURE: i32 = 0x0040_0000;
/// ApplicationInfo.CATEGORY_GAME
const CATEGORY_GAME: i32 = 0;
/// Build.VERSION_CODES.BAKLAVA: universal resizeability by default (UNIVERSAL_RESIZABLE_BY_DEFAULT)
const BAKLAVA: i32 = 36;
const PROPERTY_ALLOW_RESTRICTED_RESIZABILITY: &str =
    "android.window.PROPERTY_COMPAT_ALLOW_RESTRICTED_RESIZABILITY";
/// What a window turning from a launch shape into a maximised one can change; a game missing one is relaunched by it.
const RESIZE_CHANGES: u32 =
    CONFIG_ORIENTATION | CONFIG_SCREEN_LAYOUT | CONFIG_SCREEN_SIZE | CONFIG_SMALLEST_SCREEN_SIZE;

/// Whether a Task rooted at `a` keeps its size. `properties`: its package's manifest `<property>`s.
/// `game_adaptation` (`--game-size-compat`): AOSP's per-app FORCE_NON_RESIZE_APP, on for a fixed-shape game a resize would relaunch; off = AOSP.
pub(crate) fn keeps_size(a: &ActivityInfo, properties: &[Declared], game_adaptation: bool) -> bool {
    if a.supports_size_changes {
        return false;
    }
    // ActivityInfo.isFixedOrientation: nosensor 5 and locked 14 beside the portrait and landscape values
    let fixed_shape = matches!(a.screen_orientation, 0 | 1 | 5..=9 | 11 | 12 | 14)
        || a.min_aspect_ratio != 0.0
        || a.max_aspect_ratio != 0.0;
    if !fixed_shape {
        return false;
    }
    let app = &a.component.application_info;
    let game = app.category == CATEGORY_GAME;
    let universal = !game
        && app.target_sdk_version >= BAKLAVA
        && !properties.iter().any(|d| {
            let p = &d.property;
            p.name.as_deref() == Some(PROPERTY_ALLOW_RESTRICTED_RESIZABILITY)
                && matches!(p.value, PropertyValue::Boolean(true))
                && (p.class_name.is_none() || p.class_name == a.component.item.name)
        });
    let resizeable = is_resizeable_mode(a.resize_mode)
        || a.flags & FLAG_SUPPORTS_PICTURE_IN_PICTURE != 0
        || universal;
    !resizeable
        || (game_adaptation && game && real_config_changes(a) & RESIZE_CHANGES != RESIZE_CHANGES)
}

/// Freezes the new Task `task` when its root activity `root` (of `package`) keeps its size.
pub(crate) fn apply<C: Clone + PartialEq>(
    tasks: &Tasks<C>,
    task: TaskId,
    root: &ActivityInfo,
    package: Option<&PackageRecord>,
) {
    let properties = package.map_or(&[][..], |p| &p.properties);
    if keeps_size(root, properties, tasks.game_size_compat()) {
        tasks.freeze(task);
    }
}

#[cfg(test)]
mod tests {
    use atl_parcelables::codecs::android::content::pm::PackageManager_Property::PackageManager_Property;

    use super::*;
    use std::sync::Arc;

    /// A game at targetSdk 36 with an unset resize mode (RESIZEABLE_VIA_SDK_VERSION).
    fn game(orientation: i32, resize_mode: i32, config_changes: i32) -> ActivityInfo {
        let mut a = crate::packages::fixture::activity("com.example", "com.example.Main");
        a.screen_orientation = orientation;
        a.resize_mode = resize_mode;
        a.config_changes = config_changes;
        Arc::make_mut(&mut a.component.application_info).category = CATEGORY_GAME;
        Arc::make_mut(&mut a.component.application_info).target_sdk_version = BAKLAVA;
        a
    }

    #[test]
    fn a_fixed_shape_game_a_resize_would_relaunch_keeps_its_size() {
        // Fancade: userPortrait, resizeable, orientation|screenSize
        let fancade = game(12, 1, 0x480);
        assert!(keeps_size(&fancade, &[], true));
        // AOSP alone: resizeable, so not size compat
        assert!(!keeps_size(&fancade, &[], false));
        // Crossy Road: fullUser, not resizeable, handles everything
        let crossy = game(13, 0, 0x4000_3fff);
        assert!(!keeps_size(&crossy, &[], true));
        assert!(!keeps_size(&crossy, &[], false));
        // a game that handles every resize change follows its window
        assert!(!keeps_size(&game(12, 1, 0xd80), &[], true));
        // only a game is adapted
        let mut app = game(12, 1, 0x480);
        Arc::make_mut(&mut app.component.application_info).category = -1;
        assert!(!keeps_size(&app, &[], true));
    }

    #[test]
    fn aosp_overrides_come_first() {
        // not resizeable and fixed: size compat with the switch off, unless it says it supports size changes
        let mut a = game(1, 0, 0);
        assert!(keeps_size(&a, &[], false));
        a.supports_size_changes = true;
        assert!(!keeps_size(&a, &[], true));
        // picture-in-picture counts as resizeable
        let mut pip = game(1, 0, 0);
        pip.flags |= FLAG_SUPPORTS_PICTURE_IN_PICTURE;
        assert!(!keeps_size(&pip, &[], false));
        // targetSdk 36 and not a game: universally resizeable, unless the property restricts it
        let mut app = game(1, 0, 0);
        Arc::make_mut(&mut app.component.application_info).category = -1;
        assert!(!keeps_size(&app, &[], true));
        let restricted = Declared {
            location: 0,
            property: PackageManager_Property {
                name: Some(PROPERTY_ALLOW_RESTRICTED_RESIZABILITY.into()),
                package_name: None,
                class_name: None,
                value: PropertyValue::Boolean(true),
            },
        };
        assert!(keeps_size(&app, &[restricted], true));
        // below 36, a fixed aspect alone restricts too
        Arc::make_mut(&mut app.component.application_info).target_sdk_version = 35;
        app.screen_orientation = -1;
        assert!(!keeps_size(&app, &[], true));
        app.max_aspect_ratio = 1.86;
        assert!(keeps_size(&app, &[], true));
    }
}
