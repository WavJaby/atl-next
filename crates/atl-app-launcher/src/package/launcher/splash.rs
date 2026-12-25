// SPDX-License-Identifier: AGPL-3.0-or-later
//! The launch activity's window theme, resolved by Android Resources in the installer.

use std::io::Write as _;

use anyhow::Result;

use crate::ffi::{JMethod, JObject, JValue, Vm};

use super::{Activity, DEFAULT_ICON, Infos, ParcelWriter, drawable_png, png};

// android.R.attr, from framework-res's public-final.xml.
const WINDOW_BACKGROUND: i32 = 0x0101_0054;
const WINDOW_IS_FLOATING: i32 = 0x0101_0057;
const WINDOW_IS_TRANSLUCENT: i32 = 0x0101_0058;
const WINDOW_NO_DISPLAY: i32 = 0x0101_021e;
const WINDOW_DISABLE_PREVIEW: i32 = 0x0101_0222;
const SPLASH_BACKGROUND: i32 = 0x0101_062c;
const SPLASH_ICON: i32 = 0x0101_062d;
const SPLASH_ICON_BACKGROUND: i32 = 0x0101_0630;
// Shell's splash_screen_bg_light and framework-res's starting_surface_icon_size.
// SplashscreenContentDrawer sets the custom icon's size to 160dp * 1.2 when it has no separate background.
const DEFAULT_BACKGROUND: i32 = -1;
const ICON_DP: i32 = 160;
const ICON_WITHOUT_BACKGROUND_DP: i32 = 192;
// Rasterize at 2x mdpi. Encoded images from this fixed-size bitmap fit in TASK_INFO's Binder reply.
const ICON_RASTER_SCALE: i32 = 2;

struct Theme<'a> {
    vm: &'a Vm,
    theme: JObject,
    resolve: JMethod,
}

impl<'a> Theme<'a> {
    fn new(vm: &'a Vm, res: JObject, style: i32, target_sdk: i32) -> Result<Self> {
        let resources = vm.find_class(c"android/content/res/Resources")?;
        let new_theme = vm.method(
            resources,
            c"newTheme",
            c"()Landroid/content/res/Resources$Theme;",
            false,
        )?;
        let default = vm.method(resources, c"selectDefaultTheme", c"(II)I", true)?;
        let style = vm.call_static_int(
            resources,
            default,
            &[JValue { i: style }, JValue { i: target_sdk }],
            "Resources.selectDefaultTheme",
        )?;
        let theme = vm.call_object(res, new_theme, &[], "Resources.newTheme")?;
        let class = vm.find_class(c"android/content/res/Resources$Theme")?;
        let apply = vm.method(class, c"applyStyle", c"(IZ)V", false)?;
        vm.call_void_with(
            theme,
            apply,
            &[JValue { i: style }, JValue { z: 1 }],
            "Theme.applyStyle",
        )?;
        let resolve = vm.method(
            class,
            c"resolveAttribute",
            c"(ILandroid/util/TypedValue;Z)Z",
            false,
        )?;
        Ok(Self { vm, theme, resolve })
    }

    // TypedValue.type, data and resourceId after following references.
    fn attr(&self, attr: i32) -> Result<Option<(i32, i32, i32)>> {
        self.vm.frame(|| {
            let class = self.vm.find_class(c"android/util/TypedValue")?;
            let init = self.vm.method(class, c"<init>", c"()V", false)?;
            let value = self.vm.new_object(class, init, &[], "new TypedValue")?;
            if !self.vm.call_bool_with(
                self.theme,
                self.resolve,
                &[JValue { i: attr }, JValue { l: value }, JValue { z: 1 }],
                "Theme.resolveAttribute",
            )? {
                return Ok(None);
            }
            Ok(Some((
                self.vm
                    .int_field(value, self.vm.field(class, c"type", c"I")?)?,
                self.vm
                    .int_field(value, self.vm.field(class, c"data", c"I")?)?,
                self.vm
                    .int_field(value, self.vm.field(class, c"resourceId", c"I")?)?,
            )))
        })
    }

    fn color(&self, attr: i32) -> Result<Option<i32>> {
        // TypedValue.TYPE_FIRST_COLOR_INT .. TYPE_LAST_COLOR_INT.
        Ok(self
            .attr(attr)?
            .and_then(|(kind, data, _)| (28..=31).contains(&kind).then_some(data)))
    }

