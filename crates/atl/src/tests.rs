// SPDX-License-Identifier: AGPL-3.0-or-later
//! The golden (the run-apk user launch's argv, captured before the table), the break (a missing table entry names itself) and the install root (a tree laid out by the table gives the install argv).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use atl_services_types::compositor_registry::{OverlayMode, TiltKeys};
use atl_specialize::Landlock;

use super::*;
use crate::manifest::{Entry, Manifest};
use crate::table::{BOOT_DIR, FILES_DIR, MANIFEST};

const GOLDEN: &str = include_str!("../testdata/user-launch.argv");

fn golden() -> Vec<String> {
    GOLDEN
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            l.replace("$OUT", "/out")
                .replace("$SRC", "/src")
                .replace("$DATA", "/userdir")
        })
        .collect()
}

/// Where the run-apk build maps each input (harness `build_tree`'s choice), written out independently of the golden.
fn build_dir(input: Input) -> PathBuf {
    let p = match input {
        Input::Atld => "/out/cargo/release/atld",
        Input::Binderd => "/out/cargo/release/atl-binderd",
        Input::Sandbox => "/out/cargo/release/atl-sandbox",
        Input::FlatpakSpawn => "/out/cargo/release/atl-flatpak-spawn",
        Input::Servicemanager => "/out/device/servicemanager/servicemanager",
        Input::Services => "/out/cargo-converter/release/atl-system-services",
        Input::Am => "/out/cargo-converter/release/atl-am",
        Input::Screencap => "/out/cargo-converter/release/atl-screencap",
        Input::Installer => "/out/cargo-converter/release/atl-installer",
        Input::InstallerClassPath => "/out/api-impl/dex/classes.dex",
        Input::Launcher => "/out/cargo-converter/release/atl-app-launcher",
        Input::Artd => "/out/cargo-converter/release/atl-artd",
        Input::ArtRoot => "/out/run-apk-art",
        Input::ArtLibDir => "/out/run-apk-art/lib64",
        Input::NativeBridgeLibDir => "/out/native-bridge/lib",
        Input::PlatformModuleDir => "/out/ui-module-lib",
        Input::NssDir => "/out/nss/lib",
        Input::FrameworkRes => "/out/device/framework-res/framework-res.apk",
        Input::BuildProp => "/out/gen/build.prop",
        Input::FontData => "/src/frameworks/base/data/fonts",
        Input::Health => {
            "/out/device/android.hardware.health-service.example/android.hardware.health-service.example"
        }
        Input::HealthFragment => {
            "/src/hardware/interfaces/health/aidl/default/android.hardware.health-service.example.xml"
        }
        Input::GpuProbe => "/out/cargo/release/atl-egl-probe",
        Input::VkProbe => "/out/cargo/release/atl-vulkan-driver-probe",
        Input::Gralloc => "/out/cargo-converter/release/atl-gralloc-allocator",
        Input::MapperDir => "/out/gralloc/lib",
        Input::Keystore2 => "/out/device/keystore2/keystore2",
        Input::Keymint => {
            "/out/device/android.hardware.security.keymint-service.nonsecure/android.hardware.security.keymint-service.nonsecure"
        }
        Input::Keystore2Fragment => {
            "/src/system/security/keystore2/android.system.keystore2-service.xml"
        }
        Input::KeymintFragment => {
            "/src/hardware/interfaces/security/keymint/aidl/default/android.hardware.security.keymint-service.xml"
        }
        Input::SharedSecretFragment => {
            "/src/hardware/interfaces/security/keymint/aidl/default/android.hardware.security.sharedsecret-service.xml"
        }
        Input::SecureClockFragment => {
            "/src/hardware/interfaces/security/keymint/aidl/default/android.hardware.security.secureclock-service.xml"
        }
        Input::CpuinfoProbe => "/out/cargo/release/atl-engine-cpuinfo",
    };
    PathBuf::from(p)
}

/// The values after every `flag` in `lines`.
fn values<'a>(lines: &'a [String], flag: &str) -> Vec<&'a str> {
    lines
        .windows(2)
        .filter(|w| w[0] == flag)
        .map(|w| w[1].as_str())
        .collect()
}

