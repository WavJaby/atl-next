// SPDX-License-Identifier: AGPL-3.0-or-later
//! Installer slices M3-M4a: the full package parse on AOSP's install path, `ParsingPackageUtils.parsePackage` over the package dir (the cluster branch, as InstallPackageHelper.java:1513 reaches it through PackageParser2),
//! then `PackageInfoCommonUtils.generate` (AOSP's ParsedPackage -> PackageInfo outside PMS state), returned as upstream parcels in the frames of atl-services-types `installer_output`.
//! The ParsingPackageUtils.Callback is the api-impl forwarder `org.atl.installer.ParseCallback` (on the VM's class path); every answer it gives is decided here ([`Device`]).

use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use atl_services_types::installer_output::{Kind, write_frame};

use crate::ffi::{JObject, JValue, Vm};

mod launcher;
mod style;

/// PackageParser2's install flags (InstallPackageHelper.java:1502-1505): PARSE_CHATTY (1 << 31) | PARSE_ENFORCE_CODE (1 << 6) (ParsingPackageUtils.java:243, :252); not on external storage.
/// PARSE_ENFORCE_CODE is read by ScanPackageUtils.assertCodePolicy (InstallPackageHelper.java:4626), services.jar, not by the parser.
const PARSE_FLAGS: i32 = i32::MIN | 1 << 6;
/// PackageManager GET_ACTIVITIES | GET_RECEIVERS | GET_SERVICES | GET_PROVIDERS | GET_INSTRUMENTATION | GET_SIGNATURES | GET_META_DATA | GET_PERMISSIONS | MATCH_DIRECT_BOOT_UNAWARE |
/// MATCH_DIRECT_BOOT_AWARE | GET_SIGNING_CERTIFICATES (PackageManager.java): every component (generate keeps one only if a direct-boot flag matches it, PackageInfoCommonUtils.isMatch:630-644),
/// the instrumentation, their meta-data, the permission arrays and both signer forms (signatures, signingInfo: PackageInfoCommonUtils.generate:196-219).
const INFO_FLAGS: i64 =
    0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x40 | 0x80 | 0x1000 | 0x0004_0000 | 0x0008_0000 | 0x0800_0000;
/// The user generate fills per-user fields for: the only one (UserHandle.USER_SYSTEM).
const USER: i32 = 0;

/// The device-side answers the parse asks for: PMS's in system_server, here the installer's (each one a maintainer decision, listed in the M3 state note).
pub struct Device {
    /// `hasFeature` (PMS mPackageParserCallback -> hasSystemFeature(feature, 0), PackageManagerService.java:2026): the features this device declares, which atld's PackageManager must answer identically.
    pub features: Vec<String>,
}

/// One parse's result: the generated PackageInfo and the ParsedPackage, local references of the caller's JNI frame.
pub struct Parsed {
    info: JObject,
    pkg: JObject,
}

