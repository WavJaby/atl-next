// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.SyncRequest (SyncRequest.java writeToParcel :155-166 / SyncRequest(Parcel) :168-179): IContentService.sync / syncAsUser's argument, which ContentResolver.requestSync(SyncRequest) and
//! requestSync(Account, String, Bundle) (through a Builder) send. Every field is modelled, the Account as writeParcelable carries it (class name, then the body); another class there is refused.

use crate::codecs::android::accounts::Account::Account;
use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

const ACCOUNT: &str = "android.accounts.Account";

/// Field order: extras (writeBundle), syncFlexTimeSecs, syncRunTimeSecs (long), isPeriodic, disallowMetered, isAuthority, isExpedited, isScheduledAsExpeditedJob (int 0/1),
/// accountToSync (writeParcelable: class name, null = null name), authority (String16).
#[derive(Debug, Clone, Default)]
pub struct SyncRequest {
    pub extras: Option<Bundle>,
    pub sync_flex_time_secs: i64,
    pub sync_run_time_secs: i64,
    pub is_periodic: bool,
    pub disallow_metered: bool,
    pub is_authority: bool,
    pub is_expedited: bool,
    pub is_scheduled_as_expedited_job: bool,
    pub account_to_sync: Option<Account>,
    pub authority: Option<String>,
}

impl Part for SyncRequest {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_bundle(p, &self.extras)?;
        w_i64(p, self.sync_flex_time_secs)?;
        w_i64(p, self.sync_run_time_secs)?;
        w_bool(p, self.is_periodic)?;
        w_bool(p, self.disallow_metered)?;
        w_bool(p, self.is_authority)?;
        w_bool(p, self.is_expedited)?;
        w_bool(p, self.is_scheduled_as_expedited_job)?;
        match &self.account_to_sync {
            None => w_class(p, None)?,
            Some(a) => {
                w_class(p, Some(ACCOUNT))?;
                a.write(p)?;
            }
        }
        w_str16(p, &self.authority)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let extras = r_bundle(p)?;
        let sync_flex_time_secs = r_i64(p)?;
        let sync_run_time_secs = r_i64(p)?;
        let is_periodic = r_bool(p)?;
        let disallow_metered = r_bool(p)?;
        let is_authority = r_bool(p)?;
        let is_expedited = r_bool(p)?;
        let is_scheduled_as_expedited_job = r_bool(p)?;
        let account_to_sync =
            match r_class(p, ACCOUNT, "android.content.SyncRequest.mAccountToSync")? {
                None => None,
                Some(()) => Some(Account::read(p)?),
            };
        Ok(Self {
            extras,
            sync_flex_time_secs,
            sync_run_time_secs,
            is_periodic,
            disallow_metered,
            is_authority,
            is_expedited,
            is_scheduled_as_expedited_job,
            account_to_sync,
            authority: r_str16(p)?,
        })
    }
}

crate::codec!(SyncRequest);