/// The user launch's tree: the data rows (placed files, boot jars, ABIs) are the golden's own, the paths of the inputs the build dir's mapping.
fn user_tree(golden: &[String]) -> Tree {
    let mut tree = Tree::from_sources(&[Component::Gpu, Component::Keystore], |i| {
        Some(build_dir(i))
    })
    .unwrap();
    let keyboards: Vec<String> = KEYBOARD_FILES
        .iter()
        .map(|(f, d)| keyboard_path(f, d))
        .collect();
    for row in values(golden, "--file") {
        let (host, at) = row.rsplit_once('=').unwrap();
        let row = (PathBuf::from(host), at.to_owned());
        if keyboards.contains(&row.1) {
            tree.keyboards.push(row);
        } else {
            tree.placed.push(row);
        }
    }
    tree.boot = values(golden, "--boot-jar")
        .into_iter()
        .map(PathBuf::from)
        .collect();
    tree.abis = values(golden, "--abi")
        .into_iter()
        .map(|a| {
            let (abi, isa) = a.split_once('=').unwrap();
            Abi {
                abi: abi.to_owned(),
                isa: isa.to_owned(),
            }
        })
        .collect();
    tree
}

fn user_session() -> Session {
    let mut s = Session::product(
        PathBuf::from("/out/run-apk/root"),
        PathBuf::from("/userdir"),
    );
    s.monitor = Some("1920x1200@60,160,0".to_owned());
    s.app_env = vec!["RUST_LOG=info,atl_composer=debug".to_owned()];
    s.packages = vec![PathBuf::from("/out/run-apk/scratch/package-0.json")];
    s.launch = Some("org.fossify.math".to_owned());
    s.extra_lib_dirs = Vec::new();
    s
}

fn strings(argv: Vec<OsString>) -> Vec<String> {
    argv.into_iter().map(|a| a.into_string().unwrap()).collect()
}

/// The build dir's tree and the user launch's session give exactly the argument list the old composer wrote.
#[test]
fn user_launch_argv_equals_the_golden() {
    let golden = golden();
    let got = strings(atld_argv(&user_tree(&golden), &user_session()).unwrap());
    assert_eq!(got.len(), golden.len());
    for (i, (g, w)) in got.iter().zip(&golden).enumerate() {
        assert_eq!(g, w, "argument {i}");
    }
}

/// Break: without any one input's source the tree is refused, naming that input and its place in the install root.
#[test]
fn a_missing_table_entry_names_itself() {
    for gone in Input::ALL {
        let err =
            Tree::from_sources(&Component::ALL, |i| (i != gone).then(|| build_dir(i))).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains(&format!("{gone:?}")) && text.contains(gone.rel()),
            "{gone:?}: {text}"
        );
    }
}

