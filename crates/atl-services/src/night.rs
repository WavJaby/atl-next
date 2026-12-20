// SPDX-License-Identifier: AGPL-3.0-or-later
//! The night state: where the global configuration's night bits come from, the one source of its uiMode. Held by `Tasks`, read by every service's configuration and by the `uimode` service's answers.
//! Plain policy (no binder), so `tasks` and the activity services use it without the converter.

/// Configuration.UI_MODE_TYPE_NORMAL / UI_MODE_NIGHT_NO / UI_MODE_NIGHT_YES (Configuration.java).
const UI_MODE_TYPE_NORMAL: i32 = 0x01;
const UI_MODE_NIGHT_NO: i32 = 0x10;
const UI_MODE_NIGHT_YES: i32 = 0x20;
/// UiModeManager.MODE_NIGHT_AUTO / MODE_NIGHT_NO.
const MODE_NIGHT_AUTO: i32 = 0;
const MODE_NIGHT_NO: i32 = 1;

/// Where the global configuration's night bits come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Night {
    /// AOSP's default for a normal device: mNightMode = config_defaultNightMode = MODE_NIGHT_NO, so the bits are UI_MODE_NIGHT_NO (UiModeManagerService.updateConfigurationLocked: a fixed YES / NO mode computes the night bits from itself).
    #[default]
    No,
    /// Desktop adaptation (atld `--follow-desktop-theme`): the night bits follow the desktop's colour scheme, `dark` = it prefers dark.
    /// AOSP's own case of night bits that follow a source outside the mode is MODE_NIGHT_AUTO: updateConfigurationLocked takes `mComputedNightMode` from the TwilightManager's last state (updateComputedNightModeLocked), and
    /// getNightMode answers `mNightMode`, the mode (MODE_NIGHT_AUTO), never the computed bit. So an app that asks sees AUTO while its Configuration says night yes / no, as on a device with the dark theme set to follow the sun.
    Desktop {
        /// the desktop prefers dark
        dark: bool,
    },
}

impl Night {
    /// The global configuration's uiMode: UI_MODE_TYPE_NORMAL (mDefaultUiModeType; no car, dock, TV or watch here) with the night bits.
    pub fn ui_mode(self) -> i32 {
        UI_MODE_TYPE_NORMAL
            | match self {
                Night::Desktop { dark: true } => UI_MODE_NIGHT_YES,
                Night::No | Night::Desktop { dark: false } => UI_MODE_NIGHT_NO,
            }
    }

    /// getNightMode: mNightMode, the mode, not the computed night bit.
    pub fn mode(self) -> i32 {
        match self {
            Night::No => MODE_NIGHT_NO,
            Night::Desktop { .. } => MODE_NIGHT_AUTO,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Configuration.java: UI_MODE_TYPE_NORMAL 0x01 with UI_MODE_NIGHT_NO 0x10 = 0x11 (AOSP's default, 17) / UI_MODE_NIGHT_YES 0x20 = 0x21 (33). Following the desktop is on a light or no-preference desktop the same as AOSP's default.
    #[test]
    fn night_state_gives_the_ui_mode_bits() {
        assert_eq!(Night::No.ui_mode(), 0x11);
        assert_eq!(Night::Desktop { dark: false }.ui_mode(), 0x11);
        assert_eq!(Night::Desktop { dark: true }.ui_mode(), 0x21);
        assert_eq!(Night::default(), Night::No);
    }

    /// UiModeManager.MODE_NIGHT_NO = 1 for the fixed default; MODE_NIGHT_AUTO = 0 whenever the bits follow the desktop, dark or light (UiModeManagerService.getNightMode returns mNightMode).
    #[test]
    fn night_mode_is_the_mode_not_the_computed_bit() {
        assert_eq!(Night::No.mode(), 1);
        assert_eq!(Night::Desktop { dark: false }.mode(), 0);
        assert_eq!(Night::Desktop { dark: true }.mode(), 0);
    }
}
