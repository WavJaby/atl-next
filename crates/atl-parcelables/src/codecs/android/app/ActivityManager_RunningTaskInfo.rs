// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::parcel::*;
use crate::parts::Part;
use crate::task_info::TaskInfo;

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Default)]
pub struct ActivityManager_RunningTaskInfo {
    pub id: i32,
    pub task: TaskInfo,
}

impl Part for ActivityManager_RunningTaskInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.id)?;
        self.task.write(p)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Self {
            id: r_i32(p)?,
            task: TaskInfo::read(p)?,
        })
    }
}

crate::codec!(ActivityManager_RunningTaskInfo);