/// The table's components partition its inputs, and every install path is unique and below `lib/atl` or `share/atl`.
#[test]
fn the_table_is_consistent() {
    let mut rels: Vec<&str> = Input::ALL.iter().map(|i| i.rel()).collect();
    rels.sort();
    let n = rels.len();
    rels.dedup();
    assert_eq!(rels.len(), n, "two inputs share a path");
    for i in Input::ALL {
        assert!(
            i.rel().starts_with("lib/atl/") || i.rel().starts_with("share/atl/"),
            "{i}"
        );
        assert!(Component::ALL.contains(&i.component()));
    }
    for c in Component::ALL {
        assert_eq!(Component::from_name(c.name()), Some(c));
    }
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("atl-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn put(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// An install root with the `base` and `gpu` components laid out by the table, its manifest declaring them.
fn install_root(name: &str) -> PathBuf {
    let root = scratch(name);
    let mut m = Manifest {
        components: vec!["base".into(), "gpu".into()],
        abis: vec!["x86_64=x86_64".into(), "arm64-v8a=arm64".into()],
        boot: vec!["core-oj.jar".into(), "framework.jar".into()],
        ..Manifest::default()
    };
    let mut file = |root: &Path, rel: &str| {
        put(root, rel, "");
        m.entries.push(Entry::File {
            sha256: manifest::sha256_hex(b""),
            size: 0,
            executable: false,
            path: rel.to_owned(),
        });
    };
    for input in Input::ALL {
        if !matches!(input.component(), Component::Base | Component::Gpu) {
            continue;
        }
        match input.kind() {
            Kind::File => file(&root, input.rel()),
            Kind::Dir => std::fs::create_dir_all(root.join(input.rel())).unwrap(),
        }
    }
    file(&root, &format!("{BOOT_DIR}/core-oj.jar"));
    file(&root, &format!("{FILES_DIR}/system/etc/media_codecs.xml"));
    file(
        &root,
        &format!("{FILES_DIR}/system/usr/keylayout/Generic.kl"),
    );
    put(&root, MANIFEST, &m.render());
    root
}

/// A tree laid out by the table is read back whole, and its argv holds the install paths, the placed file and the keyboard after the fonts.
#[test]
fn an_install_root_gives_the_install_argv() {
    let root = install_root("root");
    let tree = Tree::at_root(&root).unwrap();
    assert_eq!(tree.components(), [Component::Base, Component::Gpu]);
    let session = Session::product(PathBuf::from("/r/root"), PathBuf::from("/r/data"));
    let argv = strings(atld_argv(&tree, &session).unwrap());
    let at = |p: &str| root.join(p).display().to_string();
    assert_eq!(values(&argv, "--art-root"), [at("lib/atl/art")]);
    assert_eq!(
        values(&argv, "--gralloc"),
        [at("lib/atl/bin/atl-gralloc-allocator")]
    );
    assert_eq!(
        values(&argv, "--lib-path"),
        [format!(
            "{}:{}:{}:{}:{}",
            at("lib/atl/art/lib64"),
            at("lib/atl/native-bridge/lib"),
            at("lib/atl/ui-module/lib"),
            at("lib/atl/nss/lib"),
            at("lib/atl/gralloc/lib")
        )]
    );
    assert_eq!(values(&argv, "--keystore2"), Vec::<&str>::new());
    let files = values(&argv, "--file");
    assert_eq!(
        files,
        [
            format!(
                "{}=/system/etc/media_codecs.xml",
                at("share/atl/files/system/etc/media_codecs.xml")
            ),
            format!(
                "{}=/system/usr/keylayout/Generic.kl",
                at("share/atl/files/system/usr/keylayout/Generic.kl")
            ),
        ]
    );
    let font = argv.iter().position(|a| a == "--font-data").unwrap();
    let keyboard = argv
        .iter()
        .position(|a| a.ends_with("=/system/usr/keylayout/Generic.kl"))
        .unwrap();
    assert!(keyboard > font, "keyboards follow the fonts");
    assert_eq!(
        values(&argv, "--boot-jar"),
        [
            at("lib/atl/boot/core-oj.jar"),
            at("lib/atl/boot/framework.jar")
        ]
    );
    assert_eq!(values(&argv, "--abi"), ["x86_64=x86_64", "arm64-v8a=arm64"]);
    std::fs::remove_dir_all(&root).unwrap();
}

/// A tree that lacks an input its components name is refused naming the input; a root with no components file is not an install root.
#[test]
fn an_install_root_missing_a_file_is_refused() {
    let root = install_root("missing");
    std::fs::remove_file(root.join(Input::Binderd.rel())).unwrap();
    let err = Tree::at_root(&root).unwrap_err().to_string();
    assert!(
        err.contains("Binderd") && err.contains(Input::Binderd.rel()),
        "{err}"
    );
    std::fs::remove_file(root.join(MANIFEST)).unwrap();
    let err = Tree::at_root(&root).unwrap_err().to_string();
    assert!(err.contains("not an install root"), "{err}");
    std::fs::remove_dir_all(&root).unwrap();
}

/// `atl run`'s product defaults: the desktop adaptations on, the window on, Landlock required, the target launched, the data root stamped and the package file written for an APK.
#[test]
fn atl_run_plans_the_product_launch() {
    let root = install_root("run");
    let data = scratch("run-data");
    let target = run::Target::parse("org.example.app", &[]).unwrap();
    let (atld, argv) = run::plan(
        &root,
        &data,
        &run::StartSettings::default(),
        run::Launch::Run(&target),
    )
    .unwrap();
    assert_eq!(atld, root.join(Input::Atld.rel()));
    let argv = strings(argv);
    for (flag, want) in [
        ("--mouse-touch", "true"),
        ("--esc-back", "true"),
        ("--idle-exit", "0"),
        ("--network-as-wifi", "true"),
        ("--follow-desktop-theme", "true"),
        ("--tilt-keys", "auto"),
        ("--debug-overlay", "off"),
        ("--block-ads", "off"),
        ("--in-app-purchases", "on"),
        ("--ui", "gtk"),
        ("--landlock", "required"),
        ("--launch", "org.example.app"),
        ("--data-root", data.to_str().unwrap()),
    ] {
        assert_eq!(values(&argv, flag), [want], "{flag}");
    }
    assert!(values(&argv, "--package").is_empty());
    // `atl start`: nothing launched, ATL stays
    let (_, argv) = run::plan(
        &root,
        &data,
        &run::StartSettings::default(),
        run::Launch::Background(Some(atl_data_root::holder::IdleExit::Never)),
    )
    .unwrap();
    let argv = strings(argv);
    assert_eq!(values(&argv, "--idle-exit"), ["never"]);
    assert!(values(&argv, "--launch").is_empty());
    // `atl run --tilt-keys on|off` reaches atld as its own value
    for mode in [TiltKeys::On, TiltKeys::Off] {
        let (_, argv) = run::plan(
            &root,
            &data,
            &run::StartSettings {
                tilt_keys: mode,
                ..run::StartSettings::default()
            },
            run::Launch::Run(&target),
        )
        .unwrap();
        assert_eq!(values(&strings(argv), "--tilt-keys"), [mode.to_string()]);
    }
    // `atl run --debug-overlay on|off` reaches atld as its own value, apart from the tilt
    for mode in [OverlayMode::On, OverlayMode::Off] {
        let (_, argv) = run::plan(
            &root,
            &data,
            &run::StartSettings {
                debug_overlay: mode,
                ..run::StartSettings::default()
            },
            run::Launch::Run(&target),
        )
        .unwrap();
        assert_eq!(
            values(&strings(argv), "--debug-overlay"),
            [mode.to_string()]
        );
    }
    // `atl run --block-ads on` reaches atld
    let (_, argv) = run::plan(
        &root,
        &data,
        &run::StartSettings {
            block_ads: crate::BlockAds::On,
            ..run::StartSettings::default()
        },
        run::Launch::Run(&target),
    )
    .unwrap();
    assert_eq!(values(&strings(argv), "--block-ads"), ["on"]);
    // `atl run --in-app-purchases off` reaches atld
    let (_, argv) = run::plan(
        &root,
        &data,
        &run::StartSettings {
            in_app_purchases: crate::InAppPurchases::Off,
            ..run::StartSettings::default()
        },
        run::Launch::Run(&target),
    )
    .unwrap();
    assert_eq!(values(&strings(argv), "--in-app-purchases"), ["off"]);
    assert_eq!(
        std::fs::read_to_string(data.join(".format")).unwrap(),
        "1\n"
    );
    // a data root a newer atl wrote is refused before atld starts
    std::fs::write(data.join(".format"), "2\n").unwrap();
    let err = format!(
        "{:#}",
        run::plan(
            &root,
            &data,
            &run::StartSettings::default(),
            run::Launch::Run(&target)
        )
        .unwrap_err()
    );
    assert!(err.contains("format 2"), "{err}");
    // the entry of a second launcher activity names it: the class reaches atld with the package
    let second = run::Target::parse("org.example.app/.Second", &[]).unwrap();
    let (_, argv) = run::plan(
        &root,
        &scratch("run-data-class"),
        &run::StartSettings::default(),
        run::Launch::Run(&second),
    )
    .unwrap();
    assert_eq!(
        values(&strings(argv), "--launch"),
        ["org.example.app/org.example.app.Second"]
    );
    for bad in [
        "not a package",
        "org.example.app/",
        "org.example.app/.",
        "org.example.app/a b",
        "org.example.app/a..b",
        "org.example.app/a/b",
        "org.example.app/a\nstop",
    ] {
        assert!(run::Target::parse(bad, &[]).is_err(), "{bad}");
    }
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::remove_dir_all(&data).unwrap();
}

/// The Landlock layer reaches atld through the one composer, once, as atld's own `--landlock` value: `atl run --landlock when-available` differs from the default in that value alone.
/// Break: ignoring `session.landlock` in `atld_argv` (always `required`) fails this test.
#[test]
fn the_landlock_setting_reaches_atld_through_the_one_composer() {
    let root = install_root("landlock");
    let data = scratch("landlock-data");
    let target = run::Target::parse("org.example.app", &[]).unwrap();
    let argv_of = |mode| {
        strings(
            run::plan(
                &root,
                &data,
                &run::StartSettings {
                    landlock: mode,
                    ..run::StartSettings::default()
                },
                run::Launch::Run(&target),
            )
            .unwrap()
            .1,
        )
    };
    let required = argv_of(Landlock::Required);
    let when_available = argv_of(Landlock::WhenAvailable);
    assert_eq!(values(&required, "--landlock"), ["required"]);
    assert_eq!(values(&when_available, "--landlock"), ["when-available"]);
    let strip = |argv: &[String]| {
        let at = argv.iter().position(|a| a == "--landlock").unwrap();
        argv.iter()
            .enumerate()
            .filter(|(i, _)| *i != at + 1)
            .map(|(_, a)| a.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(&required), strip(&when_available));
    // the harness's composition: a Session carries the setting, the product default is Required
    let tree = Tree::at_root(&root).unwrap();
    let mut session = Session::product(root.join("run-root"), data.clone());
    assert_eq!(session.landlock, Landlock::Required);
    session.landlock = Landlock::WhenAvailable;
    let argv = strings(atld_argv(&tree, &session).unwrap());
    assert_eq!(values(&argv, "--landlock"), ["when-available"]);
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::remove_dir_all(&data).unwrap();
}