/// The full parse of `dir`.
pub fn parse(vm: &Vm, dir: &Path, device: &Device) -> Result<Parsed> {
    let callback = vm.find_class(c"org/atl/installer/ParseCallback")?;
    let callback_init = vm.method(
        callback,
        c"<init>",
        c"([Ljava/lang/String;Ljava/util/Set;Ljava/util/Set;)V",
        false,
    )?;
    let array_set = vm.find_class(c"android/util/ArraySet")?;
    let set_init = vm.method(array_set, c"<init>", c"()V", false)?;
    // SystemConfig's hidden-api-whitelisted-app and install-constraints-allowed lists (PackageManagerService.java:2030-2037): no sysconfig on this device, so empty
    let hidden_api_apps = vm.new_object(array_set, set_init, &[], "new ArraySet")?;
    let constraints = vm.new_object(array_set, set_init, &[], "new ArraySet")?;
    let features = vm.strings(&device.features)?;
    let callback = vm.new_object(
        callback,
        callback_init,
        &[
            JValue { l: features },
            JValue { l: hidden_api_apps },
            JValue { l: constraints },
        ],
        "new ParseCallback",
    )?;

    // PackageParser2's own ctor values (PackageParser2.java:78-95): default DisplayMetrics; split permissions from PermissionManager, else an empty list (no permission service in this process: the empty list, as PackageParser2 does without an Application)
    let metrics_class = vm.find_class(c"android/util/DisplayMetrics")?;
    let metrics_init = vm.method(metrics_class, c"<init>", c"()V", false)?;
    let metrics = vm.new_object(metrics_class, metrics_init, &[], "new DisplayMetrics")?;
    let to_defaults = vm.method(metrics_class, c"setToDefaults", c"()V", false)?;
    vm.call_void(metrics, to_defaults, "DisplayMetrics.setToDefaults")?;
    let list_class = vm.find_class(c"java/util/ArrayList")?;
    let list_init = vm.method(list_class, c"<init>", c"()V", false)?;
    let split_permissions = vm.new_object(list_class, list_init, &[], "new ArrayList")?;

    let utils_class = vm.find_class(c"com/android/internal/pm/pkg/parsing/ParsingPackageUtils")?;
    let utils_init = vm.method(
        utils_class,
        c"<init>",
        c"([Ljava/lang/String;Landroid/util/DisplayMetrics;Ljava/util/List;Lcom/android/internal/pm/pkg/parsing/ParsingPackageUtils$Callback;)V",
        false,
    )?;
    // separateProcesses: PMS's from the debug.separate_processes property, null when unset (the default)
    let utils = vm.new_object(
        utils_class,
        utils_init,
        &[
            JValue {
                l: core::ptr::null_mut(),
            },
            JValue { l: metrics },
            JValue {
                l: split_permissions,
            },
            JValue { l: callback },
        ],
        "new ParsingPackageUtils",
    )?;
    let input = vm.parse_input()?;
    let parse = vm.method(
        utils_class,
        c"parsePackage",
        c"(Landroid/content/pm/parsing/result/ParseInput;Ljava/io/File;I)Landroid/content/pm/parsing/result/ParseResult;",
        false,
    )?;
    let file = vm.file(dir)?;
    let result = vm.call_object(
        utils,
        parse,
        &[
            JValue { l: input },
            JValue { l: file },
            JValue { i: PARSE_FLAGS },
        ],
        "ParsingPackageUtils.parsePackage",
    )?;
    let parsing = vm.parse_result(result, "ParsingPackageUtils.parsePackage")?;
    let parsing_class = vm.find_class(c"com/android/internal/pm/pkg/parsing/ParsingPackage")?;
    let hide = vm.method(
        parsing_class,
        c"hideAsParsed",
        c"()Lcom/android/internal/pm/parsing/pkg/ParsedPackage;",
        false,
    )?;
    let parsed = vm.call_object(parsing, hide, &[], "ParsingPackage.hideAsParsed")?;
    // the install path's certificate collection (InstallPackageHelper.java:1590-1600, no signing details in the request): ApkSignatureVerifier.verify over the base APK and every split, the
    // minimum scheme for the target SDK, splits refused when their signers differ; a verification failure fails the install as there
    let parsed_class = vm.find_class(c"com/android/internal/pm/parsing/pkg/ParsedPackage")?;
    let signing = vm.method(
        utils_class,
        c"getSigningDetails",
        c"(Landroid/content/pm/parsing/result/ParseInput;Lcom/android/internal/pm/parsing/pkg/ParsedPackage;Z)Landroid/content/pm/parsing/result/ParseResult;",
        true,
    )?;
    let input = vm.parse_input()?;
    let result = vm.call_static_object(
        utils_class,
        signing,
        &[JValue { l: input }, JValue { l: parsed }, JValue { z: 0 }],
        "ParsingPackageUtils.getSigningDetails",
    )?;
    let details = vm.parse_result(result, "ParsingPackageUtils.getSigningDetails")?;
    let set_signing = vm.method(
        parsed_class,
        c"setSigningDetails",
        c"(Landroid/content/pm/SigningDetails;)Lcom/android/internal/pm/parsing/pkg/ParsedPackage;",
        false,
    )?;
    vm.call_object(
        parsed,
        set_signing,
        &[JValue { l: details }],
        "ParsedPackage.setSigningDetails",
    )?;
    // hideAsFinal (InstallPackageHelper:426, before any PackageInfo) computes the base ApplicationInfo flags (PackageImpl.assignDerivedFields2): generate before it answers flags 0, no FLAG_HAS_CODE -> empty class path
    let finalize = vm.method(
        parsed_class,
        c"hideAsFinal",
        c"()Lcom/android/internal/pm/parsing/pkg/AndroidPackageInternal;",
        false,
    )?;
    let pkg = vm.call_object(parsed, finalize, &[], "ParsedPackage.hideAsFinal")?;
    let common = vm.find_class(c"com/android/internal/pm/parsing/PackageInfoCommonUtils")?;
    let generate = vm.method(
        common,
        c"generate",
        c"(Lcom/android/server/pm/pkg/AndroidPackage;JI)Landroid/content/pm/PackageInfo;",
        true,
    )?;
    let info = vm.call_static_object(
        common,
        generate,
        &[
            JValue { l: pkg },
            JValue { j: INFO_FLAGS },
            JValue { i: USER },
        ],
        "PackageInfoCommonUtils.generate",
    )?;
    ensure!(
        !info.is_null(),
        "PackageInfoCommonUtils.generate returned null"
    );
    Ok(Parsed { info, pkg })
}

