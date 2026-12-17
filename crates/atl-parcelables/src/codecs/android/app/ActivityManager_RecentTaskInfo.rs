// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::parcel::*;
use crate::parts::Part;
use crate::task_info::TaskInfo;

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Default)]
pub struct ActivityManager_RecentTaskInfo {
    pub id: i32,
    pub persistent_id: i32,
    pub task: TaskInfo,
}

impl Part for ActivityManager_RecentTaskInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.id)?;
        w_i32(p, self.persistent_id)?;
        self.task.write(p)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Self {
            id: r_i32(p)?,
            persistent_id: r_i32(p)?,
            task: TaskInfo::read(p)?,
        })
    }
}

crate::codec!(ActivityManager_RecentTaskInfo);
