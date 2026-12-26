// SPDX-License-Identifier: AGPL-3.0-or-later
//! The launcher frames (atl-services-types installer_output): per MAIN/LAUNCHER candidate activity its label in every locale of the APKs and, with `--launcher-icons=<px>`, its icon as a PNG.
//! Disabled activities are candidates too: `setComponentEnabledSetting` can enable one later (icon aliases), and which candidates are launcher entries is the services' decision, not the installer's.
//! Both are what LauncherActivityInfo answers: ComponentInfo.loadLabel and LauncherActivityInfo.getIcon, over `Resources` on framework-res + the package's APKs (no PackageManager here to ask).

use std::io::Write as _;
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use atl_services_types::installer_output::{Kind, write_frame};

use super::Parsed;
use crate::ffi::{JClass, JMethod, JObject, JValue, Vm};

mod splash;

const MAIN: &str = "android.intent.action.MAIN";
const LAUNCHER: &str = "android.intent.category.LAUNCHER";
/// DisplayMetrics.DENSITY_XXXHIGH: the largest launcher density, so a bitmap icon is scaled down rather than up.
const ICON_DENSITY: i32 = 640;
/// android.R.drawable.sym_def_app_icon (core/res/res/values/public-final.xml; a public id never changes): PackageManager.getDefaultActivityIcon.
const DEFAULT_ICON: i32 = 0x0108_0093;
/// The default configuration's locale: no language matches no qualified resource, so `values/` answers (an unset locale would be the VM's en-US).
const NO_LOCALE: &str = "und";

impl Parsed {
    /// Appends the launcher frames to `out`; `icon_px` = the icon edge, None = no icon frame. Returns the time spent drawing icons.
    pub(crate) fn launcher_frames(
        &self,
        vm: &Vm,
        icon_px: Option<NonZeroU16>,
        out: &mut Vec<u8>,
    ) -> Result<Duration> {
        let mut drawing = Duration::ZERO;
        vm.frame(|| {
            let names = self.launcher_names(vm)?;
            if names.is_empty() {
                return Ok(());
            }
            let info = Infos::of(vm, self.info, &names)?;
            let res = Res::of(vm, &apks(vm, self.info)?.1)?;
            res.labels(vm, &info, out)?;
            if let Some(px) = icon_px {
                let start = Instant::now();
                res.icons(vm, &info, px, out)?;
                drawing = start.elapsed();
            }
            Ok(())
        })?;
        Ok(drawing)
    }

    /// Class names of the activities with a MAIN + LAUNCHER intent filter, activity-aliases included.
    fn launcher_names(&self, vm: &Vm) -> Result<Vec<String>> {
        let list_class = vm.find_class(c"java/util/List")?;
        let size = vm.method(list_class, c"size", c"()I", false)?;
        let get_at = vm.method(list_class, c"get", c"(I)Ljava/lang/Object;", false)?;
        let android_package = vm.find_class(c"com/android/server/pm/pkg/AndroidPackage")?;
        let get = vm.method(
            android_package,
            c"getActivities",
            c"()Ljava/util/List;",
            false,
        )?;
        let component = vm.find_class(c"com/android/internal/pm/pkg/component/ParsedComponent")?;
        let get_name = vm.method(component, c"getName", c"()Ljava/lang/String;", false)?;
        let get_intents = vm.method(component, c"getIntents", c"()Ljava/util/List;", false)?;
        let parsed_intent =
            vm.find_class(c"com/android/internal/pm/pkg/component/ParsedIntentInfo")?;
        let get_filter = vm.method(
            parsed_intent,
            c"getIntentFilter",
            c"()Landroid/content/IntentFilter;",
            false,
        )?;
        let filter = vm.find_class(c"android/content/IntentFilter")?;
        let has_action = vm.method(filter, c"hasAction", c"(Ljava/lang/String;)Z", false)?;
        let has_category = vm.method(filter, c"hasCategory", c"(Ljava/lang/String;)Z", false)?;
        let main = vm.new_string(MAIN)?;
        let launcher = vm.new_string(LAUNCHER)?;
        let activities = vm.call_object(self.pkg, get, &[], "AndroidPackage.getActivities")?;
        let mut names = Vec::new();
        for i in 0..vm.call_int(activities, size, &[], "List.size")? {
            vm.frame(|| {
                let activity = vm.call_object(activities, get_at, &[JValue { i }], "List.get")?;
                let intents = vm.call_object(activity, get_intents, &[], "getIntents")?;
                for i in 0..vm.call_int(intents, size, &[], "List.size")? {
                    let intent = vm.call_object(intents, get_at, &[JValue { i }], "List.get")?;
                    let f = vm.call_object(intent, get_filter, &[], "getIntentFilter")?;
                    if vm.call_bool_with(f, has_action, &[JValue { l: main }], "hasAction")?
                        && vm.call_bool_with(
                            f,
                            has_category,
                            &[JValue { l: launcher }],
                            "hasCategory",
                        )?
                    {
                        let name = vm.call_object(activity, get_name, &[], "getName")?;
                        names.extend(vm.string(name)?);
                        break;
                    }
                }
                Ok(())
            })?;
        }
        Ok(names)
    }
}