/// The native-code choice of the install path (`Cluster::install_natives`), as PMS's PackageInfoUtils.generateApplicationInfo copies it from the package setting onto the ApplicationInfo.
pub struct Abi<'a> {
    pub primary: Option<&'a str>,
    /// the dir the libraries were copied to; None when none were (extractNativeLibs=false)
    pub lib_dir: Option<&'a Path>,
    /// `secondaryCpuAbi` and its library dir, as `primary` and `lib_dir`: a multi-arch package's other width
    pub secondary: Option<&'a str>,
    pub secondary_lib_dir: Option<&'a Path>,
}

impl Parsed {
    /// The installer's output frames: the PackageInfo with `abi` set on its ApplicationInfo (every component's ApplicationInfo is the same object, PackageInfoCommonUtils.generate:235),
    /// then per component with intent filters its name and ParsedIntentInfo list (installer_output documents the frames).
    pub fn frames(&self, vm: &Vm, abi: &Abi<'_>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        vm.frame(|| {
            let pi = vm.find_class(c"android/content/pm/PackageInfo")?;
            let app_field = vm.field(
                pi,
                c"applicationInfo",
                c"Landroid/content/pm/ApplicationInfo;",
            )?;
            let app = vm.object_field(self.info, app_field)?;
            ensure!(!app.is_null(), "PackageInfo without applicationInfo");
            let ai = vm.find_class(c"android/content/pm/ApplicationInfo")?;
            let string = c"Ljava/lang/String;";
            let lib_dirs = [abi.lib_dir, abi.secondary_lib_dir]
                .map(|d| d.map(|d| d.to_string_lossy().into_owned()));
            let fields = [
                (c"primaryCpuAbi", abi.primary),
                (c"nativeLibraryDir", lib_dirs[0].as_deref()),
                (c"secondaryCpuAbi", abi.secondary),
                (c"secondaryNativeLibraryDir", lib_dirs[1].as_deref()),
            ];
            for (name, value) in fields {
                let value = value.map(|v| vm.new_string(v)).transpose()?;
                vm.set_object_field(
                    app,
                    vm.field(ai, name, string)?,
                    value.unwrap_or(core::ptr::null_mut()),
                )?;
            }
            let write = vm.method(pi, c"writeToParcel", c"(Landroid/os/Parcel;I)V", false)?;
            let bytes = marshal(vm, |parcel| {
                vm.call_void_with(
                    self.info,
                    write,
                    &[JValue { l: parcel }, JValue { i: 0 }],
                    "PackageInfo.writeToParcel",
                )
            })?;
            write_frame(&mut out, Kind::Package, &bytes)?;
            Ok(())
        })?;
        for (kind, getter) in [
            (Kind::ActivityIntents, c"getActivities"),
            (Kind::ReceiverIntents, c"getReceivers"),
            (Kind::ServiceIntents, c"getServices"),
            (Kind::ProviderIntents, c"getProviders"),
        ] {
            vm.frame(|| self.intents(vm, kind, getter, &mut out))?;
        }
        vm.frame(|| self.authenticators(vm, &mut out))?;
        vm.frame(|| self.package_fields(vm, &mut out))?;
        vm.frame(|| self.signing_capabilities(vm, &mut out))?;
        Ok(out)
    }

    /// The signing-capabilities frame: Signature.getFlags of each past signing certificate, which no Signature parcel carries.
    fn signing_capabilities(&self, vm: &Vm, out: &mut Vec<u8>) -> Result<()> {
        let android_package = vm.find_class(c"com/android/server/pm/pkg/AndroidPackage")?;
        let details_class = vm.find_class(c"android/content/pm/SigningDetails")?;
        let signature = vm.find_class(c"android/content/pm/Signature")?;
        let parcel_class = vm.find_class(c"android/os/Parcel")?;
        let get_details = vm.method(
            android_package,
            c"getSigningDetails",
            c"()Landroid/content/pm/SigningDetails;",
            false,
        )?;
        let get_past = vm.method(
            details_class,
            c"getPastSigningCertificates",
            c"()[Landroid/content/pm/Signature;",
            false,
        )?;
        let get_flags = vm.method(signature, c"getFlags", c"()I", false)?;
        let write_int = vm.method(parcel_class, c"writeInt", c"(I)V", false)?;
        let details = vm.call_object(
            self.pkg,
            get_details,
            &[],
            "AndroidPackage.getSigningDetails",
        )?;
        let past = vm.call_object(
            details,
            get_past,
            &[],
            "SigningDetails.getPastSigningCertificates",
        )?;
        let count = if past.is_null() {
            0
        } else {
            vm.array_len(past)?
        };
        let mut ints = vec![count];
        for i in 0..count {
            let past = vm.array_get(past, i)?;
            ints.push(vm.call_int(past, get_flags, &[], "Signature.getFlags")?);
        }
        let bytes = marshal(vm, |parcel| {
            for i in ints {
                vm.call_void_with(parcel, write_int, &[JValue { i }], "Parcel.writeInt")?;
            }
            Ok(())
        })?;
        Ok(write_frame(out, Kind::SigningCapabilities, &bytes)?)
    }

    /// The package-fields frame (installer_output documents it): the `<uses-library>` and `<uses-native-library>` lists (required, then optional each), isForceQueryable, the `<queries>` packages, providers and intents, then the `<protected-broadcast>`s.
    fn package_fields(&self, vm: &Vm, out: &mut Vec<u8>) -> Result<()> {
        let android_package = vm.find_class(c"com/android/server/pm/pkg/AndroidPackage")?;
        let parcel_class = vm.find_class(c"android/os/Parcel")?;
        let write = vm.method(
            parcel_class,
            c"writeStringList",
            c"(Ljava/util/List;)V",
            false,
        )?;
        let write_typed = vm.method(
            parcel_class,
            c"writeTypedList",
            c"(Ljava/util/List;)V",
            false,
        )?;
        let write_bool = vm.method(parcel_class, c"writeBoolean", c"(Z)V", false)?;
        let mut lists = Vec::new();
        for getter in [
            c"getUsesLibraries",
            c"getUsesOptionalLibraries",
            c"getUsesNativeLibraries",
            c"getUsesOptionalNativeLibraries",
        ] {
            let get = vm.method(android_package, getter, c"()Ljava/util/List;", false)?;
            lists.push(vm.call_object(self.pkg, get, &[], "AndroidPackage library list")?);
        }
        let force_queryable = vm.method(android_package, c"isForceQueryable", c"()Z", false)?;
        let force_queryable =
            vm.call_bool(self.pkg, force_queryable, "AndroidPackage.isForceQueryable")?;
        let get = vm.method(
            android_package,
            c"getQueriesPackages",
            c"()Ljava/util/List;",
            false,
        )?;
        let query_packages =
            vm.call_object(self.pkg, get, &[], "AndroidPackage.getQueriesPackages")?;
        // getQueriesProviders is a Set: copied to an ArrayList, the List writeStringList takes
        let get = vm.method(
            android_package,
            c"getQueriesProviders",
            c"()Ljava/util/Set;",
            false,
        )?;
        let providers = vm.call_object(self.pkg, get, &[], "AndroidPackage.getQueriesProviders")?;
        let array_list = vm.find_class(c"java/util/ArrayList")?;
        let init = vm.method(array_list, c"<init>", c"(Ljava/util/Collection;)V", false)?;
        let query_providers = vm.new_object(
            array_list,
            init,
            &[JValue { l: providers }],
            "new ArrayList(queries providers)",
        )?;
        let get = vm.method(
            android_package,
            c"getQueriesIntents",
            c"()Ljava/util/List;",
            false,
        )?;
        let query_intents =
            vm.call_object(self.pkg, get, &[], "AndroidPackage.getQueriesIntents")?;
        let get = vm.method(
            android_package,
            c"getProtectedBroadcasts",
            c"()Ljava/util/List;",
            false,
        )?;
        let protected_broadcasts =
            vm.call_object(self.pkg, get, &[], "AndroidPackage.getProtectedBroadcasts")?;
        let properties = self.properties(vm)?;
        let bytes = marshal(vm, |parcel| {
            for list in &lists {
                vm.call_void_with(
                    parcel,
                    write,
                    &[JValue { l: *list }],
                    "Parcel.writeStringList",
                )?;
            }
            vm.call_void_with(
                parcel,
                write_bool,
                &[JValue {
                    z: force_queryable as u8,
                }],
                "Parcel.writeBoolean",
            )?;
            for list in [query_packages, query_providers] {
                vm.call_void_with(
                    parcel,
                    write,
                    &[JValue { l: list }],
                    "Parcel.writeStringList",
                )?;
            }
            vm.call_void_with(
                parcel,
                write_typed,
                &[JValue { l: query_intents }],
                "Parcel.writeTypedList",
            )?;
            vm.call_void_with(
                parcel,
                write,
                &[JValue {
                    l: protected_broadcasts,
                }],
                "Parcel.writeStringList",
            )?;
            for list in properties {
                vm.call_void_with(
                    parcel,
                    write_typed,
                    &[JValue { l: list }],
                    "Parcel.writeTypedList",
                )?;
            }
            Ok(())
        })?;
        write_frame(out, Kind::PackageFields, &bytes).context("frame")
    }

    /// The manifest `<property>`s as PackageProperty.addAllProperties (PackageProperty.java:116-122) indexes them: the application's (AndroidPackage.getProperties), then those of every activity,
    /// provider, receiver and service (ParsedComponent.getProperties), each as an ArrayList of PackageManager.Property in map order.
    fn properties(&self, vm: &Vm) -> Result<[JObject; 5]> {
        let android_package = vm.find_class(c"com/android/server/pm/pkg/AndroidPackage")?;
        let component = vm.find_class(c"com/android/internal/pm/pkg/component/ParsedComponent")?;
        let map = vm.find_class(c"java/util/Map")?;
        let values = vm.method(map, c"values", c"()Ljava/util/Collection;", false)?;
        let list_class = vm.find_class(c"java/util/List")?;
        let size = vm.method(list_class, c"size", c"()I", false)?;
        let get_at = vm.method(list_class, c"get", c"(I)Ljava/lang/Object;", false)?;
        let array_list = vm.find_class(c"java/util/ArrayList")?;
        let init = vm.method(array_list, c"<init>", c"()V", false)?;
        let add_all = vm.method(array_list, c"addAll", c"(Ljava/util/Collection;)Z", false)?;
        let get_app = vm.method(
            android_package,
            c"getProperties",
            c"()Ljava/util/Map;",
            false,
        )?;
        let get_component = vm.method(component, c"getProperties", c"()Ljava/util/Map;", false)?;
        let add = |list: JObject, owner: JObject, get: _| -> Result<()> {
            vm.frame(|| {
                let m = vm.call_object(owner, get, &[], "getProperties")?;
                let v = vm.call_object(m, values, &[], "Map.values")?;
                vm.call_bool_with(list, add_all, &[JValue { l: v }], "ArrayList.addAll")?;
                Ok(())
            })
        };
        let new_list = || vm.new_object(array_list, init, &[], "new ArrayList()");
        let app = new_list()?;
        add(app, self.pkg, get_app)?;
        let mut out = [app; 5];
        for (slot, getter) in out[1..].iter_mut().zip([
            c"getActivities",
            c"getProviders",
            c"getReceivers",
            c"getServices",
        ]) {
            let list = new_list()?;
            let get = vm.method(android_package, getter, c"()Ljava/util/List;", false)?;
            let components = vm.call_object(self.pkg, get, &[], "AndroidPackage component list")?;
            for i in 0..vm.call_int(components, size, &[], "List.size")? {
                vm.frame(|| {
                    let c = vm.call_object(components, get_at, &[JValue { i }], "List.get")?;
                    add(list, c, get_component)
                })?;
            }
            *slot = list;
        }
        Ok(out)
    }

    /// One frame per component of `getter`'s list that has intent filters: `writeString(name)`, `writeTypedList(intents)`, as ParsedComponentImpl.writeToParcel writes those two fields.
    fn intents(
        &self,
        vm: &Vm,
        kind: Kind,
        getter: &std::ffi::CStr,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let android_package = vm.find_class(c"com/android/server/pm/pkg/AndroidPackage")?;
        let get = vm.method(android_package, getter, c"()Ljava/util/List;", false)?;
        let list = vm.call_object(self.pkg, get, &[], "AndroidPackage component list")?;
        let list_class = vm.find_class(c"java/util/List")?;
        let size = vm.method(list_class, c"size", c"()I", false)?;
        let get_at = vm.method(list_class, c"get", c"(I)Ljava/lang/Object;", false)?;
        let component = vm.find_class(c"com/android/internal/pm/pkg/component/ParsedComponent")?;
        let get_name = vm.method(component, c"getName", c"()Ljava/lang/String;", false)?;
        let get_intents = vm.method(component, c"getIntents", c"()Ljava/util/List;", false)?;
        let parcel_class = vm.find_class(c"android/os/Parcel")?;
        let write_string = vm.method(
            parcel_class,
            c"writeString",
            c"(Ljava/lang/String;)V",
            false,
        )?;
        let write_list = vm.method(
            parcel_class,
            c"writeTypedList",
            c"(Ljava/util/List;)V",
            false,
        )?;
        for i in 0..vm.call_int(list, size, &[], "List.size")? {
            vm.frame(|| {
                let c = vm.call_object(list, get_at, &[JValue { i }], "List.get")?;
                let intents = vm.call_object(c, get_intents, &[], "ParsedComponent.getIntents")?;
                if vm.call_int(intents, size, &[], "List.size")? == 0 {
                    return Ok(());
                }
                let name = vm.call_object(c, get_name, &[], "ParsedComponent.getName")?;
                let bytes = marshal(vm, |parcel| {
                    vm.call_void_with(
                        parcel,
                        write_string,
                        &[JValue { l: name }],
                        "Parcel.writeString",
                    )?;
                    vm.call_void_with(
                        parcel,
                        write_list,
                        &[JValue { l: intents }],
                        "Parcel.writeTypedList",
                    )
                })?;
                write_frame(out, kind, &bytes).context("frame")
            })?;
        }
        Ok(())
    }
}