    fn drawable(&self, res: JObject, id: i32) -> Result<JObject> {
        let resources = self.vm.find_class(c"android/content/res/Resources")?;
        let get = self.vm.method(
            resources,
            c"getDrawable",
            c"(ILandroid/content/res/Resources$Theme;)Landroid/graphics/drawable/Drawable;",
            false,
        )?;
        self.vm.call_object(
            res,
            get,
            &[JValue { i: id }, JValue { l: self.theme }],
            "Resources.getDrawable",
        )
    }
}

struct Resolved {
    background: i32,
    icon_background: i32,
    icon_dp: i32,
    png: JObject,
}

fn resolve(vm: &Vm, res: JObject, info: &Infos, activity: &Activity) -> Result<Option<Resolved>> {
    let theme = Theme::new(vm, res, activity.theme, info.target_sdk)?;
    for attr in [
        WINDOW_NO_DISPLAY,
        WINDOW_DISABLE_PREVIEW,
        WINDOW_IS_TRANSLUCENT,
        WINDOW_IS_FLOATING,
    ] {
        if theme.attr(attr)?.is_some_and(|(_, data, _)| data != 0) {
            return Ok(None);
        }
    }

    let background = theme.color(SPLASH_BACKGROUND)?.filter(|&argb| argb != 0);
    let background = match background {
        Some(argb) => argb,
        None => theme
            .color(WINDOW_BACKGROUND)?
            .unwrap_or(DEFAULT_BACKGROUND),
    };
    // SplashscreenContentDrawer accepts a ColorDrawable when alpha / 255 is at least one half.
    let background = if background.to_be_bytes()[0] <= u8::MAX / 2 {
        DEFAULT_BACKGROUND
    } else {
        background
    };
    let icon_background = theme.color(SPLASH_ICON_BACKGROUND)?.unwrap_or(0);
    let (icon_dp, icon) = match theme.attr(SPLASH_ICON)? {
        Some((_, _, id)) if id != 0 => {
            let dp = if icon_background == 0 || icon_background == background {
                ICON_WITHOUT_BACKGROUND_DP
            } else {
                ICON_DP
            };
            let icon = theme
                .drawable(res, id)
                .and_then(|drawable| drawable_png(vm, drawable, dp * ICON_RASTER_SCALE));
            match icon {
                Ok(icon) => (dp, Ok(icon)),
                Err(e) => {
                    let _ = writeln!(std::io::stderr(), "splash drawable {id:#010x}: {e:#}");
                    (ICON_DP, app_icon(vm, res, activity.icon_res))
                }
            }
        }
        _ => (ICON_DP, app_icon(vm, res, activity.icon_res)),
    };
    let png = icon.unwrap_or_else(|e| {
        let _ = writeln!(std::io::stderr(), "splash app icon: {e:#}");
        core::ptr::null_mut()
    });
    Ok(Some(Resolved {
        background,
        icon_background,
        icon_dp,
        png,
    }))
}

fn app_icon(vm: &Vm, res: JObject, res_id: i32) -> Result<JObject> {
    let px = ICON_DP * ICON_RASTER_SCALE;
    if res_id != 0 {
        match png(vm, res, res_id, px) {
            Ok(icon) => return Ok(icon),
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "splash app icon {res_id:#010x}: {e:#}; using the default icon"
                );
            }
        }
    }
    png(vm, res, DEFAULT_ICON, px)
}

pub(super) fn write(
    vm: &Vm,
    res: JObject,
    info: &Infos,
    activity: &Activity,
    parcel: &ParcelWriter,
    p: JObject,
) -> Result<()> {
    let splash = resolve(vm, res, info, activity).unwrap_or_else(|e| {
        let _ = writeln!(
            std::io::stderr(),
            "splash theme {:#010x}: {e:#}",
            activity.theme
        );
        None
    });
    parcel.boolean(vm, p, splash.is_some())?;
    if let Some(splash) = splash {
        parcel.int(vm, p, splash.background)?;
        parcel.int(vm, p, splash.icon_background)?;
        parcel.int(vm, p, splash.icon_dp)?;
        parcel.byte_array(vm, p, splash.png)?;
    }
    Ok(())
}
