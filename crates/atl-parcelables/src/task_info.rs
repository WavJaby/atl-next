// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared payload of ActivityManager.RunningTaskInfo and RecentTaskInfo (TaskInfo.java:543,599).

use binder::{SpIBinder, StatusCode};

use crate::codecs::android::app::ActivityManager_TaskDescription::ActivityManager_TaskDescription;
use crate::codecs::android::content::Intent::Intent;
use crate::codecs::android::content::pm::ActivityInfo::ActivityInfo;
use crate::codecs::android::content::res::Configuration::Configuration;
use crate::parcel::*;
use crate::parts::*;

const UNSET: i32 = -1; // TaskInfo.PROPERTY_VALUE_UNSET

#[derive(Debug, Clone, Default)]
pub struct TaskInfo {
    pub user_id: i32,
    pub task_id: i32,
    pub effective_uid: i32,
    pub display_id: i32,
    pub is_running: bool,
    pub base_intent: Option<Intent>,
    pub base_activity: Option<ComponentName>,
    pub top_activity: Option<ComponentName>,
    pub original_activity: Option<ComponentName>,
    pub real_activity: Option<ComponentName>,
    pub num_activities: i32,
    pub last_active_time: i64,
    pub task_description: Option<ActivityManager_TaskDescription>,
    pub supports_multi_window: bool,
    pub resize_mode: i32,
    pub configuration: Configuration,
    pub token: Option<SpIBinder>,
    pub top_activity_type: i32,
    pub display_cutout_insets: Option<Rect>,
    pub top_activity_info: Option<ActivityInfo>,
    pub is_resizeable: bool,
    pub min_width: i32,
    pub min_height: i32,
    pub default_min_size: i32,
    pub is_focused: bool,
    pub is_visible: bool,
    pub is_visible_requested: bool,
    pub display_area_feature_id: i32,
    pub last_non_fullscreen_bounds: Option<Rect>,
    pub requested_visible_types: i32,
    pub top_activity_main_window_frame: Option<Rect>,
}

fn absent(p: &In<'_>) -> Result<()> {
    if r_present(p)? {
        return Err(StatusCode::BAD_VALUE);
    }
    Ok(())
}

// AppCompatTaskInfo.java:429 and CameraCompatTaskInfo.java:135. The desktop task has no letterbox or camera compatibility override.
fn write_app_compat(p: &mut In<'_>) -> Result<()> {
    w_present(p, true)?;
    w_i32(p, 0)?; // top activity flags
    for _ in 0..4 {
        w_i32(p, UNSET)?; // letterbox positions and dimensions
    }
    w_typed(p, &Some(Rect::default()))?; // top activity app bounds
    w_present(p, false)?; // top activity letterbox bounds
    w_present(p, true)?; // CameraCompatTaskInfo
    w_i32(p, 0) // freeform camera compat mode
}

fn read_app_compat(p: &In<'_>) -> Result<()> {
    if r_present(p)? {
        for _ in 0..5 {
            r_i32(p)?;
        }
        r_typed::<Rect>(p)?;
        r_typed::<Rect>(p)?;
        if r_present(p)? {
            r_i32(p)?;
        }
    }
    Ok(())
}