/// The AccountAuthenticator service action and its meta-data key (AccountManager.ACTION_AUTHENTICATOR_INTENT; RegisteredServicesCache's meta-data name).
const AUTHENTICATOR_ACTION: &str = "android.accounts.AccountAuthenticator";
/// The root tag of an authenticator's XML (AccountAuthenticatorCache's mAttributesName).
const AUTHENTICATOR_TAG: &str = "account-authenticator";
const ANDROID_NS: &str = "http://schemas.android.com/apk/res/android";
const START_TAG: i32 = 2;
const END_DOCUMENT: i32 = 1;

/// One `<account-authenticator>` as AccountAuthenticatorCache.parseServiceAttributes reads it (resource ids as TypedArray.getResourceId gives them).
struct AuthenticatorXml {
    account_type: String,
    label_id: i32,
    icon_id: i32,
    small_icon_id: i32,
    prefs_id: i32,
    custom_tokens: bool,
}

impl Parsed {
    /// One frame per authenticator service (AccountAuthenticatorCache.parseServiceInfo, RegisteredServicesCache.java:711-752): a service with the AccountAuthenticator action whose
    /// meta-data names a resource that parses as an `account-authenticator` root with a non-empty accountType. Anything else is skipped with AOSP's reason logged. Frame: the service's
    /// class name, then the AuthenticatorDescription (installer_output documents it). Limit: the base APK only (no split resources) and no framework-res table: the ids need neither.
    fn authenticators(&self, vm: &Vm, out: &mut Vec<u8>) -> Result<()> {
        let android_package = vm.find_class(c"com/android/server/pm/pkg/AndroidPackage")?;
        let get_services = vm.method(
            android_package,
            c"getServices",
            c"()Ljava/util/List;",
            false,
        )?;
        let services = vm.call_object(self.pkg, get_services, &[], "AndroidPackage.getServices")?;
        let list_class = vm.find_class(c"java/util/List")?;
        let size = vm.method(list_class, c"size", c"()I", false)?;
        let get_at = vm.method(list_class, c"get", c"(I)Ljava/lang/Object;", false)?;
        let component = vm.find_class(c"com/android/internal/pm/pkg/component/ParsedComponent")?;
        let get_name = vm.method(component, c"getName", c"()Ljava/lang/String;", false)?;
        let get_intents = vm.method(component, c"getIntents", c"()Ljava/util/List;", false)?;
        let get_meta = vm.method(component, c"getMetaData", c"()Landroid/os/Bundle;", false)?;
        let intent_info =
            vm.find_class(c"com/android/internal/pm/pkg/component/ParsedIntentInfo")?;
        let get_filter = vm.method(
            intent_info,
            c"getIntentFilter",
            c"()Landroid/content/IntentFilter;",
            false,
        )?;
        let filter_class = vm.find_class(c"android/content/IntentFilter")?;
        let has_action = vm.method(filter_class, c"hasAction", c"(Ljava/lang/String;)Z", false)?;
        let bundle_class = vm.find_class(c"android/os/Bundle")?;
        let get_int = vm.method(bundle_class, c"getInt", c"(Ljava/lang/String;I)I", false)?;
        let package_name = vm.method(
            android_package,
            c"getPackageName",
            c"()Ljava/lang/String;",
            false,
        )?;
        let base_apk = vm.method(
            android_package,
            c"getBaseApkPath",
            c"()Ljava/lang/String;",
            false,
        )?;
        let package_name =
            vm.call_object(self.pkg, package_name, &[], "AndroidPackage.getPackageName")?;
        let base_apk = vm.call_object(self.pkg, base_apk, &[], "AndroidPackage.getBaseApkPath")?;
        let meta_key = vm.new_string(AUTHENTICATOR_ACTION)?;
        for i in 0..vm.call_int(services, size, &[], "List.size")? {
            vm.frame(|| {
                let s = vm.call_object(services, get_at, &[JValue { i }], "List.get")?;
                let intents = vm.call_object(s, get_intents, &[], "ParsedComponent.getIntents")?;
                let mut declares = false;
                for j in 0..vm.call_int(intents, size, &[], "List.size")? {
                    vm.frame(|| {
                        let info =
                            vm.call_object(intents, get_at, &[JValue { i: j }], "List.get")?;
                        let filter = vm.call_object(
                            info,
                            get_filter,
                            &[],
                            "ParsedIntentInfo.getIntentFilter",
                        )?;
                        let action = vm.new_string(AUTHENTICATOR_ACTION)?;
                        declares |= vm.call_bool_with(
                            filter,
                            has_action,
                            &[JValue { l: action }],
                            "IntentFilter.hasAction",
                        )?;
                        Ok(())
                    })?;
                }
                if !declares {
                    return Ok(());
                }
                let name = vm.call_object(s, get_name, &[], "ParsedComponent.getName")?;
                let class = vm.string(name)?.unwrap_or_default();
                let meta = vm.call_object(s, get_meta, &[], "ParsedComponent.getMetaData")?;
                let res_id = vm.call_int(
                    meta,
                    get_int,
                    &[JValue { l: meta_key }, JValue { i: 0 }],
                    "Bundle.getInt",
                )?;
                if res_id == 0 {
                    tracing::warn!("{class}: No {AUTHENTICATOR_ACTION} meta-data");
                    return Ok(());
                }
                let Some(xml) = read_authenticator(vm, base_apk, res_id, &class)? else {
                    return Ok(());
                };
                let account_type = vm.new_string(&xml.account_type)?;
                let description = vm.find_class(c"android/accounts/AuthenticatorDescription")?;
                let ctor = vm.method(
                    description,
                    c"<init>",
                    c"(Ljava/lang/String;Ljava/lang/String;IIIIZ)V",
                    false,
                )?;
                let args = [
                    JValue { l: account_type },
                    JValue { l: package_name },
                    JValue { i: xml.label_id },
                    JValue { i: xml.icon_id },
                    JValue {
                        i: xml.small_icon_id,
                    },
                    JValue { i: xml.prefs_id },
                    JValue {
                        z: u8::from(xml.custom_tokens),
                    },
                ];
                let object =
                    vm.new_object(description, ctor, &args, "new AuthenticatorDescription")?;
                let write = vm.method(
                    description,
                    c"writeToParcel",
                    c"(Landroid/os/Parcel;I)V",
                    false,
                )?;
                let service = vm.new_string(&class)?;
                let bytes = marshal(vm, |parcel| {
                    let parcel_class = vm.find_class(c"android/os/Parcel")?;
                    let write_string = vm.method(
                        parcel_class,
                        c"writeString",
                        c"(Ljava/lang/String;)V",
                        false,
                    )?;
                    vm.call_void_with(
                        parcel,
                        write_string,
                        &[JValue { l: service }],
                        "Parcel.writeString",
                    )?;
                    vm.call_void_with(
                        object,
                        write,
                        &[JValue { l: parcel }, JValue { i: 0 }],
                        "AuthenticatorDescription.writeToParcel",
                    )
                })?;
                write_frame(out, Kind::Authenticators, &bytes).context("frame")
            })?;
        }
        Ok(())
    }
}

