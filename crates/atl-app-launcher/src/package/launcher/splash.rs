// SPDX-License-Identifier: AGPL-3.0-or-later
//! The launch activity's starting window, resolved from its theme by Android Resources in the installer: background colour and the icon as one picture (its icon background and mask applied). The decisions are `rules`.

use std::io::Write as _;

use anyhow::Result;

use super::{Activity, DEFAULT_ICON, ParcelWriter, Raster, icon_drawable};
use crate::ffi::{JObject, JValue, Vm};

mod rules;

use rules::{Colors, ICON_DP, LARGE_ICON_DP};

/// android.R.attr ids (framework-res public-final.xml), ascending as obtainStyledAttributes needs; an attribute's index here is its TypedArray index.
const ATTRS: [i32; 7] = [
    0x0101_0054, // windowBackground
    0x0101_0057, // windowIsFloating
    0x0101_0058, // windowIsTranslucent
    0x0101_0222, // windowDisablePreview
    0x0101_062c, // windowSplashScreenBackground
    0x0101_062d, // windowSplashScreenAnimatedIcon
    0x0101_0630, // windowSplashScreenIconBackgroundColor
];
const BACKGROUND: i32 = 0;
const FLOATING: i32 = 1;
const TRANSLUCENT: i32 = 2;
const DISABLE_PREVIEW: i32 = 3;
const SPLASH_BACKGROUND: i32 = 4;
const SPLASH_ICON: i32 = 5;
const ICON_BACKGROUND: i32 = 6;
/// Shell's splash_window_background_default (splash_screen_bg_light).
const SYSTEM_BACKGROUND: i32 = -1;
/// Pixels per dp of the picture: exact at window scale 2, sampled down below; its PNG fits in TASK_INFO's Binder reply.
const RASTER_SCALE: i32 = 2;
/// DrawableColorTester: the largest side it samples, and its quantizer's colour count.
const SAMPLE_PX: i32 = 40;
const MAX_COLORS: i32 = 5;

const DRAWABLE: &std::ffi::CStr = c"android/graphics/drawable/Drawable";
const ADAPTIVE: &std::ffi::CStr = c"android/graphics/drawable/AdaptiveIconDrawable";

struct Resolved {
    disable_preview: bool,
    background: i32,
    icon_dp: i32,
    png: JObject,
}

/// The theme's `ATTRS` values.
struct Attrs<'a> {
    vm: &'a Vm,
    array: JObject,
}

impl Attrs<'_> {
    fn flag(&self, index: i32) -> Result<bool> {
        let class = self.vm.find_class(c"android/content/res/TypedArray")?;
        let get = self.vm.method(class, c"getBoolean", c"(IZ)Z", false)?;
        self.vm.call_bool_with(
            self.array,
            get,
            &[JValue { i: index }, JValue { z: 0 }],
            "TypedArray.getBoolean",
        )
    }

    /// A colour, 0 (transparent) when unset or not a colour (safeReturnAttrDefault).
    fn color(&self, index: i32) -> Result<i32> {
        let class = self.vm.find_class(c"android/content/res/TypedArray")?;
        let get = self.vm.method(class, c"getColor", c"(II)I", false)?;
        Ok(self
            .vm
            .call_int(
                self.array,
                get,
                &[JValue { i: index }, JValue { i: 0 }],
                "TypedArray.getColor",
            )
            .unwrap_or(0))
    }

    /// A drawable, null when unset or broken (safeReturnAttrDefault).
    fn drawable(&self, index: i32) -> Result<JObject> {
        let class = self.vm.find_class(c"android/content/res/TypedArray")?;
        let get = self.vm.method(
            class,
            c"getDrawable",
            c"(I)Landroid/graphics/drawable/Drawable;",
            false,
        )?;
        Ok(self
            .vm
            .call_object(
                self.array,
                get,
                &[JValue { i: index }],
                "TypedArray.getDrawable",
            )
            .unwrap_or(core::ptr::null_mut()))
    }

    /// The drawable of a resource; null for a literal in the theme, which has no id (SplashscreenContentDrawer reads the id only).
    fn resource_drawable(&self, index: i32) -> Result<JObject> {
        let class = self.vm.find_class(c"android/content/res/TypedArray")?;
        let get = self.vm.method(class, c"getResourceId", c"(II)I", false)?;
        match self.vm.call_int(
            self.array,
            get,
            &[JValue { i: index }, JValue { i: 0 }],
            "TypedArray.getResourceId",
        )? {
            0 => Ok(core::ptr::null_mut()),
            _ => self.drawable(index),
        }
    }
}