/// One candidate's ActivityInfo fields; object fields are local references of the caller's frame.
struct Activity {
    name: JObject,
    theme: i32,
    enabled: bool,
    non_localized: JObject,
    label_res: i32,
    /// ComponentInfo.getIconResource: the activity's (generate has applied a round icon), else the application's; 0 = neither
    icon_res: i32,
}

/// What the frames read from the generated PackageInfo.
struct Infos {
    activities: Vec<Activity>,
    app_non_localized: JObject,
    app_label_res: i32,
}

/// PackageInfo.applicationInfo, and the package's APK paths: the base and the splits (a density or language split holds icons and labels).
pub(super) fn apks(vm: &Vm, package_info: JObject) -> Result<(JObject, Vec<JObject>)> {
    let pi = vm.find_class(c"android/content/pm/PackageInfo")?;
    let app = vm.object_field(
        package_info,
        vm.field(
            pi,
            c"applicationInfo",
            c"Landroid/content/pm/ApplicationInfo;",
        )?,
    )?;
    let application = vm.find_class(c"android/content/pm/ApplicationInfo")?;
    let base = vm.object_field(
        app,
        vm.field(application, c"sourceDir", c"Ljava/lang/String;")?,
    )?;
    let splits = vm.object_field(
        app,
        vm.field(application, c"splitSourceDirs", c"[Ljava/lang/String;")?,
    )?;
    let mut apks = vec![base];
    if !splits.is_null() {
        for i in 0..vm.array_len(splits)? {
            apks.push(vm.array_get(splits, i)?);
        }
    }
    Ok((app, apks))
}

