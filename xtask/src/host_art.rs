// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host ART as an app process starts, for test stages that run Java on it (`xtask test native-load`, `xtask test parcel`): the converter's ART staged as an install lays it out (`stage_art`),
//! atl-app-launcher over the default property area atl-property-service writes (the broker's place), the Java pipeline's derived boot classpath, a test's Java compiled with the Java pipeline's JDK and d8.
//! atl-app-launcher is linked against the converter's libsigchain as `xtask native` links it (packages.rs), atl-property-service built plainly, both with cargo into <out>/cargo; the area from the converter's <out>/gen/build.prop.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use atl_layout::Layout;

use crate::user_qemu::UserQemu;
use crate::{arches, packages, runtimes, tree};

/// The boot classpath: the dex jars the Java pipeline's goal `platform-bootclasspath` built, one per line in BOOTCLASSPATH order (bp2ninja bootclasspath.go derives it as Soong's product config and derive_classpath do).
const BOOTCLASSPATH: &str = "bootclasspath.txt";
/// The class jars a test compiles against (javac's bootclasspath, d8's --lib): ART's core, framework, framework-location (android.location), framework-permission-s (android.safetycenter) and framework-connectivity-t (android.net.NetworkStats), each its own boot jar, the API the tests use.
/// The framework ones are header jars as dependents see them: turbine output after the module's jarjar rules (bp2ninja java.go javaHeaders, Soong compileJavaHeader).
const JAVAC_BOOT: [&str; 8] = [
    "device/core-oj/javac/core-oj.jar",
    "device/core-libart/javac/core-libart.jar",
    "device/framework-minus-apex/jarjar/turbine/framework.jar",
    "device/framework-location.impl/repackaged-jarjar/turbine/framework-location.jar",
    // no dependent module compiles against it, so no header jar exists: the class jar the dex is made from
    "device/framework-permission-s.impl/jarjar/framework-permission-s.jar",
    "device/framework-connectivity-t.impl/jarjar/framework-connectivity-t.jar",
    // WifiInfo implements framework-connectivity's TransportInfo, which javac must resolve
    "device/framework-connectivity.impl/jarjar/framework-connectivity.jar",
    "device/framework-wifi.impl/jarjar/framework-wifi.jar",
];
/// The property service binary, built by cargo into <out>/cargo (the launcher: packages.rs).
const PROPERTY_SERVICE: &str = "atl-property-service";
/// The launcher package and its executable.
const LAUNCHER: &str = "atl-app-launcher";
/// The launcher's options for a process with no binder driver ([`HostArt::launch`]): no AudioFlinger (atl-app-launcher args.rs `--no-audio-service`), the one service it serves at start that talks to the real servicemanager.
pub const NO_BINDER: &[&str] = &["--no-audio-service"];
/// Written by the converter (bp2ninja buildprop.go) when it builds with a release config.
pub const BUILD_PROP: &str = "gen/build.prop";
/// Where Android installs the ICU data ART's ICU opens (external/icu/icu4c/source/stubdata/Android.bp apex_icu.dat: prebuilt_etc of `icu*.dat`, sub_dir icu, in the com.android.i18n APEX).
const ICU_DATA: &str = "external/icu/icu4c/source/stubdata";

/// The staged ART and the tools around it.
#[derive(Clone)]
pub struct HostArt {
    pub art: PathBuf,
    /// The staged ART's library dir, every run's LD_LIBRARY_PATH (stage_art).
    pub lib_path: PathBuf,
    pub launcher: PathBuf,
    pub property_service: PathBuf,
    /// The converter's build.prop, the property service's input.
    pub build_prop: PathBuf,
    pub boot: Vec<PathBuf>,
    /// [`HostArt::use_boot_image`] ran: art_command boots from the image.
    image: bool,
    javac_boot: Vec<PathBuf>,
    /// The Java pipeline's d8 (a script running r8.jar with the JDK on PATH) and the JDK.
    pub d8: PathBuf,
    pub jdk: PathBuf,
    /// The build directory's cargo target dir: launcher, property service, test libraries.
    pub cargo: PathBuf,
    pub verbose: bool,
    /// atl-property-service `--linear-tier` for [`HostArt::compile`]'s area (a gate's break); None = the probed tier.
    pub linear_tier: Option<&'static str>,
}

/// One ART run's result.
pub struct ArtRun {
    pub ok: bool,
    /// The exit status; None when a signal ended the process.
    pub code: Option<i32>,
    /// The signal that ended the process, if one did.
    pub signal: Option<i32>,
    pub status: String,
    pub stdout: String,
    pub stderr: String,
}

impl ArtRun {
    /// Why the run ended badly: ART's / liblog's fatal line, else the last stderr line, plus the exit status.
    pub fn failure(&self) -> String {
        let fatal = self
            .stderr
            .lines()
            .find(|l| l.contains(" F ") || l.contains("FATAL") || l.contains("Abort message"))
            .or_else(|| self.stderr.lines().rfind(|l| !l.trim().is_empty()))
            .unwrap_or("(no stderr)");
        format!("{} [{}]", fatal.trim(), self.status)
    }
}

/// A compiled test: its dex and the property area every run uses.
pub struct JavaFixture {
    pub dex: PathBuf,
    /// The property-area variable as atl-property-service printed it: (name, the area it wrote).
    pub area: (String, String),
    /// The test's work dir (ANDROID_DATA = <work>/data).
    pub work: PathBuf,
}

/// The boot classpath list the Java pipeline wrote into `java_out` (BOOTCLASSPATH); absent when its goal `platform-bootclasspath` was not built or a jar on it could not be.
/// The converter writes the list from declared dex paths, not from built outputs, so a jar the failed build never made can be listed: every listed jar must exist, and the error names those that do not.
fn boot_jars(java_out: &Path) -> Result<Vec<PathBuf>> {
    let file = java_out.join(BOOTCLASSPATH);
    let text = std::fs::read_to_string(&file).with_context(|| {
        format!(
            "reading {}: build goal platform-bootclasspath (cargo xtask native --out {} platform-bootclasspath)",
            file.display(),
            java_out.display()
        )
    })?;
    let jars: Vec<PathBuf> = text
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect();
    let missing: Vec<String> = jars
        .iter()
        .filter(|j| !j.is_file())
        .map(|j| j.display().to_string())
        .collect();
    ensure!(
        missing.is_empty(),
        "{} lists {} jar(s) that were not built; rebuild platform-bootclasspath: {}",
        file.display(),
        missing.len(),
        missing.join(", ")
    );
    Ok(jars)
}

