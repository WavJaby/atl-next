// SPDX-License-Identifier: AGPL-3.0-or-later
//! The compat changes PlatformCompat reads at boot and the ones an app runs with disabled (frameworks/base/services/core/java/com/android/server/compat/CompatConfig.java, CompatChange.java, CompatibilityChangeInfo.java).
//! Source: every file of [`DIR`] (the converter's goal atl-compat-config). A device also reads each APEX's etc/compatconfig (loadConfigFiles :114-125); ATL has no APEX tree, so the APEX jars' files sit in the same directory.
//! In an app a change absent from its disabled list is enabled (AppCompatCallbacks.isChangeEnabled), so a list that lacks a target-SDK-gated change gives an old app the new behaviour.
//! Not modelled: overrides (`am compat`, device_config app_compat_overrides), loggable changes (logging only).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context as _, Result, ensure};

/// The config directory below the partitions' root (Environment.getRootDirectory() + etc/compatconfig).
pub const DIR: &str = "system/etc/compatconfig";

/// One `<compat-change>` as CompatibilityChangeInfo holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    disabled: bool,
    /// mEnableSinceTargetSdk; None = not gated.
    since: Option<i32>,
}

/// Change id -> its row (CompatConfig.mChanges).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompatConfig(BTreeMap<i64, Change>);

impl CompatConfig {
    /// Every file of [`DIR`] under `root`. A missing or empty directory is an error where AOSP goes on: with no list every gated change is enabled in every app, and the directory is ATL's own placement.
    pub fn read(root: &Path) -> Result<CompatConfig> {
        let dir = root.join(DIR);
        let mut config = CompatConfig::default();
        for e in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let path = e?.path();
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            config
                .file(&text)
                .with_context(|| format!("compat config {}", path.display()))?;
        }
        ensure!(
            !config.0.is_empty(),
            "no compat change in {}",
            dir.display()
        );
        Ok(config)
    }

    /// CompatConfig.readConfig: a repeated id replaces the earlier row.
    fn file(&mut self, text: &str) -> Result<()> {
        let doc = roxmltree::Document::parse(text)?;
        for e in doc
            .root_element()
            .children()
            .filter(|e| e.has_tag_name("compat-change"))
        {
            let id = e.attribute("id").context("<compat-change> without id")?;
            let id = id.parse().with_context(|| format!("change id {id}"))?;
            let sdk = |name: &str| -> Result<Option<i32>> {
                let value = e.attribute(name).map(str::parse::<i32>).transpose();
                Ok(value
                    .with_context(|| format!("change {id}: {name}"))?
                    .filter(|&v| v > 0))
            };
            // @EnabledAfter(X) = @EnabledSince(X + 1), and wins over it
            let since = match sdk("enableAfterTargetSdk")? {
                Some(after) => Some(after + 1),
                None => sdk("enableSinceTargetSdk")?,
            };
            let disabled = e.attribute("disabled") == Some("true");
            self.0.insert(id, Change { disabled, since });
        }
        Ok(())
    }

    /// CompatConfig.getDisabledChanges for an app targeting `target_sdk` on platform `platform_sdk`, ascending: the changes CompatChange.isEnabled answers false for.
    pub fn disabled(&self, target_sdk: i32, platform_sdk: i32) -> Vec<i64> {
        let sdk = target_sdk.min(platform_sdk);
        self.0
            .iter()
            .filter(|(_, c)| c.disabled || c.since.is_some_and(|since| sdk < since))
            .map(|(&id, _)| id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATFORM: i32 = 36;

    fn config() -> CompatConfig {
        let mut c = CompatConfig::default();
        // the first row is PendingIntent's (@EnabledAfter R = 30) as process-compat-config writes it
        c.file(
            r#"<?xml version='1.0' encoding='utf-8'?>
<config>
  <compat-change enableAfterTargetSdk="30" id="160794467" name="PENDING_INTENT_EXPLICIT_MUTABILITY_REQUIRED" />
  <compat-change enableSinceTargetSdk="37" id="7" name="FUTURE" />
  <compat-change id="5" name="ALWAYS" />
  <compat-change disabled="true" enableSinceTargetSdk="21" id="3" name="OFF" />
</config>"#,
        )
        .expect("the config parses");
        c
    }

    #[test]
    fn target_sdk_gates_a_change() {
        assert_eq!(config().disabled(29, PLATFORM), [3, 7, 160_794_467]);
        assert_eq!(config().disabled(30, PLATFORM), [3, 7, 160_794_467]);
        assert_eq!(config().disabled(31, PLATFORM), [3, 7]);
    }

    /// A change gated by an SDK newer than the platform stays off whatever the app targets (CompatChange.isEnabled's min).
    #[test]
    fn platform_sdk_caps_the_target() {
        assert_eq!(config().disabled(10_000, PLATFORM), [3, 7]);
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        assert!(CompatConfig::read(Path::new("/nonexistent")).is_err());
    }
}