impl Infos {
    fn of(vm: &Vm, package_info: JObject, names: &[String]) -> Result<Infos> {
        let pi = vm.find_class(c"android/content/pm/PackageInfo")?;
        let app = vm.object_field(
            package_info,
            vm.field(
                pi,
                c"applicationInfo",
                c"Landroid/content/pm/ApplicationInfo;",
            )?,
        )?;
        let list = vm.object_field(
            package_info,
            vm.field(pi, c"activities", c"[Landroid/content/pm/ActivityInfo;")?,
        )?;
        ensure!(!list.is_null(), "PackageInfo without activities");
        let ai = vm.find_class(c"android/content/pm/ActivityInfo")?;
        let name = vm.field(ai, c"name", c"Ljava/lang/String;")?;
        let enabled = vm.field(ai, c"enabled", c"Z")?;
        let non_localized = vm.field(ai, c"nonLocalizedLabel", c"Ljava/lang/CharSequence;")?;
        let label_res = vm.field(ai, c"labelRes", c"I")?;
        let icon_res = vm.method(ai, c"getIconResource", c"()I", false)?;
        let theme_res = vm.method(ai, c"getThemeResource", c"()I", false)?;
        let mut activities = Vec::with_capacity(names.len());
        for i in 0..vm.array_len(list)? {
            let info = vm.array_get(list, i)?;
            let java_name = vm.object_field(info, name)?;
            let class = vm.string(java_name)?.unwrap_or_default();
            if !names.contains(&class) {
                continue;
            }
            activities.push(Activity {
                name: java_name,
                theme: vm.call_int(info, theme_res, &[], "ActivityInfo.getThemeResource")?,
                enabled: vm.bool_field(info, enabled)?,
                non_localized: vm.object_field(info, non_localized)?,
                label_res: vm.int_field(info, label_res)?,
                icon_res: vm.call_int(info, icon_res, &[], "ComponentInfo.getIconResource")?,
            });
        }
        let application = vm.find_class(c"android/content/pm/ApplicationInfo")?;
        Ok(Infos {
            activities,
            app_non_localized: vm.object_field(
                app,
                vm.field(
                    application,
                    c"nonLocalizedLabel",
                    c"Ljava/lang/CharSequence;",
                )?,
            )?,
            app_label_res: vm.int_field(app, vm.field(application, c"labelRes", c"I")?)?,
        })
    }
}

/// `Resources` over framework-res and the package's APKs, its locale switched per label pass.
pub(super) struct Res {
    assets: JObject,
    pub(super) res: JObject,
    metrics: JObject,
}

impl Res {
    pub(super) fn of(vm: &Vm, apks: &[JObject]) -> Result<Res> {
        // `new AssetManager()` carries the system assets (framework-res); the package's APKs are added to them
        let am = vm.find_class(c"android/content/res/AssetManager")?;
        let init = vm.method(am, c"<init>", c"()V", false)?;
        let assets = vm.new_object(am, init, &[], "new AssetManager")?;
        let add = vm.method(am, c"addAssetPath", c"(Ljava/lang/String;)I", false)?;
        for &apk in apks {
            let cookie = vm.call_int(
                assets,
                add,
                &[JValue { l: apk }],
                "AssetManager.addAssetPath",
            )?;
            ensure!(
                cookie != 0,
                "AssetManager.addAssetPath refused an APK of the package"
            );
        }
        let metrics_class = vm.find_class(c"android/util/DisplayMetrics")?;
        let init = vm.method(metrics_class, c"<init>", c"()V", false)?;
        let metrics = vm.new_object(metrics_class, init, &[], "new DisplayMetrics")?;
        let defaults = vm.method(metrics_class, c"setToDefaults", c"()V", false)?;
        vm.call_void(metrics, defaults, "DisplayMetrics.setToDefaults")?;
        let res_class = vm.find_class(c"android/content/res/Resources")?;
        let init = vm.method(
            res_class,
            c"<init>",
            c"(Landroid/content/res/AssetManager;Landroid/util/DisplayMetrics;Landroid/content/res/Configuration;)V",
            false,
        )?;
        let conf = configuration(vm, NO_LOCALE)?;
        let res = vm.new_object(
            res_class,
            init,
            &[
                JValue { l: assets },
                JValue { l: metrics },
                JValue { l: conf },
            ],
            "new Resources",
        )?;
        Ok(Res {
            assets,
            res,
            metrics,
        })
    }

    fn set_locale(&self, vm: &Vm, tag: &str) -> Result<()> {
        let conf = configuration(vm, tag)?;
        let class = vm.find_class(c"android/content/res/Resources")?;
        let update = vm.method(
            class,
            c"updateConfiguration",
            c"(Landroid/content/res/Configuration;Landroid/util/DisplayMetrics;)V",
            false,
        )?;
        vm.call_void_with(
            self.res,
            update,
            &[JValue { l: conf }, JValue { l: self.metrics }],
            "Resources.updateConfiguration",
        )
    }

