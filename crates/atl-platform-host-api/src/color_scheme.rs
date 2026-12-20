// SPDX-License-Identifier: AGPL-3.0-or-later
//! The desktop's colour-scheme preference ([`ColorSchemeSource`]): what a native GTK / libadwaita program reads to pick its dark or light look.
//! The Linux implementation is the xdg-desktop-portal Settings interface (`org.freedesktop.appearance` `color-scheme`).

/// The user's colour-scheme preference, the portal's three values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorScheme {
    /// 0: no preference. A native program shows its light look, so [`ColorScheme::is_dark`] is false.
    NoPreference,
    /// 1: prefer dark.
    PreferDark,
    /// 2: prefer light.
    PreferLight,
}

impl ColorScheme {
    /// The portal's value: 1 dark, 2 light; 0 and any value the spec leaves unassigned are no preference (the settings portal spec: "other values should be treated as 0").
    pub fn from_portal(value: u32) -> Self {
        match value {
            1 => ColorScheme::PreferDark,
            2 => ColorScheme::PreferLight,
            _ => ColorScheme::NoPreference,
        }
    }

    /// Whether the desktop asks for the dark look.
    pub fn is_dark(self) -> bool {
        self == ColorScheme::PreferDark
    }
}

/// The colour scheme could not be read or watched: no session bus, or no settings portal answers.
#[derive(Debug, thiserror::Error)]
#[error("colour scheme unavailable: {0}")]
pub struct ColorSchemeError(
    /// The source's reason.
    pub String,
);

/// The desktop's colour-scheme preference, as a native desktop program reads it.
pub trait ColorSchemeSource: Send + Sync {
    /// The preference now.
    fn color_scheme(&self) -> Result<ColorScheme, ColorSchemeError>;

    /// Reports each later change on `changed`. Start the watch before the read that seeds the caller's state: a change between the read and the start is missed otherwise.
    /// The report ends when the receiver is dropped (noticed at the next change) or the source goes away; a watch that cannot start is an error.
    fn watch(&self, changed: std::sync::mpsc::Sender<ColorScheme>) -> Result<(), ColorSchemeError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings portal spec: 0 no preference, 1 prefer dark, 2 prefer light; anything else reads as 0.
    #[test]
    fn portal_values_map_to_the_three_preferences() {
        assert_eq!(ColorScheme::from_portal(0), ColorScheme::NoPreference);
        assert_eq!(ColorScheme::from_portal(1), ColorScheme::PreferDark);
        assert_eq!(ColorScheme::from_portal(2), ColorScheme::PreferLight);
        assert_eq!(ColorScheme::from_portal(3), ColorScheme::NoPreference);
        assert_eq!(
            ColorScheme::from_portal(u32::MAX),
            ColorScheme::NoPreference
        );
    }

    /// Only "prefer dark" is dark: no preference is light (AOSP's default, UI_MODE_NIGHT_NO).
    #[test]
    fn only_prefer_dark_is_dark() {
        assert!(ColorScheme::PreferDark.is_dark());
        assert!(!ColorScheme::NoPreference.is_dark());
        assert!(!ColorScheme::PreferLight.is_dark());
    }
}