impl Part for TaskInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.user_id)?;
        w_i32(p, self.task_id)?;
        w_i32(p, self.effective_uid)?;
        w_i32(p, self.display_id)?;
        w_bool(p, self.is_running)?;
        w_typed(p, &self.base_intent)?;
        w_component(p, &self.base_activity)?;
        w_component(p, &self.top_activity)?;
        w_component(p, &self.original_activity)?;
        w_component(p, &self.real_activity)?;
        w_i32(p, self.num_activities)?;
        w_i64(p, self.last_active_time)?;
        w_typed(p, &self.task_description)?;
        w_bool(p, self.supports_multi_window)?;
        w_i32(p, self.resize_mode)?;
        self.configuration.write(p)?;
        w_binder(p, &self.token)?;
        w_i32(p, self.top_activity_type)?;
        w_present(p, false)?; // pictureInPictureParams
        w_bool(p, false)?; // shouldDockBigOverlays
        w_i32(p, UNSET)?; // launchIntoPipHostTaskId
        w_i32(p, UNSET)?; // lastParentTaskIdBeforePip
        w_typed(p, &self.display_cutout_insets)?;
        w_typed(p, &self.top_activity_info)?;
        w_bool(p, self.is_resizeable)?;
        w_i32(p, self.min_width)?;
        w_i32(p, self.min_height)?;
        w_i32(p, self.default_min_size)?;
        w_i32(p, 0)?; // launchCookies
        w_present(p, false)?; // positionInParent
        w_i32(p, UNSET)?; // parentTaskId
        w_bool(p, self.is_focused)?;
        w_bool(p, self.is_visible)?;
        w_bool(p, self.is_visible_requested)?;
        w_bool(p, false)?; // isTopActivityNoDisplay
        w_bool(p, false)?; // isSleeping
        w_present(p, false)?; // topActivityLocusId
        w_i32(p, self.display_area_feature_id)?;
        w_bool(p, false)?; // isTopActivityTransparent
        w_bool(p, false)?; // isActivityStackTransparent
        w_typed(p, &self.last_non_fullscreen_bounds)?;
        w_present(p, false)?; // capturedLink
        w_i64(p, 0)?; // capturedLinkTimestamp
        w_i32(p, self.requested_visible_types)?;
        w_i64(p, 0)?; // topActivityRequestOpenInBrowserEducationTimestamp
        write_app_compat(p)?;
        w_typed(p, &self.top_activity_main_window_frame)?;
        Ok(())
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let user_id = r_i32(p)?;
        let task_id = r_i32(p)?;
        let effective_uid = r_i32(p)?;
        let display_id = r_i32(p)?;
        let is_running = r_bool(p)?;
        let base_intent = r_typed(p)?;
        let base_activity = r_component(p)?;
        let top_activity = r_component(p)?;
        let original_activity = r_component(p)?;
        let real_activity = r_component(p)?;
        let num_activities = r_i32(p)?;
        let last_active_time = r_i64(p)?;
        let task_description = r_typed(p)?;
        let supports_multi_window = r_bool(p)?;
        let resize_mode = r_i32(p)?;
        let configuration = Configuration::read(p)?;
        let token = r_binder(p)?;
        let top_activity_type = r_i32(p)?;
        absent(p)?; // pictureInPictureParams
        r_bool(p)?; // shouldDockBigOverlays
        r_i32(p)?; // launchIntoPipHostTaskId
        r_i32(p)?; // lastParentTaskIdBeforePip
        let display_cutout_insets = r_typed(p)?;
        let top_activity_info = r_typed(p)?;
        let is_resizeable = r_bool(p)?;
        let min_width = r_i32(p)?;
        let min_height = r_i32(p)?;
        let default_min_size = r_i32(p)?;
        if r_i32(p)? != 0 {
            return Err(StatusCode::BAD_VALUE);
        }
        absent(p)?; // positionInParent
        r_i32(p)?; // parentTaskId
        let is_focused = r_bool(p)?;
        let is_visible = r_bool(p)?;
        let is_visible_requested = r_bool(p)?;
        r_bool(p)?; // isTopActivityNoDisplay
        r_bool(p)?; // isSleeping
        absent(p)?; // topActivityLocusId
        let display_area_feature_id = r_i32(p)?;
        r_bool(p)?; // isTopActivityTransparent
        r_bool(p)?; // isActivityStackTransparent
        let last_non_fullscreen_bounds = r_typed(p)?;
        absent(p)?; // capturedLink
        r_i64(p)?; // capturedLinkTimestamp
        let requested_visible_types = r_i32(p)?;
        r_i64(p)?; // topActivityRequestOpenInBrowserEducationTimestamp
        read_app_compat(p)?;
        let top_activity_main_window_frame = r_typed(p)?;
        Ok(Self {
            user_id,
            task_id,
            effective_uid,
            display_id,
            is_running,
            base_intent,
            base_activity,
            top_activity,
            original_activity,
            real_activity,
            num_activities,
            last_active_time,
            task_description,
            supports_multi_window,
            resize_mode,
            configuration,
            token,
            top_activity_type,
            display_cutout_insets,
            top_activity_info,
            is_resizeable,
            min_width,
            min_height,
            default_min_size,
            is_focused,
            is_visible,
            is_visible_requested,
            display_area_feature_id,
            last_non_fullscreen_bounds,
            requested_visible_types,
            top_activity_main_window_frame,
        })
    }
}