    /// One LauncherActivity frame per activity. One pass over the locales, one open parcel per activity: switching the locale costs far more than a lookup.
    fn labels(&self, vm: &Vm, info: &Infos, out: &mut Vec<u8>) -> Result<()> {
        let am = vm.find_class(c"android/content/res/AssetManager")?;
        let get = vm.method(am, c"getNonSystemLocales", c"()[Ljava/lang/String;", false)?;
        let locales = vm.call_object(self.assets, get, &[], "AssetManager.getNonSystemLocales")?;
        // (the frame's tag, the locale looked up): the default configuration first, its tag empty
        let mut tags = vec![(String::new(), NO_LOCALE.to_owned())];
        if !locales.is_null() {
            for i in 0..vm.array_len(locales)? {
                let tag = vm.frame(|| vm.string(vm.array_get(locales, i)?))?;
                tags.extend(tag.filter(|t| !t.is_empty()).map(|t| (t.clone(), t)));
            }
        }
        let count = i32::try_from(tags.len())?;
        let parcel = ParcelWriter::of(vm)?;
        let mut parcels = Vec::with_capacity(info.activities.len());
        for activity in &info.activities {
            let p = parcel.obtain(vm)?;
            parcel.string(vm, p, activity.name)?;
            parcel.boolean(vm, p, activity.enabled)?;
            parcel.int(vm, p, count)?;
            parcels.push(p);
        }
        let text = Text::of(vm, self.res)?;
        for (tag, locale) in &tags {
            vm.frame(|| {
                self.set_locale(vm, locale)?;
                let java_tag = vm.new_string(tag)?;
                for (activity, &p) in info.activities.iter().zip(&parcels) {
                    // ComponentInfo.loadUnsafeLabel: own literal, own resource, application's literal, application's resource, class name
                    let label = match text.literal(vm, activity.non_localized)? {
                        Some(l) => l,
                        None => match text.resource(vm, activity.label_res) {
                            Some(l) => l,
                            None => match text.literal(vm, info.app_non_localized)? {
                                Some(l) => l,
                                None => text
                                    .resource(vm, info.app_label_res)
                                    .unwrap_or(activity.name),
                            },
                        },
                    };
                    parcel.string(vm, p, java_tag)?;
                    parcel.string(vm, p, label)?;
                }
                Ok(())
            })?;
        }
        self.set_locale(vm, NO_LOCALE)?;
        for (activity, p) in info.activities.iter().zip(parcels) {
            vm.frame(|| splash::write(vm, self.res, activity, &parcel, p))?;
            write_frame(out, Kind::LauncherActivity, &parcel.finish(vm, p)?)?;
        }
        Ok(())
    }

    /// One LauncherIcon frame per activity (LauncherActivityInfo.getIcon: the icon resource, else the default activity icon).
    fn icons(&self, vm: &Vm, info: &Infos, px: NonZeroU16, out: &mut Vec<u8>) -> Result<()> {
        let parcel = ParcelWriter::of(vm)?;
        let px = i32::from(px.get());
        for activity in &info.activities {
            vm.frame(|| {
                let own = match activity.icon_res {
                    0 => None,
                    icon => match png(vm, self.res, icon, px) {
                        Ok(bytes) => Some(bytes),
                        // an icon the app ships broken costs its icon, never the install
                        Err(e) => {
                            let _ = writeln!(
                                std::io::stderr(),
                                "launcher icon {icon:#010x}: {e:#}; the default icon instead"
                            );
                            None
                        }
                    },
                };
                let bytes = match own {
                    Some(bytes) => bytes,
                    None => png(vm, self.res, DEFAULT_ICON, px)?,
                };
                let p = parcel.obtain(vm)?;
                parcel.string(vm, p, activity.name)?;
                parcel.byte_array(vm, p, bytes)?;
                write_frame(out, Kind::LauncherIcon, &parcel.finish(vm, p)?)?;
                Ok(())
            })?;
        }
        Ok(())
    }
}