fn attrs<'a>(vm: &'a Vm, res: JObject, style: i32) -> Result<Attrs<'a>> {
    let resources = vm.find_class(c"android/content/res/Resources")?;
    let new_theme = vm.method(
        resources,
        c"newTheme",
        c"()Landroid/content/res/Resources$Theme;",
        false,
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
    let obtain = vm.method(
        class,
        c"obtainStyledAttributes",
        c"([I)Landroid/content/res/TypedArray;",
        false,
    )?;
    let ids = vm.new_ints(&ATTRS)?;
    let array = vm.call_object(
        theme,
        obtain,
        &[JValue { l: ids }],
        "Theme.obtainStyledAttributes",
    )?;
    Ok(Attrs { vm, array })
}

fn resolve(vm: &Vm, res: JObject, activity: &Activity) -> Result<Option<Resolved>> {
    if activity.theme == 0 {
        return Ok(None);
    }
    let attrs = attrs(vm, res, activity.theme)?;
    if !rules::eligible(
        activity.theme,
        attrs.flag(TRANSLUCENT)?,
        attrs.flag(FLOATING)?,
    ) {
        return Ok(None);
    }
    let window = match attrs.color(SPLASH_BACKGROUND)? {
        0 => colors(vm, attrs.resource_drawable(BACKGROUND)?, true)?,
        argb => Colors::plain(argb),
    };
    let background = rules::background(&window, SYSTEM_BACKGROUND);
    let icon_background = attrs.color(ICON_BACKGROUND)?;
    let custom = attrs.drawable(SPLASH_ICON)?;
    let icon = if custom.is_null() {
        app_icon(vm, res, activity.icon_res, background, icon_background)
    } else {
        // no shape of its own behind the icon: it is drawn larger
        let shape = Some(icon_background).filter(|&c| c != 0 && c != background);
        let dp = if shape.is_some() {
            ICON_DP
        } else {
            LARGE_ICON_DP
        };
        custom_icon(vm, custom, shape, dp).map(|png| (dp, png))
    };
    let (icon_dp, png) = icon.unwrap_or_else(|e| {
        let _ = writeln!(std::io::stderr(), "splash icon: {e:#}; none shown");
        (ICON_DP, core::ptr::null_mut())
    });
    Ok(Some(Resolved {
        disable_preview: attrs.flag(DISABLE_PREVIEW)?,
        background,
        icon_dp,
        png,
    }))
}

/// SplashscreenIconDrawableFactory.makeIconDrawable: an adaptive icon whole, any other as an adaptive layer over `shape`.
fn custom_icon(vm: &Vm, icon: JObject, shape: Option<i32>, dp: i32) -> Result<JObject> {
    if vm.is_instance(icon, vm.find_class(ADAPTIVE)?) {
        whole(vm, icon, dp)
    } else {
        layer(vm, icon, shape, dp)
    }
}

fn app_icon(
    vm: &Vm,
    res: JObject,
    id: i32,
    window: i32,
    icon_background: i32,
) -> Result<(i32, JObject)> {
    let icon = match id {
        0 => icon_drawable(vm, res, DEFAULT_ICON)?,
        id => icon_drawable(vm, res, id).or_else(|e| {
            let _ = writeln!(
                std::io::stderr(),
                "splash app icon {id:#010x}: {e:#}; the default icon instead"
            );
            icon_drawable(vm, res, DEFAULT_ICON)
        })?,
    };
    let adaptive = vm.find_class(ADAPTIVE)?;
    if !vm.is_instance(icon, adaptive) {
        return Ok((ICON_DP, legacy(vm, icon)?));
    }
    let part = |name| -> Result<JObject> {
        let get = vm.method(
            adaptive,
            name,
            c"()Landroid/graphics/drawable/Drawable;",
            false,
        )?;
        vm.call_object(icon, get, &[], "AdaptiveIconDrawable layer")
    };
    let foreground = part(c"getForeground")?;
    let fg = colors(vm, foreground, true)?;
    let bg = colors(vm, part(c"getBackground")?, false)?;
    if !foreground.is_null() && rules::foreground_alone(window, icon_background, &fg, &bg) {
        let dp = rules::foreground_dp(&fg);
        return Ok((dp, layer(vm, foreground, None, dp)?));
    }
    Ok((ICON_DP, whole(vm, icon, ICON_DP)?))
}

fn whole(vm: &Vm, icon: JObject, dp: i32) -> Result<JObject> {
    let px = dp * RASTER_SCALE;
    let raster = Raster::new(vm, px, px)?;
    raster.draw(icon, [0, 0, px, px])?;
    raster.png()
}

