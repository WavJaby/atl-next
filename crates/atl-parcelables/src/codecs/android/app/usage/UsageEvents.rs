// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.usage.UsageEvents (UsageEvents.java writeUsageEventsToParcelWithParceledList; flag use_parceled_list): the reply of IUsageStatsManager.queryEvents*.
//! Wire: event count, read index 0, writeParcelable of a ParcelableUsageEventList (ParcelableUsageEventList.java writeToParcel): its class name, the count again, then int 1 and each event while
//! the parcel is below the IPC limit, else int 0 and a binder the reader asks for the rest (as ParceledListSlice).
//! An event: package, class, instance, task root package and class, type, time, the type's payload, flags. Types with a payload are not modelled: ATL reports activity events only.

use crate::codecs::android::content::pm::ParceledListSlice::{r_split_marker, write_split};
use crate::parcel::*;
use crate::parts::*;

const _: () = assert!(
    crate::aconfig::USE_PARCELED_LIST,
    "UsageEvents' blob form is not modelled"
);

const LIST_CLASS: &str = "android.app.usage.ParcelableUsageEventList";

/// The UsageEvents.Event types writeEventToParcel writes more fields for: CONFIGURATION_CHANGE, USER_INTERACTION, SHORTCUT_INVOCATION, CHOOSER_ACTION, STANDBY_BUCKET_CHANGED,
/// NOTIFICATION_INTERRUPTION, LOCUS_ID_SET.
const WITH_PAYLOAD: [i32; 7] = [5, 7, 8, 9, 11, 12, 30];

/// UsageEvents.Event, the fields of an event with no payload.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageEvent {
    pub package_name: Option<String>,
    pub class_name: Option<String>,
    pub instance_id: i32,
    pub task_root_package_name: Option<String>,
    pub task_root_class_name: Option<String>,
    pub event_type: i32,
    pub time_stamp: i64,
    pub flags: i32,
}

fn modelled(event_type: i32) -> Result<()> {
    if WITH_PAYLOAD.contains(&event_type) {
        return Err(crate::refuse(
            "android.app.usage.UsageEvents (event payload)",
        ));
    }
    Ok(())
}

impl Part for UsageEvent {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        modelled(self.event_type)?;
        w_str16(p, &self.package_name)?;
        w_str16(p, &self.class_name)?;
        w_i32(p, self.instance_id)?;
        w_str16(p, &self.task_root_package_name)?;
        w_str16(p, &self.task_root_class_name)?;
        w_i32(p, self.event_type)?;
        w_i64(p, self.time_stamp)?;
        w_i32(p, self.flags)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let package_name = r_str16(p)?;
        let class_name = r_str16(p)?;
        let instance_id = r_i32(p)?;
        let task_root_package_name = r_str16(p)?;
        let task_root_class_name = r_str16(p)?;
        let event_type = r_i32(p)?;
        modelled(event_type)?;
        Ok(UsageEvent {
            package_name,
            class_name,
            instance_id,
            task_root_package_name,
            task_root_class_name,
            event_type,
            time_stamp: r_i64(p)?,
            flags: r_i32(p)?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageEvents {
    pub events: Vec<UsageEvent>,
}

impl Part for UsageEvents {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let count = len_i32(self.events.len())?;
        w_i32(p, count)?;
        w_i32(p, 0)?;
        w_str16(p, &Some(LIST_CLASS.to_owned()))?;
        w_i32(p, count)?;
        let events = self.events.clone();
        write_split(
            p,
            events.len(),
            Box::new(move |p, i| events.get(i).map_or(Ok(()), |e| e.write(p))),
        )
    }

    /// The inline form only, as ParceledListSlice.
    fn read(p: &In<'_>) -> Result<Self> {
        let refused = || crate::refuse("android.app.usage.UsageEvents (form)");
        let count = r_i32(p)?;
        if r_i32(p)? != 0 || r_str16(p)?.as_deref() != Some(LIST_CLASS) || r_i32(p)? != count {
            return Err(refused());
        }
        let events = (0..count)
            .map(|_| {
                r_split_marker(p, "android.app.usage.UsageEvents (split list)")?;
                UsageEvent::read(p)
            })
            .collect::<Result<_>>()?;
        Ok(UsageEvents { events })
    }
}

crate::codec!(UsageEvents);