/// A new Configuration with the one locale `tag`.
fn configuration(vm: &Vm, tag: &str) -> Result<JObject> {
    let class = vm.find_class(c"android/content/res/Configuration")?;
    let init = vm.method(class, c"<init>", c"()V", false)?;
    let conf = vm.new_object(class, init, &[], "new Configuration")?;
    let locale = vm.find_class(c"java/util/Locale")?;
    let for_tag = vm.method(
        locale,
        c"forLanguageTag",
        c"(Ljava/lang/String;)Ljava/util/Locale;",
        true,
    )?;
    let tag = vm.new_string(tag)?;
    let locale = vm.call_static_object(
        locale,
        for_tag,
        &[JValue { l: tag }],
        "Locale.forLanguageTag",
    )?;
    let set = vm.method(class, c"setLocale", c"(Ljava/util/Locale;)V", false)?;
    vm.call_void_with(
        conf,
        set,
        &[JValue { l: locale }],
        "Configuration.setLocale",
    )?;
    Ok(conf)
}

/// Label sources as Java Strings, never through Rust: JNI's modified UTF-8 would mangle characters outside the BMP.
struct Text {
    res: JObject,
    get_text: JMethod,
    to_string: JMethod,
}

impl Text {
    fn of(vm: &Vm, res: JObject) -> Result<Text> {
        let class = vm.find_class(c"android/content/res/Resources")?;
        let object = vm.find_class(c"java/lang/Object")?;
        Ok(Text {
            res,
            get_text: vm.method(class, c"getText", c"(I)Ljava/lang/CharSequence;", false)?,
            to_string: vm.method(object, c"toString", c"()Ljava/lang/String;", false)?,
        })
    }

    /// A manifest literal (`nonLocalizedLabel`).
    fn literal(&self, vm: &Vm, text: JObject) -> Result<Option<JObject>> {
        if text.is_null() {
            return Ok(None);
        }
        vm.call_object(text, self.to_string, &[], "toString")
            .map(Some)
    }

    /// `Resources.getText` of `id`; None for 0 or an id that does not resolve (PackageManager.getText answers null there).
    fn resource(&self, vm: &Vm, id: i32) -> Option<JObject> {
        if id == 0 {
            return None;
        }
        let text = vm
            .call_object(
                self.res,
                self.get_text,
                &[JValue { i: id }],
                "Resources.getText",
            )
            .ok()?;
        self.literal(vm, text).ok()?
    }
}

/// The `android.os.Parcel` writers the frames use.
pub(super) struct ParcelWriter {
    class: JClass,
    string: JMethod,
    boolean: JMethod,
    int: JMethod,
    byte_array: JMethod,
}

impl ParcelWriter {
    pub(super) fn of(vm: &Vm) -> Result<ParcelWriter> {
        let class = vm.find_class(c"android/os/Parcel")?;
        Ok(ParcelWriter {
            class,
            string: vm.method(class, c"writeString", c"(Ljava/lang/String;)V", false)?,
            boolean: vm.method(class, c"writeBoolean", c"(Z)V", false)?,
            int: vm.method(class, c"writeInt", c"(I)V", false)?,
            byte_array: vm.method(class, c"writeByteArray", c"([B)V", false)?,
        })
    }

    /// `Parcel.obtain()`, closed by `finish`.
    pub(super) fn obtain(&self, vm: &Vm) -> Result<JObject> {
        let obtain = vm.method(self.class, c"obtain", c"()Landroid/os/Parcel;", true)?;
        let parcel = vm.call_static_object(self.class, obtain, &[], "Parcel.obtain")?;
        ensure!(!parcel.is_null(), "Parcel.obtain returned null");
        Ok(parcel)
    }

