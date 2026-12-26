// SPDX-License-Identifier: AGPL-3.0-or-later
//! The see-through frame (atl-services-types installer_output): the activities whose theme leaves the activity below them visible, the initial ActivityRecord.mOccludesParent (ActivityRecord.java:1892-1904).
//! AOSP's system_server reads the window style at each start (AttributeCache); here the installer does, the one process with `Resources` over the package's APKs.

use std::collections::BTreeMap;
use std::io::Write as _;

use anyhow::Result;
use atl_services_types::installer_output::{Kind, write_frame};

use super::Parsed;
use super::launcher::{ParcelWriter, Res, apks};
use crate::ffi::{JObject, JValue, Vm};

/// android.R.style.Theme and Theme_Holo, android.R.attr.windowIsFloating, windowIsTranslucent and windowShowWallpaper (core/res/res/values/public-final.xml; a public id never changes).
const THEME: i32 = 0x0103_0005;
const THEME_HOLO: i32 = 0x0103_006b;
const WINDOW_IS_FLOATING: i32 = 0x0101_0057;
const WINDOW_IS_TRANSLUCENT: i32 = 0x0101_0058;
const WINDOW_SHOW_WALLPAPER: i32 = 0x0101_0292;
/// Build.VERSION_CODES.HONEYCOMB
const HONEYCOMB: i32 = 11;

impl Parsed {
    /// Appends the see-through frame to `out`; none when every activity occludes its parent. A theme that does not resolve occludes, as AOSP's record without a style does (:1910).
    pub(crate) fn see_through_frame(&self, vm: &Vm, out: &mut Vec<u8>) -> Result<()> {
        vm.frame(|| {
            let pi = vm.find_class(c"android/content/pm/PackageInfo")?;
            let list = vm.object_field(
                self.info,
                vm.field(pi, c"activities", c"[Landroid/content/pm/ActivityInfo;")?,
            )?;
            if list.is_null() {
                return Ok(());
            }
            let ai = vm.find_class(c"android/content/pm/ActivityInfo")?;
            let name = vm.field(ai, c"name", c"Ljava/lang/String;")?;
            let theme_of = vm.method(ai, c"getThemeResource", c"()I", false)?;
            let (app, apks) = apks(vm, self.info)?;
            let application = vm.find_class(c"android/content/pm/ApplicationInfo")?;
            let target = vm.int_field(app, vm.field(application, c"targetSdkVersion", c"I")?)?;
            let default = if target < HONEYCOMB {
                THEME
            } else {
                THEME_HOLO
            };
            let res = Res::of(vm, &apks)?;
            let mut occludes: BTreeMap<i32, bool> = BTreeMap::new();
            let mut names = Vec::new();
            for i in 0..vm.array_len(list)? {
                let class = vm.frame(|| {
                    let info = vm.array_get(list, i)?;
                    let theme = match vm.call_int(info, theme_of, &[], "getThemeResource")? {
                        0 => default,
                        theme => theme,
                    };
                    let occludes = *occludes.entry(theme).or_insert_with(|| {
                        occludes_parent(vm, &res, theme).unwrap_or_else(|e| {
                            let _ = writeln!(
                                std::io::stderr(),
                                "activity theme {theme:#010x}: {e:#}; taken as opaque"
                            );
                            true
                        })
                    });
                    if occludes {
                        return Ok(None);
                    }
                    vm.string(vm.object_field(info, name)?)
                })?;
                names.extend(class);
            }
            if names.is_empty() {
                return Ok(());
            }
            let parcel = ParcelWriter::of(vm)?;
            let p = parcel.obtain(vm)?;
            parcel.int(vm, p, i32::try_from(names.len())?)?;
            for name in &names {
                parcel.string(vm, p, vm.new_string(name)?)?;
            }
            write_frame(out, Kind::SeeThroughActivities, &parcel.finish(vm, p)?)?;
            Ok(())
        })
    }
}

/// `!(windowIsTranslucent || windowIsFloating) || windowShowWallpaper` of the style `theme`.
fn occludes_parent(vm: &Vm, res: &Res, theme: i32) -> Result<bool> {
    vm.frame(|| {
        let resources = vm.find_class(c"android/content/res/Resources")?;
        let class = vm.find_class(c"android/content/res/Resources$Theme")?;
        let new_theme = vm.method(
            resources,
            c"newTheme",
            c"()Landroid/content/res/Resources$Theme;",
            false,
        )?;
        let apply = vm.method(class, c"applyStyle", c"(IZ)V", false)?;
        let resolve = vm.method(
            class,
            c"resolveAttribute",
            c"(ILandroid/util/TypedValue;Z)Z",
            false,
        )?;
        let value_class = vm.find_class(c"android/util/TypedValue")?;
        let init = vm.method(value_class, c"<init>", c"()V", false)?;
        let data = vm.field(value_class, c"data", c"I")?;
        let style = vm.call_object(res.res, new_theme, &[], "Resources.newTheme")?;
        vm.call_void_with(
            style,
            apply,
            &[JValue { i: theme }, JValue { z: 1 }],
            "Theme.applyStyle",
        )?;
        let value: JObject = vm.new_object(value_class, init, &[], "new TypedValue")?;
        // TypedArray.getBoolean(attr, false): unset is false, else data != 0
        let set = |attr| -> Result<bool> {
            let args = [JValue { i: attr }, JValue { l: value }, JValue { z: 1 }];
            Ok(
                vm.call_bool_with(style, resolve, &args, "Theme.resolveAttribute")?
                    && vm.int_field(value, data)? != 0,
            )
        };
        Ok(!(set(WINDOW_IS_TRANSLUCENT)? || set(WINDOW_IS_FLOATING)?)
            || set(WINDOW_SHOW_WALLPAPER)?)
    })
}