/// MaskBackgroundDrawable + AdaptiveForegroundDrawable: `icon` over `shape`, both cut to the device's icon mask, the icon as an adaptive layer (its box half as large again as what shows).
fn layer(vm: &Vm, icon: JObject, shape: Option<i32>, dp: i32) -> Result<JObject> {
    let px = dp * RASTER_SCALE;
    let raster = Raster::new(vm, px, px)?;
    let null = JValue {
        l: core::ptr::null_mut(),
    };
    let masked = adaptive(vm, null, null)?;
    raster.set_bounds(masked, [0, 0, px, px])?;
    let class = vm.find_class(ADAPTIVE)?;
    let mask = vm.method(class, c"getIconMask", c"()Landroid/graphics/Path;", false)?;
    let mask = vm.call_object(masked, mask, &[], "AdaptiveIconDrawable.getIconMask")?;
    let canvas = vm.find_class(c"android/graphics/Canvas")?;
    let clip = vm.method(canvas, c"clipPath", c"(Landroid/graphics/Path;)Z", false)?;
    vm.call_bool_with(
        raster.canvas,
        clip,
        &[JValue { l: mask }],
        "Canvas.clipPath",
    )?;
    if let Some(argb) = shape {
        let fill = vm.method(canvas, c"drawColor", c"(I)V", false)?;
        vm.call_void_with(
            raster.canvas,
            fill,
            &[JValue { i: argb }],
            "Canvas.drawColor",
        )?;
    }
    let extra = px / 4;
    raster.draw(icon, [-extra, -extra, px + extra, px + extra])?;
    raster.png()
}

/// BaseIconFactory.createScaledBitmap of an icon that is not adaptive: normalized on a white adaptive icon.
fn legacy(vm: &Vm, icon: JObject) -> Result<JObject> {
    let px = ICON_DP * RASTER_SCALE;
    let (w, h) = intrinsic(vm, icon)?;
    // sampled at its own size, at most twice the picture's, its aspect kept
    let max = px * 2;
    let (sw, sh) = match (w, h) {
        (w, h) if w <= 0 || h <= 0 => (max, max),
        (w, h) if w > max || h > max => (max * w / w.max(h), max * h / w.max(h)),
        size => size,
    };
    let (sw, sh) = (sw.max(1), sh.max(1));
    let sample = Raster::new(vm, sw, sh)?;
    sample.draw(icon, [0, 0, sw, sh])?;
    let (x, y) = rules::legacy_insets(&sample.pixels()?, sw as usize, (w, h));
    let inset_class = vm.find_class(c"android/graphics/drawable/InsetDrawable")?;
    let init = vm.method(
        inset_class,
        c"<init>",
        c"(Landroid/graphics/drawable/Drawable;FFFF)V",
        false,
    )?;
    let [x, y] = [JValue { f: x }, JValue { f: y }];
    let inset = vm.new_object(
        inset_class,
        init,
        &[JValue { l: icon }, x, y, x, y],
        "new InsetDrawable",
    )?;
    let color = vm.find_class(c"android/graphics/drawable/ColorDrawable")?;
    let init = vm.method(color, c"<init>", c"(I)V", false)?;
    let white = vm.new_object(color, init, &[JValue { i: -1 }], "new ColorDrawable")?;
    let wrapped = adaptive(vm, JValue { l: white }, JValue { l: inset })?;
    let raster = Raster::new(vm, px, px)?;
    let margin = rules::legacy_margin(px);
    // AdaptiveIconDrawable lays its layers out for a box at the origin: moved by the canvas
    let canvas = vm.find_class(c"android/graphics/Canvas")?;
    let translate = vm.method(canvas, c"translate", c"(FF)V", false)?;
    let by = JValue { f: margin as f32 };
    vm.call_void_with(raster.canvas, translate, &[by, by], "Canvas.translate")?;
    raster.draw(wrapped, [0, 0, px - 2 * margin, px - 2 * margin])?;
    raster.png()
}

fn adaptive(vm: &Vm, background: JValue, foreground: JValue) -> Result<JObject> {
    let class = vm.find_class(ADAPTIVE)?;
    let init = vm.method(
        class,
        c"<init>",
        c"(Landroid/graphics/drawable/Drawable;Landroid/graphics/drawable/Drawable;)V",
        false,
    )?;
    vm.new_object(
        class,
        init,
        &[background, foreground],
        "new AdaptiveIconDrawable",
    )
}

fn intrinsic(vm: &Vm, drawable: JObject) -> Result<(i32, i32)> {
    let class = vm.find_class(DRAWABLE)?;
    let side = |name| {
        vm.call_int(
            drawable,
            vm.method(class, name, c"()I", false)?,
            &[],
            "Drawable intrinsic size",
        )
    };
    Ok((side(c"getIntrinsicWidth")?, side(c"getIntrinsicHeight")?))
}