    /// `marshall()` then `recycle()`.
    pub(super) fn finish(&self, vm: &Vm, parcel: JObject) -> Result<Vec<u8>> {
        let marshall = vm.method(self.class, c"marshall", c"()[B", false)?;
        let recycle = vm.method(self.class, c"recycle", c"()V", false)?;
        let bytes =
            vm.frame(|| vm.bytes(vm.call_object(parcel, marshall, &[], "Parcel.marshall")?))?;
        vm.call_void(parcel, recycle, "Parcel.recycle")?;
        Ok(bytes)
    }

    pub(super) fn string(&self, vm: &Vm, parcel: JObject, value: JObject) -> Result<()> {
        vm.call_void_with(parcel, self.string, &[JValue { l: value }], "writeString")
    }

    fn boolean(&self, vm: &Vm, parcel: JObject, value: bool) -> Result<()> {
        let value = JValue { z: u8::from(value) };
        vm.call_void_with(parcel, self.boolean, &[value], "writeBoolean")
    }

    pub(super) fn int(&self, vm: &Vm, parcel: JObject, value: i32) -> Result<()> {
        vm.call_void_with(parcel, self.int, &[JValue { i: value }], "writeInt")
    }

    fn byte_array(&self, vm: &Vm, parcel: JObject, value: JObject) -> Result<()> {
        vm.call_void_with(
            parcel,
            self.byte_array,
            &[JValue { l: value }],
            "writeByteArray",
        )
    }
}

/// The PNG of icon resource `icon` at `px` x `px`: the Java `byte[]`. An AdaptiveIconDrawable applies `config_icon_mask` in `draw`.
fn png(vm: &Vm, res: JObject, icon: i32, px: i32) -> Result<JObject> {
    let raster = Raster::new(vm, px, px)?;
    raster.draw(icon_drawable(vm, res, icon)?, [0, 0, px, px])?;
    raster.png()
}

/// `res.getDrawableForDensity(icon, 640)`.
fn icon_drawable(vm: &Vm, res: JObject, icon: i32) -> Result<JObject> {
    let resources = vm.find_class(c"android/content/res/Resources")?;
    let get = vm.method(
        resources,
        c"getDrawableForDensity",
        c"(II)Landroid/graphics/drawable/Drawable;",
        false,
    )?;
    let drawable = vm.call_object(
        res,
        get,
        &[JValue { i: icon }, JValue { i: ICON_DENSITY }],
        "Resources.getDrawableForDensity",
    )?;
    ensure!(!drawable.is_null(), "no drawable");
    Ok(drawable)
}

/// An ARGB_8888 Bitmap and the Canvas on it.
struct Raster<'a> {
    vm: &'a Vm,
    bitmap: JObject,
    canvas: JObject,
    width: i32,
    height: i32,
}

impl<'a> Raster<'a> {
    fn new(vm: &'a Vm, width: i32, height: i32) -> Result<Self> {
        let config = vm.find_class(c"android/graphics/Bitmap$Config")?;
        let value_of = vm.method(
            config,
            c"valueOf",
            c"(Ljava/lang/String;)Landroid/graphics/Bitmap$Config;",
            true,
        )?;
        let argb = vm.new_string("ARGB_8888")?;
        let config = vm.call_static_object(
            config,
            value_of,
            &[JValue { l: argb }],
            "Bitmap.Config.valueOf",
        )?;
        let bitmap_class = vm.find_class(c"android/graphics/Bitmap")?;
        let create = vm.method(
            bitmap_class,
            c"createBitmap",
            c"(IILandroid/graphics/Bitmap$Config;)Landroid/graphics/Bitmap;",
            true,
        )?;
        let bitmap = vm.call_static_object(
            bitmap_class,
            create,
            &[
                JValue { i: width },
                JValue { i: height },
                JValue { l: config },
            ],
            "Bitmap.createBitmap",
        )?;
        let canvas_class = vm.find_class(c"android/graphics/Canvas")?;
        let init = vm.method(
            canvas_class,
            c"<init>",
            c"(Landroid/graphics/Bitmap;)V",
            false,
        )?;
        let canvas = vm.new_object(canvas_class, init, &[JValue { l: bitmap }], "new Canvas")?;
        Ok(Raster {
            vm,
            bitmap,
            canvas,
            width,
            height,
        })
    }

