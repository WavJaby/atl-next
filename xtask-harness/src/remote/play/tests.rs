// SPDX-License-Identifier: MIT
use super::*;

/// The launch is `atl run` of the install slot on the data root under the project dir (D3), naming Play as an installed package.
#[test]
fn the_launch_is_atl_run_on_the_project_data_root() {
    assert_eq!(
        launch_words("/h/atl-next"),
        [
            "\"/h/atl-next/install/bin/atl\"",
            "run",
            "--data-root",
            "\"/h/atl-next/data/atl-gapps\"",
            "com.android.vending",
        ]
    );
    assert_eq!(
        atl::run::Target::parse("com.android.vending", &[]).unwrap(),
        atl::run::Target::Package("com.android.vending".to_owned())
    );
}

#[test]
fn a_first_use_names_the_installed_setup_and_the_copy() {
    assert_eq!(
        setup_sh("atl-next"),
        "cd 'atl-next' && exec install/bin/atl-launch google-apps setup --data-root data/atl-gapps"
    );
    let lines = root_lines("k3", "atl-next", &Found::default()).join("\n");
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
    let lines = root_lines("k3", "atl-next", &done);
    assert_eq!(
        lines.len(),
        2,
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
        let script = play_script("atl-next", &view, Some(30));
        let at = |needle: &str| {
            script
                .find(needle)
                .unwrap_or_else(|| panic!("{needle:?} not in:\n{script}"))
        };
        let launch = at(
            "setsid timeout --foreground -k 10 30 \"$ABS/install/bin/atl\" run --data-root \"$ABS/data/atl-gapps\" com.android.vending",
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
    let endless = play_script("atl-next", &View::Wayvnc { port: 25900 }, None);
    assert!(endless.contains("setsid timeout --foreground -k 10 0 "));
}
