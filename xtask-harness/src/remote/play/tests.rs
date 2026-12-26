// SPDX-License-Identifier: AGPL-3.0-or-later
use atl_broker::Landlock;
use atl_services_types::compositor_registry::TiltKeys;

use super::*;

/// The launch is `atl run` of the install slot on the data root under the project dir (D3), naming Play as an installed package.
#[test]
fn the_launch_is_atl_run_on_the_project_data_root() {
    assert_eq!(
        launch_words("/h/atl-next", Landlock::Required, TiltKeys::Auto),
        [
            "\"/h/atl-next/install/bin/atl\"",
            "run",
            "--landlock",
            "required",
            "--tilt-keys",
            "auto",
            "--data-root",
            "\"/h/atl-next/data/atl-gapps\"",
            "com.android.vending",
        ]
    );
    assert_eq!(
        atl::run::Target::parse("com.android.vending", &[]).unwrap(),
        atl::run::Target::Package {
            package: "com.android.vending".to_owned(),
            class: None,
        }
    );
}

#[test]
fn a_first_use_names_the_installed_setup_and_the_copy() {
    assert_eq!(
        setup_sh("atl-next"),
        "cd 'atl-next' && exec install/bin/atl-launch google-apps setup --data-root data/atl-gapps"
    );
    let lines = root_lines("k3", "atl-next", &Found::default(), Kernel::Has(Some(6))).join("\n");
    assert!(lines.contains("play: data root k3:atl-next/data/atl-gapps: not created yet"));
    assert!(lines.contains("scp <package.zip> k3:atl-next/"));
    assert!(lines.contains("ssh -t k3 'cd '\\''atl-next'\\'' && exec install/bin/atl-launch"));
    assert!(lines.ends_with("play: start: cargo xtask remote play --host k3 --apply"));
    let done = Found {
        installed: true,
        root: true,
        imported: true,
        busy: false,
    };
    let lines = root_lines("k3", "atl-next", &done, Kernel::Has(Some(6)));
    assert_eq!(
        lines.len(),
        3,
        "no first-use steps once imported: {lines:?}"
    );
}