    /// `drawable.setBounds(left, top, right, bottom)`.
    fn set_bounds(&self, drawable: JObject, bounds: [i32; 4]) -> Result<()> {
        let class = self.vm.find_class(c"android/graphics/drawable/Drawable")?;
        let set = self.vm.method(class, c"setBounds", c"(IIII)V", false)?;
        self.vm.call_void_with(
            drawable,
            set,
            &bounds.map(|i| JValue { i }),
            "Drawable.setBounds",
        )
    }

    fn draw(&self, drawable: JObject, bounds: [i32; 4]) -> Result<()> {
        self.set_bounds(drawable, bounds)?;
        let class = self.vm.find_class(c"android/graphics/drawable/Drawable")?;
        let draw = self
            .vm
            .method(class, c"draw", c"(Landroid/graphics/Canvas;)V", false)?;
        self.vm.call_void_with(
            drawable,
            draw,
            &[JValue { l: self.canvas }],
            "Drawable.draw",
        )
    }

    /// The pixels, row by row, as colour ints (straight alpha).
    fn pixels(&self) -> Result<Vec<i32>> {
        let (vm, w, h) = (self.vm, self.width, self.height);
        let class = vm.find_class(c"android/graphics/Bitmap")?;
        let get = vm.method(class, c"getPixels", c"([IIIIIII)V", false)?;
        let array = vm.new_ints(&vec![0; usize::try_from(w * h)?])?;
        let ints = [0, w, 0, 0, w, h].map(|i| JValue { i });
        let args: Vec<JValue> = std::iter::once(JValue { l: array }).chain(ints).collect();
        vm.call_void_with(self.bitmap, get, &args, "Bitmap.getPixels")?;
        vm.ints(array)
    }

    /// `compress(PNG)`: the Java `byte[]`.
    fn png(&self) -> Result<JObject> {
        let (vm, bitmap) = (self.vm, self.bitmap);
        let bitmap_class = vm.find_class(c"android/graphics/Bitmap")?;
        let format = vm.find_class(c"android/graphics/Bitmap$CompressFormat")?;
        let value_of = vm.method(
            format,
            c"valueOf",
            c"(Ljava/lang/String;)Landroid/graphics/Bitmap$CompressFormat;",
            true,
        )?;
        let png = vm.new_string("PNG")?;
        let format = vm.call_static_object(
            format,
            value_of,
            &[JValue { l: png }],
            "CompressFormat.valueOf",
        )?;
        let stream = vm.find_class(c"java/io/ByteArrayOutputStream")?;
        let init = vm.method(stream, c"<init>", c"()V", false)?;
        let bytes = vm.new_object(stream, init, &[], "new ByteArrayOutputStream")?;
        let compress = vm.method(
            bitmap_class,
            c"compress",
            c"(Landroid/graphics/Bitmap$CompressFormat;ILjava/io/OutputStream;)Z",
            false,
        )?;
        // quality is ignored by PNG (lossless)
        let ok = vm.call_bool_with(
            bitmap,
            compress,
            &[JValue { l: format }, JValue { i: 100 }, JValue { l: bytes }],
            "Bitmap.compress",
        )?;
        ensure!(ok, "Bitmap.compress(PNG) returned false");
        let to_array = vm.method(stream, c"toByteArray", c"()[B", false)?;
        vm.call_object(bytes, to_array, &[], "toByteArray")
    }
}
