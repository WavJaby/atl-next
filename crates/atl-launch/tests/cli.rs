// SPDX-License-Identifier: AGPL-3.0-or-later
//! The binary with a controlled PATH: missing switcherooctl -> named error, never a fallback; a stub switcherooctl receives the documented argv; `set-gpu` / `set-desktop-entry` re-render the entries of a root's record (key iff discrete, entry iff on).
#![expect(
    clippy::disallowed_types,
    reason = "the test runs the launcher binary and the validator as child processes"
)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test: a failed setup step is the failure"
)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_atl-launch")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("atl-launch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes a `#!/bin/sh` script (mode 0755) with `atl_exec_fixture::write_exe`: no fork of another test thread can hold its write fd at the launcher's exec.
fn script(dir: &Path, name: &str, body: &str) {
    atl_exec_fixture::write_exe(&dir.join(name), &format!("#!/bin/sh\n{body}\n"));
}

#[test]
fn discrete_without_switcherooctl_fails_naming_it() {
    let dir = scratch("noswitch");
    // a PATH holding only a `marker` command: had it fallen back to running the command directly, the marker file would appear
    script(&dir, "marker", &format!("touch {}/ran", dir.display()));
    let out = Command::new(bin())
        .env("PATH", &dir)
        .args(["run", "--gpu=discrete", "--", "marker"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("switcherooctl"), "{stderr}");
    assert!(
        !dir.join("ran").exists(),
        "fell back to running the command"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn discrete_execs_switcherooctl_launch_with_the_command() {
    let dir = scratch("stub");
    script(&dir, "switcherooctl", "printf '%s\\n' \"$@\"");
    let out = Command::new(bin())
        .env("PATH", &dir)
        .args(["run", "--gpu=discrete", "--", "atld", "--root", "a b"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "launch\natld\n--root\na b\n"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn default_runs_the_command_directly() {
    let dir = scratch("default");
    script(&dir, "switcherooctl", "exit 99");
    let out = Command::new(bin())
        .env("PATH", &dir)
        .args(["run", "--", "/bin/echo", "--gpu=x"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "--gpu=x\n");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A root with the record of `com.example.game` published by the platform writer into `home`: what atld leaves behind after an install.
fn installed(dir: &Path) -> (PathBuf, PathBuf) {
    use atl_platform_host::{
        LauncherApp, LauncherEntries, LauncherEntry, LauncherPrefs, PlatformLauncherEntries,
    };
    let (home, root) = (dir.join("home"), dir.join("root"));
    let app = LauncherApp {
        app_id: "atl.com.example.game".to_owned(),
        package: "com.example.game".to_owned(),
        category: None,
        stamp: "s".to_owned(),
        atl: PathBuf::from("/opt/atl/bin/atl"),
        entries: vec![LauncherEntry {
            activity: "Main".to_owned(),
            label: "Game".to_owned(),
            labels: Default::default(),
            icon_png: None,
        }],
    };
    PlatformLauncherEntries::new(home.clone())
        .publish(
            &root,
            &app,
            LauncherPrefs {
                enabled: true,
                discrete_gpu: false,
            },
        )
        .unwrap();
    (home, root)
}

#[test]
fn set_gpu_and_set_desktop_entry_re_render_the_entry() {
    let dir = scratch("desktop");
    let (home, root) = installed(&dir);
    let settings = dir.join("apps.toml");
    let (s, r) = (settings.to_str().unwrap(), root.to_str().unwrap());
    let run = |args: &[&str]| {
        let out = Command::new(bin())
            .env("XDG_DATA_HOME", &home)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let entry = home.join("applications/atl.com.example.game.desktop");
    let text = || std::fs::read_to_string(&entry).unwrap();
    assert!(!text().contains("PrefersNonDefaultGPU"));
    run(&[
        "set-gpu",
        "--settings",
        s,
        "--data-root",
        r,
        "com.example.game",
        "discrete",
    ]);
    assert!(
        text().lines().any(|l| l == "PrefersNonDefaultGPU=true"),
        "{}",
        text()
    );
    run(&[
        "set-desktop-entry",
        "--settings",
        s,
        "--data-root",
        r,
        "com.example.game",
        "off",
    ]);
    assert!(!entry.exists());
    // the setting is stored, and the entry stays off while the GPU changes
    assert!(
        std::fs::read_to_string(&settings)
            .unwrap()
            .contains("desktop_entry = false")
    );
    run(&[
        "set-gpu",
        "--settings",
        s,
        "--data-root",
        r,
        "com.example.game",
        "default",
    ]);
    assert!(!entry.exists());
    run(&[
        "set-desktop-entry",
        "--settings",
        s,
        "--data-root",
        r,
        "com.example.game",
        "on",
    ]);
    assert!(!text().contains("PrefersNonDefaultGPU"));
    // a package without a record changes the settings and writes nothing
    run(&[
        "set-desktop-entry",
        "--settings",
        s,
        "--data-root",
        r,
        "com.example.other",
        "off",
    ]);
    assert!(
        !home
            .join("applications/atl.com.example.other.desktop")
            .exists()
    );
    // desktop-file-validate where installed (not in WSL Debian at the time of writing; nothing is installed for this test)
    let validator = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("desktop-file-validate"))
        .find(|p| p.exists());
    if let Some(v) = validator {
        let out = Command::new(&v).arg(&entry).output().unwrap();
        assert!(
            out.status.success() && out.stdout.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_desktop_subcommand_is_retired() {
    let out = Command::new(bin()).arg("desktop").output().unwrap();
    assert!(!out.status.success());
}
