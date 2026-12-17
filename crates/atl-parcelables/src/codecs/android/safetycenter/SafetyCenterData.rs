// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.safetycenter.SafetyCenterData (framework-s/java/android/safetycenter/SafetyCenterData.java writeToParcel, SDK >= U): the status as a typed object, four typed lists (issues, entries or groups, static entry groups, dismissed issues), the extras Bundle.
//! The status is SafetyCenterStatus.writeToParcel: title and summary as CharSequences, the severity and the refresh status ints.
//! What a disabled Safety Center answers has no issue and no entry: only empty (or null) lists are read, a list with an element is refused and counted.

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SafetyCenterStatus {
    pub title: Option<String>,
    pub summary: Option<String>,
    pub severity_level: i32,
    pub refresh_status: i32,
}

impl Part for SafetyCenterStatus {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_char_sequence(p, &self.title)?;
        w_char_sequence(p, &self.summary)?;
        w_i32(p, self.severity_level)?;
        w_i32(p, self.refresh_status)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(SafetyCenterStatus {
            title: r_char_sequence(p)?,
            summary: r_char_sequence(p)?,
            severity_level: r_i32(p)?,
            refresh_status: r_i32(p)?,
        })
    }
}

/// The four lists as written: the count, negative for null, always without elements.
#[derive(Debug, Clone, Default)]
pub struct SafetyCenterData {
    pub status: Option<SafetyCenterStatus>,
    pub issues: i32,
    pub entries_or_groups: i32,
    pub static_entry_groups: i32,
    pub dismissed_issues: i32,
    pub extras: Option<Bundle>,
}

impl Part for SafetyCenterData {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_typed(p, &self.status)?;
        w_i32(p, self.issues)?;
        w_i32(p, self.entries_or_groups)?;
        w_i32(p, self.static_entry_groups)?;
        w_i32(p, self.dismissed_issues)?;
        w_bundle(p, &self.extras)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(SafetyCenterData {
            status: r_typed(p)?,
            issues: r_absent_array(p, "android.safetycenter.SafetyCenterIssue")?,
            entries_or_groups: r_absent_array(p, "android.safetycenter.SafetyCenterEntryOrGroup")?,
            static_entry_groups: r_absent_array(
                p,
                "android.safetycenter.SafetyCenterStaticEntryGroup",
            )?,
            dismissed_issues: r_absent_array(p, "android.safetycenter.SafetyCenterIssue")?,
            extras: r_bundle(p)?,
        })
    }
}

crate::codec!(SafetyCenterData);