/// The probe over a real directory: each fact appears once its file does; a held lock reads as busy.
#[test]
fn the_probe_reads_the_project_dir() {
    let dir = std::env::temp_dir().join(format!("atl-play-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let host = Host::Local(dir.clone());
    let read = || {
        parse_found(
            &host
                .run_script(&probe_sh(&dir.display().to_string()))
                .unwrap(),
        )
    };
    assert_eq!(read(), Found::default());
    let bin = dir.join("install/bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["atl", "atl-launch"] {
        atl_exec_fixture::write_exe(&bin.join(name), "#!/bin/sh\n");
    }
    std::fs::create_dir_all(dir.join("data/atl-gapps")).unwrap();
    let found = read();
    assert!(found.installed && found.root && !found.imported && !found.busy);
    std::fs::create_dir_all(dir.join("data/atl-gapps/partitions")).unwrap();
    assert!(read().imported);
    let mut lock = atl_data_root::lock(&dir.join("data/atl-gapps")).unwrap();
    assert!(read().busy);
    // what a child forked by another test thread holds until its exec: the same open file description. The dropped lock must read free all the same.
    let _pending_fork = lock.file().try_clone().unwrap();
    drop(lock);
    assert!(!read().busy);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn play_always_shows_a_display_of_its_own() {
    assert_eq!(ladder_display(Display::Headless), None);
    assert_eq!(
        ladder_display(Display::Session),
        Some(Display::NestedHeadless)
    );
    assert_eq!(
        ladder_display(Display::NestedHeadless),
        Some(Display::NestedHeadless)
    );
    assert_eq!(ladder_display(Display::NestedX11), Some(Display::NestedX11));
}

/// Every tier's script parses, starts its server before `atl run`, and ends it after.
#[test]
fn the_script_serves_the_view_around_the_launch() {
    let sock = "/run/user/1000/atl-view-1.sock".to_owned();
    let tiers = [
        (View::Wayvnc { port: 25900 }, "\"$VNC\" 127.0.0.1 25900"),
        (
            View::Xvnc {
                port: 25900,
                sock: sock.clone(),
            },
            "\"$XVNC\" -displayfd",
        ),
        (View::X0vnc { port: 25900, sock }, "x0vncserver"),
    ];
    for (view, server) in tiers {
        let script = play_script(
            "atl-next",
            &view,
            Some(30),
            Landlock::Required,
            TiltKeys::Auto,
        );
        let at = |needle: &str| {
            script
                .find(needle)
                .unwrap_or_else(|| panic!("{needle:?} not in:\n{script}"))
        };
        let launch = at(
            "setsid timeout --foreground -k 10 30 \"$ABS/install/bin/atl\" run --landlock required --tilt-keys auto --data-root \"$ABS/data/atl-gapps\" com.android.vending",
        );
        assert!(at(server) < launch);
        assert!(at("wait \"$pid\"") > launch);
        // the last one: the traps name it before the launch
        assert!(script.rfind("kill -TERM \"$LW\"").unwrap() > launch);
        assert!(!script.contains("@BASE@") && !script.contains(".local/share"));
        let parses = Command::new("sh")
            .args(["-n", "-c", &script])
            .status()
            .unwrap();
        assert!(parses.success(), "{script}");
    }
    let endless = play_script(
        "atl-next",
        &View::Wayvnc { port: 25900 },
        None,
        Landlock::Required,
        TiltKeys::Auto,
    );
    assert!(endless.contains("setsid timeout --foreground -k 10 0 "));
}

/// The probe's words -> the kernel's verdict: the syscall decides where it answered, the LSM list where it did not, nothing readable is no verdict.
#[test]
fn the_kernel_verdict_follows_the_syscall_then_the_lsm_list() {
    assert_eq!(parse_kernel("abi 4\nlsm no\n"), Kernel::Has(Some(4)));
    assert_eq!(parse_kernel("errno 38\nlsm yes\n"), Kernel::Lacks);
    assert_eq!(parse_kernel("errno 95\n"), Kernel::Lacks);
    // a filtered syscall (EPERM) says nothing: the list speaks
    assert_eq!(parse_kernel("errno 1\nlsm yes\n"), Kernel::Has(None));
    assert_eq!(parse_kernel("lsm no\n"), Kernel::Lacks);
    assert_eq!(parse_kernel("errno 1\n"), Kernel::Unknown);
    assert_eq!(parse_kernel(""), Kernel::Unknown);
}

/// The script runs on this machine and prints only words the parser knows.
#[test]
fn the_landlock_probe_runs_and_prints_known_words() {
    let out = Host::Local(std::env::temp_dir())
        .run_script(LANDLOCK_SH)
        .unwrap();
    for line in out.lines() {
        assert!(
            ["abi ", "errno ", "lsm "]
                .iter()
                .any(|k| line.starts_with(k)),
            "{line:?}"
        );
    }
}

/// `required` (the default) refuses a kernel without Landlock and names the flag; `when-available` passes, and so does a kernel that has it or whose state is unknown.
#[test]
fn required_refuses_a_kernel_without_landlock() {
    let refuse = landlock_blocker(Landlock::Required, Kernel::Lacks).expect("refused");
    assert!(refuse.contains("--landlock when-available"), "{refuse}");
    assert_eq!(
        landlock_blocker(Landlock::WhenAvailable, Kernel::Lacks),
        None
    );
    for kernel in [Kernel::Has(Some(3)), Kernel::Has(None), Kernel::Unknown] {
        assert_eq!(landlock_blocker(Landlock::Required, kernel), None);
    }
}

/// `remote status` names the state, and on a kernel without Landlock the start command carries the flag the manager needs.
#[test]
fn status_shows_the_landlock_state_and_the_flag_it_needs() {
    let lines = root_lines("qilai", "atl-next", &Found::default(), Kernel::Lacks).join("\n");
    assert!(lines.contains("play: Landlock: the target's kernel has none"));
    assert!(lines.ends_with(
        "play: start: cargo xtask remote play --host qilai --landlock when-available --apply"
    ));
    assert!(
        lines.contains("remote play --host qilai --landlock when-available --apply` in a terminal")
    );
    let lines = root_lines("k3", "atl-next", &Found::default(), Kernel::Has(Some(4))).join("\n");
    assert!(lines.contains("play: Landlock: the target's kernel has it (ABI 4)"));
    assert!(lines.ends_with("play: start: cargo xtask remote play --host k3 --apply"));
}

/// The option reaches the launch: the other setting says `when-available` in the words and in the script.
#[test]
fn the_landlock_option_reaches_the_launch() {
    let words = launch_words("/h/atl-next", Landlock::WhenAvailable, TiltKeys::Auto);
    assert_eq!(&words[1..4], ["run", "--landlock", "when-available"]);
    let script = play_script(
        "atl-next",
        &View::Wayvnc { port: 25900 },
        None,
        Landlock::WhenAvailable,
        TiltKeys::Auto,
    );
    assert!(
        script.contains(
            "install/bin/atl\" run --landlock when-available --tilt-keys auto --data-root"
        )
    );
}

/// `remote play --tilt-keys`: `auto` by default, `on` / `off` by name (the old booleans are refused), and the setting reaches the target's `atl run`, as the words and the script.
#[test]
fn the_tilt_keys_option_reaches_the_launch() {
    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        play: PlayArgs,
    }
    let tilt = |args: &[&str]| {
        use clap::Parser as _;
        let argv = ["play", "--host", "k3"].iter().chain(args);
        Cli::try_parse_from(argv).map(|c| c.play.tilt_keys)
    };
    assert_eq!(tilt(&[]).unwrap(), TiltKeys::Auto);
    assert_eq!(tilt(&["--tilt-keys", "on"]).unwrap(), TiltKeys::On);
    assert_eq!(tilt(&["--tilt-keys", "off"]).unwrap(), TiltKeys::Off);
    assert!(tilt(&["--tilt-keys", "false"]).is_err());
    let words = launch_words("/h/atl-next", Landlock::Required, TiltKeys::Off);
    assert_eq!(&words[4..6], ["--tilt-keys", "off"]);
    let script = play_script(
        "atl-next",
        &View::Wayvnc { port: 25900 },
        None,
        Landlock::Required,
        TiltKeys::Off,
    );
    assert!(script.contains(" --tilt-keys off --data-root "));
}