fn prebuilt_host_tools(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let arches = arches::load(root)?;
    let (build, row) = arches::build_machine(root, &arches)?;
    let os = row
        .host
        .as_ref()
        .and_then(|h| h.soong_prebuilt_os.as_deref())
        .with_context(|| {
            format!("build machine {build}: no prebuilt host tools (no prebuilt JDK or host ART)")
        })?;
    let layout = Layout::of(root)?;
    let jdk = crate::deps::aosp_project(root, "jdk")?;
    let (jdk, build_tools) = arches::java_tools(&tree::shared_tree(&layout), os, &jdk);
    Ok((jdk, build_tools))
}

/// The named prebuilt build tool for the build machine, from AOSP's pinned `prebuilts/build-tools/<PrebuiltOS>/bin`.
pub fn build_tool(root: &Path, name: &str) -> Result<PathBuf> {
    let (_, build_tools) = prebuilt_host_tools(root)?;
    let tool = build_tools.join(name);
    ensure!(tool.is_file(), "missing input {}", tool.display());
    Ok(tool)
}

/// The Java pipeline's d8 in `java_out` and the prebuilt JDK of the build machine (its arches.toml `soong_prebuilt_os`): both run here, whichever host the runtime is for; not checked to exist.
pub fn java_tools(root: &Path, java_out: &Path) -> Result<(PathBuf, PathBuf)> {
    let (jdk, _) = prebuilt_host_tools(root)?;
    Ok((java_out.join("host/bin/d8"), jdk))
}

impl HostArt {
    /// Stages the converter's ART of build dir `out` into `<out>/<stage>` and checks every input exists; `java_out` = the Java pipeline build dir (default: this checkout's build dir, see `xtask out`).
    /// `property_service` = the built atl-property-service (`build_property_service`, or the gate build record); HostArt builds nothing itself.
    pub fn new(
        root: &Path,
        host: &str,
        java_out: Option<&Path>,
        out: &Path,
        stage: &str,
        property_service: &Path,
        verbose: bool,
    ) -> Result<Self> {
        let arches = arches::load(root)?;
        let arch = arches::host(&arches, host)?.arch;
        let layout = Layout::of(root)?;
        let java_out = crate::out::out_dir(root, java_out)?;
        let (d8, jdk) = java_tools(root, &java_out)?;
        let art = out.join(stage);
        let lib_path = crate::timing::phase("host art: stage ART", || {
            stage_art(out, &art, &tree::shared_tree(&layout), arch.pointer_bits)
        })?;
        let h = HostArt {
            art,
            lib_path,
            launcher: packages::bin(root, out, LAUNCHER, LAUNCHER)?,
            property_service: property_service.to_owned(),
            build_prop: out.join(BUILD_PROP),
            boot: boot_jars(&java_out)?,
            image: false,
            javac_boot: javac_boot(&java_out),
            d8,
            jdk,
            cargo: out.join("cargo"),
            verbose,
            linear_tier: None,
        };
        for p in [&h.build_prop, &h.d8, &h.jdk]
            .into_iter()
            .chain(&h.boot)
            .chain(&h.javac_boot)
        {
            ensure!(p.exists(), "missing input {}", p.display());
        }
        Ok(h)
    }

    /// Generates the boot image of the current boot classpath (goals `dex2oat`, `profman`) into the stage and boots every later [`Self::art_command`] from it, as AOSP's zygote does; `host` = this runtime's host, `out` = the gate's build dir.
    /// Only the zygote: direct launches stay imageless until apps fork from it (they would each map and relocate the image themselves).
    /// A later `boot` push (a fixture jar) is a suffix ART opens without the image, as a boot classpath longer than the image's.
    pub fn use_boot_image(&mut self, root: &Path, out: &Path, host: &str) -> Result<()> {
        let arches = arches::load(root)?;
        let (build, _) = arches::build_machine(root, &arches)?;
        let row = arches::host(&arches, host)?;
        // dex2oat holds only its own host's codegen backend (artplugin.go codegenArches): a cross host's image is written by that host's dex2oat, emulated here
        let emulator = (row.arch_name != build)
            .then(|| UserQemu::of(root, &row))
            .transpose()
            .with_context(|| format!("boot image for {host}"))?;
        let target = ImageTarget {
            isa: row.arch_name,
            features: row.host.isa.as_deref(),
            emulator,
        };
        let inputs = ProfileInputs::of(root)?;
        crate::timing::phase("host art: boot image", || {
            boot_image(out, &target, &self.art, &self.lib_path, &self.boot, &inputs)
        })?;
        self.image = true;
        Ok(())
    }

    /// Compiles every .java below `java` into `work` (rebuilt every run: a few seconds, no staleness logic to get wrong) and writes the default property area there.
    pub fn compile(&self, java: &Path, work: &Path) -> Result<JavaFixture> {
        let dex = compile_dex(&self.jdk, &self.d8, &self.javac_boot, java, work)?;
        std::fs::create_dir_all(work.join("data"))?;
        Ok(JavaFixture {
            dex,
            area: self.property_area(&work.join("properties"))?,
            work: work.to_path_buf(),
        })
    }

    /// The broker's step: the default property area written into `dir`, as (variable, path) the way atl-property-service prints it (NAME=path).
    pub fn property_area(&self, dir: &Path) -> Result<(String, String)> {
        let printed = output(
            Command::new(&self.property_service)
                .arg("--build-prop")
                .arg(&self.build_prop)
                .arg("--out")
                .arg(dir)
                .args(self.linear_tier.iter().flat_map(|t| ["--linear-tier", t])),
            "atl-property-service",
        )?;
        printed
            .trim()
            .split_once('=')
            .map(|(n, v)| (n.to_owned(), v.to_owned()))
            .with_context(|| format!("atl-property-service printed {printed:?}, not NAME=path"))
    }

    /// `class args` from `fixture`'s dex, started by the launcher with the property-area variable set to `area` and the extra VM options `vm`, as a process with no binder driver (no binderd: a caller that has one spawns [`Self::command`] itself).
    /// So with [`NO_BINDER`]: the launcher's AudioFlinger registers with AudioService over binder at start (atl-audioflinger dispatcher.rs), and libbinder's ProcessState aborts a process whose driver does not open (ProcessState.cpp `EXPECT_BINDER_OPEN_SUCCESS`, as on Android).
    pub fn launch(
        &self,
        fixture: &JavaFixture,
        area: &str,
        vm: &[&str],
        class: &str,
        args: &[String],
    ) -> Result<ArtRun> {
        self.run(&mut self.command_with(NO_BINDER, fixture, area, vm, class, args))
    }

