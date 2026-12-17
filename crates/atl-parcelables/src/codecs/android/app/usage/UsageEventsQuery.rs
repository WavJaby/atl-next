// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.usage.UsageEventsQuery (UsageEventsQuery.java writeToParcel / UsageEventsQuery(Parcel)): IUsageStatsManager.queryEventsWithFilter's argument.
//! Wire: begin, end; the event type count, then writeIntArray of them; the user id; the package count, then writeStringArray of the names.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageEventsQuery {
    pub begin_time: i64,
    pub end_time: i64,
    /// empty = every type
    pub event_types: Vec<i32>,
    /// UserHandle.USER_NULL (-10000) = the caller's
    pub user_id: i32,
    /// empty = every package
    pub package_names: Vec<Option<String>>,
}

impl Part for UsageEventsQuery {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i64(p, self.begin_time)?;
        w_i64(p, self.end_time)?;
        w_i32(p, len_i32(self.event_types.len())?)?;
        w_i32_array(p, &Some(self.event_types.clone()))?;
        w_i32(p, self.user_id)?;
        w_i32(p, len_i32(self.package_names.len())?)?;
        w_str16_array(p, &Some(self.package_names.clone()))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let refused = || crate::refuse("android.app.usage.UsageEventsQuery (array length)");
        let begin_time = r_i64(p)?;
        let end_time = r_i64(p)?;
        let types = r_i32(p)?;
        let event_types = r_i32_array(p)?.ok_or_else(refused)?;
        let user_id = r_i32(p)?;
        let names = r_i32(p)?;
        let package_names = r_str16_array(p)?.ok_or_else(refused)?;
        if len_i32(event_types.len())? != types || len_i32(package_names.len())? != names {
            return Err(refused());
        }
        Ok(UsageEventsQuery {
            begin_time,
            end_time,
            event_types,
            user_id,
            package_names,
        })
    }
}

crate::codec!(UsageEventsQuery);
