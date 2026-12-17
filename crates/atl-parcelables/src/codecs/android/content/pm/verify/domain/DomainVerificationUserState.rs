// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.verify.domain.DomainVerificationUserState (DomainVerificationUserState.java writeToParcel :304-316 / DomainVerificationUserState(Parcel) :324-355): a flag byte written as an int (0x8 = link handling allowed), the id (its UUID text String16), the package name, the UserHandle as a typed object, the host -> state map.

use crate::codecs::android::os::UserHandle::UserHandle;
use crate::parcel::*;
use crate::parts::*;

/// mLinkHandlingAllowed is the codegen flag 0x8.
const LINK_HANDLING_ALLOWED: i32 = 0x8;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainVerificationUserState {
    /// The UUID in its canonical text.
    pub identifier: String,
    pub package_name: String,
    pub user: UserHandle,
    pub link_handling_allowed: bool,
    /// host -> DomainVerificationUserState.DOMAIN_STATE_*.
    pub host_to_state: Vec<(String, i32)>,
}

impl Part for DomainVerificationUserState {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(
            p,
            if self.link_handling_allowed {
                LINK_HANDLING_ALLOWED
            } else {
                0
            },
        )?;
        w_str16(p, &Some(self.identifier.clone()))?;
        w_str16(p, &Some(self.package_name.clone()))?;
        w_typed(p, &Some(self.user.clone()))?;
        w_host_map(p, &self.host_to_state)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        const NULL: &str =
            "android.content.pm.verify.domain.DomainVerificationUserState (null field)";
        let flags = r_i32(p)?;
        Ok(DomainVerificationUserState {
            link_handling_allowed: flags & LINK_HANDLING_ALLOWED != 0,
            identifier: r_str16(p)?.ok_or_else(|| crate::refuse(NULL))?,
            package_name: r_str16(p)?.ok_or_else(|| crate::refuse(NULL))?,
            user: r_typed(p)?.ok_or_else(|| crate::refuse(NULL))?,
            host_to_state: r_host_map(p)?,
        })
    }
}

crate::codec!(DomainVerificationUserState);