    /// Runs `cmd` (an `art_command`) to its end.
    pub fn run(&self, cmd: &mut Command) -> Result<ArtRun> {
        let out = cmd
            .output()
            .with_context(|| format!("running {:?}", cmd.get_program()))?;
        Ok(self.result(&format!("{cmd:?}"), out))
    }

    /// `launch`'s command, for a caller that spawns it itself (through binderd's harness); its stdout and stderr piped for `finish`.
    pub fn command(
        &self,
        fixture: &JavaFixture,
        area: &str,
        vm: &[&str],
        class: &str,
        args: &[String],
    ) -> Command {
        self.command_with(&[], fixture, area, vm, class, args)
    }

    /// `command` with the launcher's own options (`--...`, atl-app-launcher args.rs), which it reads before its VM options.
    pub fn command_with(
        &self,
        launcher: &[&str],
        fixture: &JavaFixture,
        area: &str,
        vm: &[&str],
        class: &str,
        args: &[String],
    ) -> Command {
        let mut cmd = self.art_command(
            &self.launcher,
            launcher,
            &fixture.work.join("data"),
            (&fixture.area.0, area),
        );
        cmd.args(vm)
            .arg("-cp")
            .arg(&fixture.dex)
            .arg(class)
            .args(args);
        cmd
    }

    /// The host's dex2oat (build dir `out`) under `emulator`, against the boot image [`Self::use_boot_image`] placed, as artd runs it for an app's dex: the caller appends the instruction-set, filter and file arguments.
    pub fn app_dex2oat(&self, out: &Path, emulator: &UserQemu, data: &Path) -> Command {
        let locations: Vec<String> = self.boot.iter().map(|j| boot_location(j)).collect();
        let mut cmd = emulator.command(&out.join(DEX2OAT), &self.lib_path);
        cmd.env("ANDROID_ROOT", &self.art)
            .env("ANDROID_ART_ROOT", self.art.join("com.android.art"))
            .env("ANDROID_I18N_ROOT", self.art.join("com.android.i18n"))
            .env("ANDROID_TZDATA_ROOT", self.art.join("com.android.tzdata"))
            .env("ANDROID_DATA", data)
            .env("ANDROID_LOG_TAGS", "*:e")
            .env("BOOTCLASSPATH", join_paths(&self.boot))
            .arg("--runtime-arg")
            .arg(format!("-Xbootclasspath-locations:{}", locations.join(":")));
        cmd
    }

    /// `exe` (a loader of the launcher package: atl-app-launcher, atl-installer) on this ART: `own` (the exe's own `--...` options, read before its VM options), then the boot classpath options (the caller appends the rest), the runtime's environment, `area` = (variable, path) of the property area, `data` = ANDROID_DATA.
    pub fn art_command(
        &self,
        exe: &Path,
        own: &[&str],
        data: &Path,
        area: (&str, &str),
    ) -> Command {
        let boot = join_paths(&self.boot);
        let mut cmd = Command::new(exe);
        cmd.args(own);
        if self.image {
            // AOSP's form: init exports BOOTCLASSPATH (derive_classpath.cpp WriteClasspathExports -> init.rc `load_exports /data/system/environ/classpath`), no -Xbootclasspath
            // -> ART's default image location (parsed_options.cc: BOOTCLASSPATH env, GetDefaultBootImageLocation) = boot_image's <ANDROID_ROOT>/framework/boot.art.
            // Locations = the image's dex locations (the jars sit in the build dir here, at /system/framework on a device).
            cmd.env("BOOTCLASSPATH", &boot).arg(format!(
                "-Xbootclasspath-locations:{}",
                self.boot
                    .iter()
                    .map(|j| boot_location(j))
                    .collect::<Vec<_>>()
                    .join(":")
            ));
        } else {
            // explicit -Xbootclasspath also turns off the default image location (parsed_options.cc use_default_bootclasspath) -> imageless
            cmd.arg(format!("-Xbootclasspath:{boot}"))
                .arg(format!("-Xbootclasspath-locations:{boot}"));
        }
        cmd.arg("-Xnoimage-dex2oat")
            .env("ANDROID_ROOT", &self.art)
            .env("ANDROID_ART_ROOT", self.art.join("com.android.art"))
            .env("ANDROID_I18N_ROOT", self.art.join("com.android.i18n"))
            .env("ANDROID_TZDATA_ROOT", self.art.join("com.android.tzdata"))
            .env("ANDROID_DATA", data)
            .env("LD_BIND_NOW", "1")
            .env("LD_LIBRARY_PATH", &self.lib_path)
            .env(area.0, area.1)
            // liblog's minimum priority INFO: libbase InitLogging (ART's runtime start) reads it into __android_log_set_minimum_priority, so liblog itself refuses VERBOSE
            .env("ANDROID_LOG_TAGS", "*:i")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd
    }

    /// The result of a `command` the caller spawned; `what` = that command as printed (`{cmd:?}`), for --verbose.
    pub fn finish(&self, what: &str, child: std::process::Child) -> Result<ArtRun> {
        let out = child
            .wait_with_output()
            .with_context(|| format!("waiting for {}", self.launcher.display()))?;
        Ok(self.result(what, out))
    }