/// The `account-authenticator` XML of `res_id` in the APK `apk`, as AccountAuthenticatorCache reads it through the package's Resources. None (skipped, reason logged) for a
/// wrong root tag or an empty accountType. The XmlResourceParser is itself the AttributeSet: attributes by android namespace, references as their resource ids, a reference accountType resolved.
fn read_authenticator(
    vm: &Vm,
    apk: JObject,
    res_id: i32,
    class: &str,
) -> Result<Option<AuthenticatorXml>> {
    let assets_class = vm.find_class(c"android/content/res/AssetManager")?;
    let assets_init = vm.method(assets_class, c"<init>", c"()V", false)?;
    let assets = vm.new_object(assets_class, assets_init, &[], "new AssetManager")?;
    let add_path = vm.method(
        assets_class,
        c"addAssetPath",
        c"(Ljava/lang/String;)I",
        false,
    )?;
    let cookie = vm.call_int(
        assets,
        add_path,
        &[JValue { l: apk }],
        "AssetManager.addAssetPath",
    )?;
    ensure!(cookie != 0, "{class}: AssetManager refused the base APK");
    let metrics_class = vm.find_class(c"android/util/DisplayMetrics")?;
    let metrics_init = vm.method(metrics_class, c"<init>", c"()V", false)?;
    let metrics = vm.new_object(metrics_class, metrics_init, &[], "new DisplayMetrics")?;
    let config_class = vm.find_class(c"android/content/res/Configuration")?;
    let config_init = vm.method(config_class, c"<init>", c"()V", false)?;
    let config = vm.new_object(config_class, config_init, &[], "new Configuration")?;
    let res_class = vm.find_class(c"android/content/res/Resources")?;
    let res_init = vm.method(
        res_class,
        c"<init>",
        c"(Landroid/content/res/AssetManager;Landroid/util/DisplayMetrics;Landroid/content/res/Configuration;)V",
        false,
    )?;
    let res = vm.new_object(
        res_class,
        res_init,
        &[
            JValue { l: assets },
            JValue { l: metrics },
            JValue { l: config },
        ],
        "new Resources",
    )?;
    let get_xml = vm.method(
        res_class,
        c"getXml",
        c"(I)Landroid/content/res/XmlResourceParser;",
        false,
    )?;
    let parser = vm.call_object(res, get_xml, &[JValue { i: res_id }], "Resources.getXml")?;
    let xml_pull = vm.find_class(c"org/xmlpull/v1/XmlPullParser")?;
    let next = vm.method(xml_pull, c"next", c"()I", false)?;
    let get_name = vm.method(xml_pull, c"getName", c"()Ljava/lang/String;", false)?;
    let mut event = vm.call_int(parser, next, &[], "XmlPullParser.next")?;
    while event != END_DOCUMENT && event != START_TAG {
        event = vm.call_int(parser, next, &[], "XmlPullParser.next")?;
    }
    let root = vm.call_object(parser, get_name, &[], "XmlPullParser.getName")?;
    if event != START_TAG || vm.string(root)?.as_deref() != Some(AUTHENTICATOR_TAG) {
        tracing::warn!("{class}: Meta-data does not start with {AUTHENTICATOR_TAG} tag");
        return Ok(None);
    }
    let attr_set = vm.find_class(c"android/util/AttributeSet")?;
    let get_value = vm.method(
        attr_set,
        c"getAttributeValue",
        c"(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
        false,
    )?;
    let get_res = vm.method(
        attr_set,
        c"getAttributeResourceValue",
        c"(Ljava/lang/String;Ljava/lang/String;I)I",
        false,
    )?;
    let get_bool = vm.method(
        attr_set,
        c"getAttributeBooleanValue",
        c"(Ljava/lang/String;Ljava/lang/String;Z)Z",
        false,
    )?;
    let get_string = vm.method(res_class, c"getString", c"(I)Ljava/lang/String;", false)?;
    let ns = vm.new_string(ANDROID_NS)?;
    let attr = |vm: &Vm, name: &str| -> Result<JObject> { vm.new_string(name) };
    let type_name = attr(vm, "accountType")?;
    let type_ref = vm.call_int(
        parser,
        get_res,
        &[JValue { l: ns }, JValue { l: type_name }, JValue { i: 0 }],
        "AttributeSet.getAttributeResourceValue",
    )?;
    let account_type = if type_ref != 0 {
        let text = vm.call_object(
            res,
            get_string,
            &[JValue { i: type_ref }],
            "Resources.getString",
        )?;
        vm.string(text)?
    } else {
        let raw = vm.call_object(
            parser,
            get_value,
            &[JValue { l: ns }, JValue { l: type_name }],
            "AttributeSet.getAttributeValue",
        )?;
        vm.string(raw)?
    };
    let Some(account_type) = account_type.filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let mut ids = [0i32; 4];
    for (slot, name) in ids
        .iter_mut()
        .zip(["label", "icon", "smallIcon", "accountPreferences"])
    {
        let attr_name = attr(vm, name)?;
        *slot = vm.call_int(
            parser,
            get_res,
            &[JValue { l: ns }, JValue { l: attr_name }, JValue { i: 0 }],
            "AttributeSet.getAttributeResourceValue",
        )?;
    }
    let custom = attr(vm, "customTokens")?;
    let custom_tokens = vm.call_bool_with(
        parser,
        get_bool,
        &[JValue { l: ns }, JValue { l: custom }, JValue { z: 0 }],
        "AttributeSet.getAttributeBooleanValue",
    )?;
    let [label_id, icon_id, small_icon_id, prefs_id] = ids;
    Ok(Some(AuthenticatorXml {
        account_type,
        label_id,
        icon_id,
        small_icon_id,
        prefs_id,
        custom_tokens,
    }))
}

/// `Parcel.obtain()`, `fill`, `marshall()`, `recycle()`: the bytes `fill` wrote.
fn marshal(vm: &Vm, fill: impl FnOnce(JObject) -> Result<()>) -> Result<Vec<u8>> {
    let class = vm.find_class(c"android/os/Parcel")?;
    let obtain = vm.method(class, c"obtain", c"()Landroid/os/Parcel;", true)?;
    let marshall = vm.method(class, c"marshall", c"()[B", false)?;
    let recycle = vm.method(class, c"recycle", c"()V", false)?;
    let parcel = vm.call_static_object(class, obtain, &[], "Parcel.obtain")?;
    ensure!(!parcel.is_null(), "Parcel.obtain returned null");
    let bytes = fill(parcel).and_then(|()| {
        let array = vm.call_object(parcel, marshall, &[], "Parcel.marshall")?;
        vm.bytes(array)
    });
    vm.call_void(parcel, recycle, "Parcel.recycle")?;
    bytes
}