/// DrawableColorTester: a plain colour as it is; any other drawable (the bottom layer of a LayerDrawable) sampled and quantized, its opaque pixels alone with `opaque_only`. Null: the system background.
fn colors(vm: &Vm, drawable: JObject, opaque_only: bool) -> Result<Colors> {
    let layers = vm.find_class(c"android/graphics/drawable/LayerDrawable")?;
    let mut drawable = drawable;
    if vm.is_instance(drawable, layers) {
        let count = vm.method(layers, c"getNumberOfLayers", c"()I", false)?;
        if vm.call_int(drawable, count, &[], "LayerDrawable.getNumberOfLayers")? > 0 {
            let get = vm.method(
                layers,
                c"getDrawable",
                c"(I)Landroid/graphics/drawable/Drawable;",
                false,
            )?;
            drawable = vm.call_object(
                drawable,
                get,
                &[JValue { i: 0 }],
                "LayerDrawable.getDrawable",
            )?;
        }
    }
    if drawable.is_null() {
        return Ok(Colors::plain(SYSTEM_BACKGROUND));
    }
    let color = vm.find_class(c"android/graphics/drawable/ColorDrawable")?;
    if vm.is_instance(drawable, color) {
        let get = vm.method(color, c"getColor", c"()I", false)?;
        return Ok(Colors::plain(vm.call_int(
            drawable,
            get,
            &[],
            "ColorDrawable.getColor",
        )?));
    }
    let (w, h) = match intrinsic(vm, drawable)? {
        (w, h) if w <= 0 || h <= 0 => (SAMPLE_PX, SAMPLE_PX),
        (w, h) => (w.min(SAMPLE_PX), h.min(SAMPLE_PX)),
    };
    let sample = Raster::new(vm, w, h)?;
    sample.draw(drawable, [0, 0, w, h])?;
    let all = sample.pixels()?;
    // Palette's default quantizer, or the one AlphaFilterQuantizer wraps; no opaque pixel: all are quantized, ratio 0
    let (class, pixels, ratio) = if opaque_only {
        let (kept, ratio) = rules::opaque(&all);
        let pixels = if kept.is_empty() { all } else { kept };
        (
            c"com/android/internal/graphics/palette/VariationalKMeansQuantizer",
            pixels,
            ratio,
        )
    } else {
        (
            c"com/android/internal/graphics/palette/ColorCutQuantizer",
            all,
            1.0,
        )
    };
    Ok(Colors {
        swatches: quantize(vm, class, &pixels)?,
        ratio,
    })
}

fn quantize(vm: &Vm, class: &std::ffi::CStr, pixels: &[i32]) -> Result<Vec<(i32, i32)>> {
    let class = vm.find_class(class)?;
    let init = vm.method(class, c"<init>", c"()V", false)?;
    let quantizer = vm.new_object(class, init, &[], "new Quantizer")?;
    let run = vm.method(class, c"quantize", c"([II)V", false)?;
    let array = vm.new_ints(pixels)?;
    vm.call_void_with(
        quantizer,
        run,
        &[JValue { l: array }, JValue { i: MAX_COLORS }],
        "Quantizer.quantize",
    )?;
    let get = vm.method(class, c"getQuantizedColors", c"()Ljava/util/List;", false)?;
    let list = vm.call_object(quantizer, get, &[], "Quantizer.getQuantizedColors")?;
    let list_class = vm.find_class(c"java/util/List")?;
    let size = vm.method(list_class, c"size", c"()I", false)?;
    let at = vm.method(list_class, c"get", c"(I)Ljava/lang/Object;", false)?;
    let swatch = vm.find_class(c"com/android/internal/graphics/palette/Palette$Swatch")?;
    let rgb = vm.method(swatch, c"getInt", c"()I", false)?;
    let population = vm.method(swatch, c"getPopulation", c"()I", false)?;
    (0..vm.call_int(list, size, &[], "List.size")?)
        .map(|i| {
            let s = vm.call_object(list, at, &[JValue { i }], "List.get")?;
            Ok((
                vm.call_int(s, rgb, &[], "Swatch.getInt")?,
                vm.call_int(s, population, &[], "Swatch.getPopulation")?,
            ))
        })
        .collect()
}

/// Appends the activity's starting window to its frame (atl-services-types installer_output). A theme that does not resolve costs its splash, never the install.
pub(super) fn write(
    vm: &Vm,
    res: JObject,
    activity: &Activity,
    parcel: &ParcelWriter,
    p: JObject,
) -> Result<()> {
    let splash = resolve(vm, res, activity).unwrap_or_else(|e| {
        let _ = writeln!(
            std::io::stderr(),
            "splash theme {:#010x}: {e:#}",
            activity.theme
        );
        None
    });
    parcel.boolean(vm, p, splash.is_some())?;
    if let Some(splash) = splash {
        parcel.boolean(vm, p, splash.disable_preview)?;
        parcel.int(vm, p, splash.background)?;
        parcel.int(vm, p, splash.icon_dp)?;
        parcel.byte_array(vm, p, splash.png)?;
    }
    Ok(())
}