    fn result(&self, what: &str, out: std::process::Output) -> ArtRun {
        let run = ArtRun {
            ok: out.status.success(),
            code: out.status.code(),
            signal: std::os::unix::process::ExitStatusExt::signal(&out.status),
            status: out.status.to_string(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        if self.verbose {
            println!("---- {what} -> {}", run.status);
            println!("{}{}", run.stdout, run.stderr);
        }
        run
    }
}

/// The javac / d8 class jars below the Java pipeline's build dir `java_out` ([`JAVAC_BOOT`]).
fn javac_boot(java_out: &Path) -> Vec<PathBuf> {
    JAVAC_BOOT.iter().map(|j| java_out.join(j)).collect()
}

/// Every .java below `java` compiled against `boot` with the JDK `jdk` and the Java pipeline's `d8`, into `work` (removed first: no staleness logic); the dex file.
fn compile_dex(
    jdk: &Path,
    d8: &Path,
    boot: &[PathBuf],
    java: &Path,
    work: &Path,
) -> Result<PathBuf> {
    if work.exists() {
        std::fs::remove_dir_all(work)?;
    }
    let classes = work.join("classes");
    std::fs::create_dir_all(&classes)?;
    let mut sources = Vec::new();
    collect(java, "java", &mut sources)?;
    let jdk_bin = jdk.join("bin");
    exec(
        Command::new(jdk_bin.join("javac"))
            .args([
                "-source",
                "8",
                "-target",
                "8",
                "-Xlint:-options",
                "-bootclasspath",
            ])
            .arg(join_paths(boot))
            .arg("-d")
            .arg(&classes)
            .args(&sources),
        "javac",
    )?;
    let jar = work.join("classes.jar");
    exec(
        Command::new(jdk_bin.join("jar"))
            .arg("cf")
            .arg(&jar)
            .arg("-C")
            .arg(&classes)
            .arg("."),
        "jar",
    )?;
    let dex = work.join("dex");
    std::fs::create_dir_all(&dex)?;
    let path = std::env::join_paths(std::iter::once(jdk_bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;
    // installed executable by the Java pipeline (a bash script running r8.jar with the JDK on PATH)
    let mut cmd = Command::new(d8);
    cmd.env("PATH", path);
    for lib in boot {
        cmd.arg("--lib").arg(lib);
    }
    exec(cmd.arg("--output").arg(&dex).arg(&jar), "d8")?;
    Ok(dex.join("classes.dex"))
}

/// The api-impl sources in the repo (AGENTS Languages: the Java ART requires of us, and forwarders): the installer's ParsingPackageUtils.Callback.
const API_IMPL_SRC: &str = "java/api-impl";
/// Where `xtask native` puts the api-impl dex below a build dir; the installer VM's class path (`-Djava.class.path`).
const API_IMPL: &str = "api-impl";

/// The api-impl dex of build dir `out` ([`build_api_impl`]).
pub fn api_impl_dex(out: &Path) -> PathBuf {
    out.join(API_IMPL).join("dex/classes.dex")
}

/// `xtask native`'s api-impl step: [`API_IMPL_SRC`] compiled against the Java pipeline's framework of `out` into [`api_impl_dex`]. None when `out` holds no framework header jar (the goals built no Java), so there is nothing to compile against.
pub fn build_api_impl(root: &Path, out: &Path) -> Result<Option<PathBuf>> {
    let boot = javac_boot(out);
    if !boot.iter().all(|j| j.is_file()) {
        return Ok(None);
    }
    let (d8, jdk) = java_tools(root, out)?;
    compile_dex(
        &jdk,
        &d8,
        &boot,
        &root.join(API_IMPL_SRC),
        &out.join(API_IMPL),
    )
    .map(Some)
}

/// The device modules of the build dir's current graph (graph.json `artifacts."device/<module>"`): a module dir below `<out>/device` that is not one holds outputs of an earlier goal set (a long-lived or reflinked build dir keeps them), which no run or install may carry.
pub fn graph_device_modules(out: &Path) -> Result<std::collections::BTreeSet<String>> {
    let file = out.join("graph.json");
    let text =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let graph: serde_json::Value =
        serde_json::from_str(&text).with_context(|| file.display().to_string())?;
    Ok(graph["artifacts"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, _)| k.strip_prefix("device/").map(str::to_owned))
        .collect())
}

/// The shared libraries every runtime run's library path holds, as [`stage_art`] links them into its lib dir: each `<out>/device/<module>/*.so` of a module in the current graph ([`graph_device_modules`]), plus the provided libraries built outside the tree ([`provided_lib_dirs`]).
pub fn runtime_libs(out: &Path) -> Result<Vec<PathBuf>> {
    let mut libs = Vec::new();
    let current = graph_device_modules(out)?;
    for module in std::fs::read_dir(out.join("device"))? {
        let module = module?.path();
        if !module.is_dir()
            || !module
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| current.contains(n))
        {
            continue;
        }
        for f in std::fs::read_dir(&module)? {
            let f = f?.path();
            if f.extension().is_some_and(|e| e == "so") && f.is_file() {
                libs.push(f);
            }
        }
    }
    for provider in provided_lib_dirs(out)? {
        for f in std::fs::read_dir(&provider)? {
            let f = f?.path();
            let name = f.file_name().context("a file name")?;
            // the soname file (libatl_bionic.so.0.0.0) is what DT_NEEDED names
            if name.to_string_lossy().contains(".so") && f.is_file() {
                libs.push(f);
            }
        }
    }
    Ok(libs)
}

/// The lib dirs of the providers `xtask native` built outside the tree: `<out>/crates/<crate>/lib`, `<out>/upstream/<name>/prefix/lib`.
fn provided_lib_dirs(out: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for (parent, sub) in [("crates", "lib"), ("upstream", "prefix/lib")] {
        let Ok(entries) = std::fs::read_dir(out.join(parent)) else {
            continue;
        };
        for e in entries {
            let d = e?.path().join(sub);
            if d.is_dir() {
                dirs.push(d);
            }
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// The time zone module's source dir, relative to the AOSP tree: the APEX inputs of system/timezone (its sparse keep-set in sources.toml).
const TZDATA_ROOT: &str = "system/timezone/output_data";

/// com.android.tzdata's files as its APEX installs them (output_data/Android.bp `prebuilt_etc`): source relative to TZDATA_ROOT, target relative to the module root.
/// libcore and ICU read `etc/tz/versioned/<format>/` (TimeZoneDataFiles.java, IcuRegistration.cpp); bionic reads `etc/tz/tzdata`.
const TZDATA_FILES: [(&str, &str); 18] = [
    ("iana/tzdata", "etc/tz/tzdata"),
    ("version/tz_version", "etc/tz/tz_version"),
    (
        "versioned/8/version/tz_version",
        "etc/tz/versioned/8/tz_version",
    ),
    ("iana/tzdata", "etc/tz/versioned/8/tzdata"),
    ("android/tzlookup.xml", "etc/tz/versioned/8/tzlookup.xml"),
    (
        "android/telephonylookup.xml",
        "etc/tz/versioned/8/telephonylookup.xml",
    ),
    (
        "icu_overlay/zoneinfo64.res",
        "etc/tz/versioned/8/icu/zoneinfo64.res",
    ),
    (
        "icu_overlay/metaZones.res",
        "etc/tz/versioned/8/icu/metaZones.res",
    ),
    (
        "icu_overlay/timezoneTypes.res",
        "etc/tz/versioned/8/icu/timezoneTypes.res",
    ),
    (
        "icu_overlay/windowsZones.res",
        "etc/tz/versioned/8/icu/windowsZones.res",
    ),
    ("version/tz_version", "etc/tz/versioned/9/tz_version"),
    ("iana/tzdata", "etc/tz/versioned/9/tzdata"),
    ("android/tzlookup.xml", "etc/tz/versioned/9/tzlookup.xml"),
    (
        "android/telephonylookup.xml",
        "etc/tz/versioned/9/telephonylookup.xml",
    ),
    (
        "icu_overlay/zoneinfo64.res",
        "etc/tz/versioned/9/icu/zoneinfo64.res",
    ),
    (
        "icu_overlay/metaZones.res",
        "etc/tz/versioned/9/icu/metaZones.res",
    ),
    (
        "icu_overlay/timezoneTypes.res",
        "etc/tz/versioned/9/icu/timezoneTypes.res",
    ),
    (
        "icu_overlay/windowsZones.res",
        "etc/tz/versioned/9/icu/windowsZones.res",
    ),
];

/// libnativeloader's public list: the pinned AOSP file (relative to the AOSP tree) and its link under the staged ART root, where libnativeloader reads it (`root_dir() + "/etc/public.libraries.txt"`, ANDROID_ROOT = the stage).
/// Inert until LN7: the Linux branch of native_loader.cpp never reads it (LN6-3).
/// Staged as a regular file ([`staged_public_list`]): libnativeloader reads it O_NOFOLLOW (public_libraries.cpp ReadConfig -> ReadFileToString), so a link aborts the zygote with ELOOP.
pub const PUBLIC_LIBRARIES: (&str, &str) = (
    "system/core/rootdir/etc/public.libraries.android.txt",
    "etc/public.libraries.txt",
);

/// The pinned public list's sonames no native-bridge guest provides yet, with the slice that provides each (LN6-3). Dropped from the staged list (manager D1 (a), 2026-12-02): one list serves the host
/// preload (the Android-branch zygote aborts on the first host miss) and the guest link (app namespaces share its names with the guest `default`), and an app sees `not found` either way.
/// A provider slice deletes its row with its red. A reason names its slice, or says none is assigned.
pub const PUBLIC_UNPROVIDED: [(&str, &str); 11] = [
    ("libamidi.so", "AMidi, media NDK: no slice assigned"),
    ("libbinder_ndk.so", "binder NDK: no slice assigned"),
    ("libcamera2ndk.so", "camera NDK: no slice assigned"),
    (
        "libclang_rt.hwasan-aarch64-android.so",
        "hwasan runtime (`64 nopreload`), sanitizer builds only: no slice assigned",
    ),
    (
        "libicu.so",
        "ICU, APEX com.android.i18n: first APEX provider slice (LN6 r3)",
    ),
    (
        "libicui18n.so",
        "ICU, APEX com.android.i18n: first APEX provider slice (LN6 r3)",
    ),
    (
        "libicuuc.so",
        "ICU, APEX com.android.i18n: first APEX provider slice (LN6 r3)",
    ),
    (
        "libneuralnetworks.so",
        "NNAPI (`nopreload`): no slice assigned",
    ),
    ("libRS.so", "RenderScript: no slice assigned"),
    (
        "libsync.so",
        "AOSP libsync, GL fence path: no slice assigned",
    ),
    (
        "libwebviewchromium_plat_support.so",
        "WebView platform support: no slice assigned",
    ),
];

/// The staged public list: the pinned file's lines minus the rows of [`PUBLIC_UNPROVIDED`], comments and options kept.
pub fn staged_public_list(pinned: &str) -> String {
    pinned
        .lines()
        .filter(|l| {
            l.split_whitespace()
                .next()
                .is_none_or(|s| !PUBLIC_UNPROVIDED.iter().any(|(n, _)| *n == s))
        })
        .map(|l| format!("{l}\n"))
        .collect()
}

/// The public list's `libstdc++.so` row: the shared libc++ runtime (runtimes `SHARED_LIBCXX`, pass 2) provides it, no device module does.
const PUBLIC_RUNTIME_ROW: &str = "libstdc++";

/// The modules behind the staged public list's rows (soname minus `.so`, module dir `device/<module>/<soname>`): what ART preloads, so a build dir that gates on ART builds them.
/// Rows the runtimes build (`SYSROOT_MODULES`, [`PUBLIC_RUNTIME_ROW`]) are not device modules and are left out.
pub fn public_library_modules(root: &Path) -> Result<Vec<String>> {
    let path = tree::build_file(root, PUBLIC_LIBRARIES.0)?;
    let pinned =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(staged_public_list(&pinned)
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().next())
        .filter_map(|s| s.strip_suffix(".so"))
        .filter(|m| *m != PUBLIC_RUNTIME_ROW && !runtimes::SYSROOT_MODULES.contains(m))
        .map(str::to_owned)
        .collect())
}

/// The programs of `$ANDROID_ART_ROOT/bin` (below `<out>/device`): art_exec and what it starts for `atl-artd`.
const ART_PROGRAMS: [&str; 3] = ["art_exec/art_exec", "dex2oat/dex2oat64", "profman/profman"];

/// Stages the converter's ART in `out` as an ART root at `art`, laid out as Android installs it and rebuilt every run (links only); returns its library dir.
/// - lib<64|"">: every shared library the converter linked (<out>/device/*/*.so), one dir as Android's APEX lib dirs. The build tree has none: the launcher dlopens libnativehelper, libnativehelper libart.so and libcore System.loadLibrary's libjavacore by name, found on Android through the linker's default search path, here through LD_LIBRARY_PATH.
///   Plus the provided libraries built outside the tree (<out>/crates/*/lib, <out>/upstream/*/prefix/lib: libatl_bionic as libc, BoringSSL), installed beside them as Android installs libc: converter outputs carry no runpath (runpath_gate), so this dir is the only place their needs are found. System providers stay in the distro's default path.
///   libhwui dlopens libandroid by name too (HardwareBufferHelpers, HardwareRenderer, HintSessionWrapper), with no DT_NEEDED on it, so no dependency closure builds it: required here.
/// - com.android.art -> the root (ANDROID_ART_ROOT); com.android.i18n/etc/icu/<ICU_DATA's icu*.dat>; com.android.tzdata/<TZDATA_FILES>.
/// - bin/<[`ART_PROGRAMS`]>: what artd execs below ANDROID_ART_ROOT, each where the build has it.
/// - etc/security/cacerts -> /system/etc/security/cacerts (dangling outside the sandbox): Conscrypt's system CA dir is `$ANDROID_ROOT/etc/security/cacerts` when no APEX one exists; atld writes /system's from the distro bundle.
pub fn stage_art(out: &Path, art: &Path, tree: &Path, pointer_bits: u32) -> Result<PathBuf> {
    let device = out.join("device");
    for module in ["libart", "libnativehelper", "libandroid"] {
        ensure!(
            device.join(module).join(format!("{module}.so")).is_file(),
            "no {module} in {}: build it with `xtask native ... libart libnativehelper libjavacore libopenjdk libicu_jni libandroid_runtime libandroid`",
            out.display()
        );
    }
    if art.exists() {
        std::fs::remove_dir_all(art)?;
    }
    let lib = art.join(if pointer_bits == 64 { "lib64" } else { "lib" });
    let icu = art.join("com.android.i18n/etc/icu");
    for d in [
        &lib,
        &icu,
        &art.join("com.android.tzdata"),
        &art.join("etc/security"),
    ] {
        std::fs::create_dir_all(d)?;
    }
    let link = |target: &Path, at: &Path| {
        std::os::unix::fs::symlink(target, at)
            .with_context(|| format!("linking {} -> {}", at.display(), target.display()))
    };
    link(Path::new("."), &art.join("com.android.art"))?;
    link(
        Path::new(atl_android_paths::SYSTEM_CACERTS),
        &art.join("etc/security/cacerts"),
    )?;
    let (public, public_at) = PUBLIC_LIBRARIES;
    let public_src = tree.join(public);
    ensure!(
        public_src.is_file(),
        "no {public} in {}: fetch system/core",
        tree.display()
    );
    std::fs::write(
        art.join(public_at),
        staged_public_list(&std::fs::read_to_string(&public_src)?),
    )?;
    for f in runtime_libs(out)? {
        let name = f.file_name().context("a file name")?;
        link(&f, &lib.join(name))?;
    }
    let bin = art.join("bin");
    std::fs::create_dir_all(&bin)?;
    for program in ART_PROGRAMS {
        let built = device.join(program);
        if built.is_file() {
            link(&built, &bin.join(built.file_name().context("a file name")?))?;
        }
    }
    let mut data = 0;
    for f in std::fs::read_dir(tree.join(ICU_DATA))? {
        let f = f?.path();
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if name.starts_with("icu") && name.ends_with(".dat") {
            link(&f, &icu.join(name))?;
            data += 1;
        }
    }
    ensure!(data > 0, "no icu*.dat in {}", tree.join(ICU_DATA).display());
    let tzdata = tree.join(TZDATA_ROOT);
    for (src, dst) in TZDATA_FILES {
        let (from, at) = (tzdata.join(src), art.join("com.android.tzdata").join(dst));
        ensure!(
            from.is_file(),
            "no {src} in {}: fetch system/timezone",
            tzdata.display()
        );
        if let Some(dir) = at.parent() {
            std::fs::create_dir_all(dir)?;
        }
        link(&from, &at)?;
    }
    Ok(lib)
}

/// The converter's dex2oat (goal `dex2oat`), built for the ATL host.
const DEX2OAT: &str = "device/dex2oat/dex2oat64";
/// The converter's profman (goal `profman`): writes the binary profile the image is compiled by.
const PROFMAN: &str = "device/profman/profman";
/// Where the boot image is generated, per ISA, under the build dir; reused while its inputs are unchanged ([`BOOT_IMAGE_STAMP`]).
const BOOT_IMAGE: &str = "boot-image";
const BOOT_IMAGE_STAMP: &str = "inputs.txt";
/// The AOSP files (tree-relative) Soong builds the framework image by (dexpreopt_bootjars.go bootImageProfileRuleCommon: the text profiles, concatenated; dexpreopt_config.go: the framework config's preloaded list).
const BOOT_PROFILE_TEXTS: [&str; 3] = [
    "art/build/boot/boot-image-profile.txt",
    "frameworks/base/boot/boot-image-profile.txt",
    "frameworks/base/boot/boot-image-profile-extra.txt",
];
const DIRTY_IMAGE_OBJECTS: &str = "frameworks/base/config/dirty-image-objects";
const PRELOADED_CLASSES: &str = "frameworks/base/config/preloaded-classes";

/// [`BOOT_PROFILE_TEXTS`] and the two class lists, as the build reads them.
struct ProfileInputs {
    texts: Vec<PathBuf>,
    dirty_objects: PathBuf,
    preloaded: PathBuf,
}

impl ProfileInputs {
    fn of(root: &Path) -> Result<Self> {
        Ok(ProfileInputs {
            texts: BOOT_PROFILE_TEXTS
                .iter()
                .map(|f| tree::build_file(root, f))
                .collect::<Result<_>>()?,
            dirty_objects: tree::build_file(root, DIRTY_IMAGE_OBJECTS)?,
            preloaded: tree::build_file(root, PRELOADED_CLASSES)?,
        })
    }

    fn files(&self) -> impl Iterator<Item = &PathBuf> {
        self.texts
            .iter()
            .chain([&self.dirty_objects, &self.preloaded])
    }
}

/// The image's staleness key: each command's arguments, then path, size, mtime of each file they read.
fn image_stamp<'a>(cmds: &[&Command], files: impl Iterator<Item = &'a PathBuf>) -> Result<String> {
    let mut stamp = String::new();
    for cmd in cmds {
        stamp.push_str(&format!("{:?}\n", cmd.get_args().collect::<Vec<_>>()));
    }
    for f in files {
        let m = std::fs::metadata(f).with_context(|| format!("stat {}", f.display()))?;
        let mtime = m.modified()?.duration_since(std::time::UNIX_EPOCH)?;
        stamp.push_str(&format!(
            "{} {} {}\n",
            f.display(),
            m.len(),
            mtime.as_nanos()
        ));
    }
    Ok(stamp)
}

/// A boot jar's location as the device and atld name it, `/system/framework/<file name>` (atld mounts each boot jar there): the image's dex locations, which ART matches against -Xbootclasspath-locations.
fn boot_location(jar: &Path) -> String {
    let name = jar.file_name().unwrap_or_default().to_string_lossy();
    format!("{}/{name}", atl_android_paths::SYSTEM_FRAMEWORK)
}

/// What a boot image is generated for.
struct ImageTarget<'a> {
    /// ART's name of the instruction set: the image's dir name.
    isa: &'a str,
    /// The host's isa (arches.toml), in the form ART's feature parser takes: code in the image uses nothing the host lacks. None: the ISA's default.
    features: Option<&'a str>,
    /// Runs the host's dex2oat; None: it runs here.
    emulator: Option<UserQemu>,
}

/// Generates the boot image of `boot` for `target` (cached under `<out>/boot-image/<isa>`) and links it as `<art>/framework/<isa>`: ART's prebuilt primary boot image dir (file_utils.cc GetDefaultBootImageLocationSafe -> `<ANDROID_ROOT>/framework/boot.art`, ISA dir per image_space.cc FindImageFilenameImpl).
/// The APEX-data path ART checks first (`/data/misc/apexdata/com.android.art/dalvik-cache`) is odrefresh's on-device output, not a build-time image's.
/// Flags = Soong dexpreopt_bootjars.go buildBootImageVariant; Xms/Xmx = default_art_config.mk dalvik.vm.image-dex2oat-Xms/Xmx 64m.
/// Compiled by the boot profile ([`ProfileInputs`]) into one image over every boot jar; an image that holds no compiled code is refused ([`isa_gate::oat_compiled`]).
/// Do not raise Xmx: the region space is 2 x Xmx (heap.cc RegionSpace::CreateMemMap(capacity_ * 2)) mapped low_4gb (region_space.cc) -> 2g = 4 GiB aborts.
fn boot_image(
    out: &Path,
    target: &ImageTarget<'_>,
    art: &Path,
    lib: &Path,
    boot: &[PathBuf],
    inputs: &ProfileInputs,
) -> Result<()> {
    let isa = target.isa;
    let (dex2oat, profman) = (out.join(DEX2OAT), out.join(PROFMAN));
    for (tool, goal) in [(&dex2oat, "dex2oat"), (&profman, "profman")] {
        ensure!(
            tool.is_file(),
            "no {}: build goal {goal} (cargo xtask native ... {goal})",
            tool.display()
        );
    }
    let dir = out.join(BOOT_IMAGE).join(isa);
    // parallel gates stage at once: one generates under the lock into <isa>.tmp, renamed into place -> no gate sees a half-written image
    let tmp = dir.with_extension("tmp");
    std::fs::create_dir_all(out.join(BOOT_IMAGE))?;
    let lock_path = dir.with_extension("lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    let _lock = atl_flock::Flock::take(lock_file, atl_flock::Mode::Exclusive)
        .with_context(|| format!("flock {}", lock_path.display()))?;
    // ANDROID_ROOT / --android-root: an empty dir, as Soong's out/empty (the image reads nothing from it)
    let (data, empty) = (tmp.join("data"), tmp.join("empty"));
    let on_host = |tool: &Path| match &target.emulator {
        Some(e) => e.command(tool, lib),
        None => {
            let mut c = Command::new(tool);
            c.env("LD_LIBRARY_PATH", lib);
            c
        }
    };
    // a subdir: place_boot_image links only the files of the image dir itself
    let profile_dir = tmp.join("profile");
    let (text, profile) = (
        profile_dir.join("boot-image-profile.txt"),
        profile_dir.join("boot.prof"),
    );
    let mut profman_cmd = on_host(&profman);
    profman_cmd
        .env("ANDROID_LOG_TAGS", "*:e")
        .arg("--output-profile-type=boot")
        .arg(format!("--create-profile-from={}", text.display()));
    for j in boot {
        profman_cmd.arg(format!("--apk={}", j.display()));
    }
    for j in boot {
        profman_cmd.arg(format!("--dex-location={}", boot_location(j)));
    }
    profman_cmd.arg(format!("--reference-profile-file={}", profile.display()));
    let mut cmd = on_host(&dex2oat);
    cmd.env("ANDROID_ROOT", &empty)
        .env("ANDROID_DATA", &data)
        .env("ANDROID_LOG_TAGS", "*:e")
        // Soong's first flag too: without it the oat header keeps the whole command line (the build dir's jar paths) in its key-value store, which ships in the install tree
        .arg("--avoid-storing-invocation")
        .args(["--runtime-arg", "-Xms64m", "--runtime-arg", "-Xmx64m"])
        .arg("--base=0x70000000");
    for j in boot {
        cmd.arg(format!("--dex-file={}", j.display()))
            .arg(format!("--dex-location={}", boot_location(j)));
    }
    cmd.arg("--generate-build-id")
        .arg("--image-format=lz4hc")
        .arg(format!("--oat-file={}", tmp.join("boot.oat").display()))
        .arg(format!(
            "--oat-location={}/{isa}/boot.oat",
            atl_android_paths::SYSTEM_FRAMEWORK
        ))
        .arg(format!("--image={}", tmp.join("boot.art").display()))
        .arg(format!("--instruction-set={isa}"))
        .arg(format!("--android-root={}", empty.display()))
        .args([
            "--no-inline-from=core-oj.jar",
            "--force-determinism",
            "--abort-on-hard-verifier-error",
            "--compiler-filter=speed-profile",
        ])
        .arg(format!("--profile-file={}", profile.display()))
        .arg(format!(
            "--dirty-image-objects={}",
            inputs.dirty_objects.display()
        ))
        .arg(format!(
            "--preloaded-classes={}",
            inputs.preloaded.display()
        ));
    if let Some(features) = target.features {
        cmd.arg(format!("--instruction-set-features={features}"));
    }
    // the tools' own code: each binary is a thin main, the compiler, the profile format and the object layouts the image freezes are in libart.so and the libraries beside it
    let mut needed = crate::provided_gate::needed(&dex2oat)?;
    needed.extend(crate::provided_gate::needed(&profman)?);
    needed.sort();
    needed.dedup();
    let code = built_libs(&needed, lib);
    let stamp = image_stamp(
        &[&profman_cmd, &cmd],
        [&dex2oat, &profman]
            .into_iter()
            .chain(&code)
            .chain(boot)
            .chain(inputs.files()),
    )?;
    let stamp_file = dir.join(BOOT_IMAGE_STAMP);
    if std::fs::read_to_string(&stamp_file).ok().as_deref() != Some(stamp.as_str()) {
        if tmp.exists() {
            std::fs::remove_dir_all(&tmp)?;
        }
        std::fs::create_dir_all(&data)?;
        std::fs::create_dir_all(&empty)?;
        std::fs::create_dir_all(&profile_dir)?;
        let mut joined = Vec::new();
        for f in &inputs.texts {
            joined.extend(std::fs::read(f).with_context(|| format!("reading {}", f.display()))?);
        }
        std::fs::write(&text, joined)?;
        exec(&mut profman_cmd, "profman (boot profile)")?;
        exec(&mut cmd, "dex2oat (boot image)")?;
        crate::isa_gate::oat_compiled(&tmp)?;
        std::fs::remove_dir_all(&data)?;
        std::fs::write(tmp.join(BOOT_IMAGE_STAMP), &stamp)?;
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::rename(&tmp, &dir)?;
    }
    place_boot_image(&dir, &art.join("framework").join(isa))
}

/// The build's file of each `needed` name that the search path `lib` (an LD_LIBRARY_PATH value) holds; the host's own libraries are in none of its dirs.
/// One build = one answer, whatever stage or extra dir a gate searches: a gate with another answer would replace the shared image, and a zygote already running holds binds of the replaced files -> each later app start aborts in specialize (ENOENT).
fn built_libs(needed: &[String], lib: &Path) -> Vec<PathBuf> {
    needed
        .iter()
        .filter_map(|n| std::env::split_paths(lib).find_map(|d| d.join(n).canonicalize().ok()))
        .collect()
}

/// Places the image files generated in `dir` at `at`: a real directory of per-file links, as every other staged file ([`stage_art`]) and as AOSP's `system/framework/<isa>/` is a directory of the
/// system image. So a bundle carries the image as content (remote.rs `add_entries`: a link to a file -> its content; a directory link leaving the tree is refused, its target is not on the target host).
pub fn place_boot_image(dir: &Path, at: &Path) -> Result<()> {
    std::fs::create_dir_all(at)?;
    let mut placed = 0;
    for f in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let f = f?;
        let name = f.file_name();
        // the generation's own state: the stamp, and ANDROID_ROOT's empty dir
        if name == BOOT_IMAGE_STAMP || !f.file_type()?.is_file() {
            continue;
        }
        std::os::unix::fs::symlink(f.path(), at.join(&name))
            .with_context(|| format!("linking {}", at.join(&name).display()))?;
        placed += 1;
    }
    ensure!(placed > 0, "no boot image files in {}", dir.display());
    Ok(())
}

pub fn collect(dir: &Path, ext: &str, into: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let p = e?.path();
        if p.is_dir() {
            collect(&p, ext, into)?;
        } else if p.extension().is_some_and(|x| x == ext) {
            into.push(p);
        }
    }
    into.sort();
    Ok(())
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(":")
}

pub fn exec(cmd: &mut Command, what: &str) -> Result<()> {
    output(cmd, what).map(drop)
}

/// `cmd`'s stdout; a failure with its output.
pub fn output(cmd: &mut Command, what: &str) -> Result<String> {
    let out = cmd.output().with_context(|| format!("running {what}"))?;
    ensure!(
        out.status.success(),
        "{what} failed ({}):\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// [`PROPERTY_SERVICE`], release, in the cargo target dir `target` (cargo's own staleness check: a no-op when current); its path.
pub fn build_property_service(root: &Path, target: &Path) -> Result<PathBuf> {
    let mut cmd = crate::cargo_command();
    cmd.current_dir(root)
        .args(["build", "--release", "--locked", "-p", PROPERTY_SERVICE])
        .arg("--target-dir")
        .arg(target);
    crate::path_maps::apply(&mut cmd, root)?;
    crate::unit_use::exec(&mut cmd, "cargo build (property service)")?;
    let bin = target.join("release").join(PROPERTY_SERVICE);
    ensure!(bin.is_file(), "{} missing after cargo build", bin.display());
    Ok(bin)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile input the image is compiled by regenerates the image when it changes.
    #[test]
    fn a_changed_profile_input_changes_the_stamp() {
        let dir = std::env::temp_dir().join(format!("atl-image-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, "a").unwrap();
            p
        };
        let inputs = ProfileInputs {
            texts: vec![file("art.txt"), file("base.txt"), file("extra.txt")],
            dirty_objects: file("dirty"),
            preloaded: file("preloaded"),
        };
        let stamp = || image_stamp(&[], inputs.files()).unwrap();
        let mut last = stamp();
        for f in inputs.files() {
            std::fs::write(f, "ab").unwrap();
            let next = stamp();
            assert_ne!(next, last, "{}", f.display());
            last = next;
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// LN6-3: the row names the pinned AOSP file and its libnativeloader path, literally.
    #[test]
    fn public_list_row_is_the_pinned_file() {
        let (src, at) = PUBLIC_LIBRARIES;
        assert_eq!(src, "system/core/rootdir/etc/public.libraries.android.txt");
        assert_eq!(at, "etc/public.libraries.txt");
    }

    /// The gates' stages link to one build's libraries, and gate `zygote` searches a second dir too: all name the same files, so they share one boot image.
    #[test]
    fn built_libs_are_one_answer_for_every_gates_search_path() {
        let dir = std::env::temp_dir().join(format!("atl-built-libs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["device", "app-art", "zygote-art", "nb"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let dir = dir.canonicalize().unwrap();
        let built = dir.join("device/libart.so");
        std::fs::write(&built, b"").unwrap();
        for stage in ["app-art", "zygote-art"] {
            std::os::unix::fs::symlink(&built, dir.join(stage).join("libart.so")).unwrap();
        }
        let needed = ["libart.so".to_owned(), "libc.so.6".to_owned()];
        let app = built_libs(&needed, &dir.join("app-art"));
        let joined = std::env::join_paths([dir.join("zygote-art"), dir.join("nb")]).unwrap();
        let zygote = built_libs(&needed, Path::new(&joined));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(app, [built]);
        assert_eq!(zygote, app);
    }

    /// A device module the current graph.json does not name (its outputs are left over from an earlier goal set) contributes no library.
    #[test]
    fn runtime_libs_skip_modules_outside_the_current_graph() {
        let out = std::env::temp_dir().join(format!("atl-runtime-libs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        for m in ["libnow", "libstale"] {
            std::fs::create_dir_all(out.join("device").join(m)).unwrap();
            std::fs::write(out.join("device").join(m).join(format!("{m}.so")), b"").unwrap();
        }
        std::fs::write(
            out.join("graph.json"),
            r#"{"artifacts": {"device/libnow": {"out": "x"}, "nb/x86_64/libz": {"out": "y"}}}"#,
        )
        .unwrap();
        let libs = runtime_libs(&out).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
        let names: Vec<_> = libs
            .iter()
            .filter_map(|l| l.file_name()?.to_str())
            .collect();
        assert_eq!(names, ["libnow.so"]);
    }

    /// D1 (a): only the unprovided rows leave (libamidi, libneuralnetworks with its option, libRS); other rows, options and comments stay.
    #[test]
    fn staged_public_list_drops_unprovided_rows() {
        let pinned = "# c\nlibandroid.so\nlibamidi.so\nlibneuralnetworks.so nopreload\nlibRS.so\nlibz.so\nlibfoo.so nopreload\n";
        assert_eq!(
            staged_public_list(pinned),
            "# c\nlibandroid.so\nlibz.so\nlibfoo.so nopreload\n"
        );
    }
}
