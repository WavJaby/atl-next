// SPDX-License-Identifier: AGPL-3.0-or-later
//! `google-apps` (plan U1b): the binary's refusals and its wording. A genuinely signed import is gated end to end by xtask-harness (system-scan row `import`).
#![expect(
    clippy::disallowed_types,
    reason = "the test runs the launcher binary as a child process"
)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test: a failed setup step is the failure"
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `atl-launch` in a stand-in install root running `abis`: `import` and `setup` read the install's ABIs from the `install.manifest` beside `bin/`.
/// A hard link below cargo's temp dir (the binary's own filesystem), so no executable is written while other tests fork.
fn installed(name: &str, abis: &[&str]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("install-{name}"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("bin")).unwrap();
    let manifest = atl::Manifest {
        abis: abis.iter().map(|a| (*a).to_owned()).collect(),
        ..atl::Manifest::default()
    };
    std::fs::write(root.join(atl::MANIFEST), manifest.render()).unwrap();
    let bin = root.join("bin/atl-launch");
    std::fs::hard_link(env!("CARGO_BIN_EXE_atl-launch"), &bin).unwrap();
    bin
}

/// The x86_64 install most tests run.
fn bin() -> &'static Path {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| installed("x86_64", &["x86_64=x86_64"]))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("atl-gapps-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn google_apps(args: &[&str]) -> Output {
    Command::new(bin())
        .arg("google-apps")
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Without `--data-root` every subcommand works on `<data home>/atl-gapps`, never the ATL root `<data home>/atl` (XDG data home set for the child only: test environment, read by the platform layer's XDG lookup).
#[test]
fn every_subcommand_defaults_to_the_atl_gapps_root() {
    let home = scratch("default-root");
    let run = |args: &[&str], stdin: &str| {
        use std::io::Write;
        let mut child = Command::new(bin())
            .arg("google-apps")
            .args(args)
            .env("XDG_DATA_HOME", &home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let gapps_file = home.join("atl-gapps/partitions/product/app/G/G.apk");
    let atl_file = home.join("atl/partitions/product/app/A/A.apk");
    for f in [&gapps_file, &atl_file] {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b"x").unwrap();
    }
    let status = run(&["status"], "");
    assert!(status.status.success(), "{}", text(&status.stderr));
    assert_eq!(text(&status.stdout), "product/app/G/G.apk\n");
    let import = run(&["import", home.join("absent.zip").to_str().unwrap()], "");
    assert!(!import.status.success());
    assert!(
        text(&import.stderr).contains("atl-gapps: partitions/ exists"),
        "{}",
        text(&import.stderr)
    );
    let setup = run(&["setup"], "no\n");
    assert!(!setup.status.success());
    let shown = format!("into the data root '{}/atl-gapps'", home.display());
    assert!(
        text(&setup.stdout).contains(&shown),
        "{}",
        text(&setup.stdout)
    );
    let removed = run(&["remove"], "");
    assert!(removed.status.success());
    assert!(text(&removed.stdout).contains("user-supplied Google apps (uncertified): removed"));
    assert!(!home.join("atl-gapps/partitions").exists());
    assert!(atl_file.is_file(), "the ATL root was touched");
}

#[test]
fn absent_import_reads_none_and_removes_nothing() {
    let root = scratch("none");
    let root_arg = root.to_str().unwrap();
    let status = google_apps(&["status", "--data-root", root_arg]);
    assert!(status.status.success());
    assert!(text(&status.stdout).contains("user-supplied Google apps (uncertified): none"));
    let removed = google_apps(&["remove", "--data-root", root_arg]);
    assert!(removed.status.success());
    assert!(text(&removed.stdout).contains("nothing to remove"));
}

#[test]
fn entry_outside_the_layout_is_refused_naming_it_and_nothing_is_written() {
    let work = scratch("layout");
    let tree = work.join("tree");
    std::fs::create_dir_all(tree.join("system/app/Bad")).unwrap();
    std::fs::write(tree.join("system/app/Bad/Bad.apk"), b"not an apk").unwrap();
    let root = work.join("root");
    let out = google_apps(&[
        "import",
        tree.to_str().unwrap(),
        "--data-root",
        root.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("system/app/Bad/Bad.apk"), "{err}");
    assert!(!root.join("partitions").exists());
    assert!(!root.join("partitions.import").exists());
}

/// `setup` with `typed` on stdin (a pipe, so not a terminal).
fn setup(args: &[&str], typed: &str) -> Output {
    use std::io::Write;
    let mut child = Command::new(bin())
        .args(["google-apps", "setup"])
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(typed.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn setup_without_typed_consent_is_refused_and_writes_nothing() {
    let root = scratch("setup-consent").join("root");
    let out = setup(&["--data-root", root.to_str().unwrap()], "yes\n");
    assert!(!out.status.success());
    assert!(text(&out.stdout).contains("Step 2 of 5: the terms you accept by continuing"));
    let err = text(&out.stderr);
    assert!(err.contains("consent not given (typed \"yes\")"), "{err}");
    assert!(!root.exists());
}

/// An acknowledged run over a package with an APK no signer can be read from goes on: the APK is skipped and listed, and not copied.
#[test]
fn acknowledged_setup_skips_an_unsigned_app_and_lists_it() {
    let work = scratch("setup-signer");
    let dir = work.join("tree/system/product/priv-app/X");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("X.apk"), b"PK\x03\x04 no signing block").unwrap();
    let root = work.join("root");
    let out = setup(
        &[
            "--data-root",
            root.to_str().unwrap(),
            "--acknowledge",
            "google-licence-uncertified-device",
            "--package",
            work.join("tree").to_str().unwrap(),
        ],
        "",
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("skipped: product/priv-app/X/X.apk: no signer read ("),
        "{stdout}"
    );
    assert!(!root.join("partitions/product/priv-app/X").exists());
}

/// An APK no signer can be read from is skipped and listed, not refused: the import goes on and copies nothing of it.
#[test]
fn unsigned_apk_is_skipped_and_listed() {
    let work = scratch("unsigned");
    let tree = work.join("tree");
    let dir: &Path = &tree.join("system/product/priv-app/X");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("X.apk"), b"PK\x03\x04 no signing block").unwrap();
    let root = work.join("root");
    let out = google_apps(&[
        "import",
        tree.to_str().unwrap(),
        "--data-root",
        root.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("skipped: product/priv-app/X/X.apk: no signer read ("),
        "{stdout}"
    );
    assert!(!root.join("partitions/product/priv-app/X").exists());
}

/// A flashable zip's installer files beside a product APK are skipped; the APK is skipped by its signer, and the layout is not refused.
#[test]
fn installer_files_are_skipped_not_refused_as_layout() {
    let work = scratch("installer");
    let tree = work.join("tree");
    std::fs::create_dir_all(tree.join("META-INF/com/google/android")).unwrap();
    std::fs::write(
        tree.join("META-INF/com/google/android/update-binary"),
        b"installer",
    )
    .unwrap();
    std::fs::write(tree.join("build.prop"), b"ro.build.version.sdk=36").unwrap();
    std::fs::write(tree.join("toybox"), b"toybox").unwrap();
    let dir = tree.join("system/product/priv-app/X");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("X.apk"), b"PK\x03\x04 no signing block").unwrap();
    let root = work.join("root");
    let out = google_apps(&[
        "import",
        tree.to_str().unwrap(),
        "--data-root",
        root.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("skipped: product/priv-app/X/X.apk"),
        "{stdout}"
    );
    assert!(!stdout.contains("not in the GApps layout"), "{stdout}");
    assert!(!root.join("partitions/product/priv-app/X").exists());
}

/// Step 3 names the ABIs of the install the binary is in, in the manifest's order.
#[test]
fn setup_names_the_abis_of_its_install() {
    let bin = installed("riscv64", &["riscv64=riscv64", "arm64-v8a=arm64"]);
    let root = scratch("setup-abis").join("root");
    let out = Command::new(bin)
        .args(["google-apps", "setup", "--data-root"])
        .arg(&root)
        .args(["--acknowledge", "google-licence-uncertified-device"])
        .args(["--package", "/nonexistent.zip"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("preferred first: riscv64, arm64-v8a.\n"),
        "{stdout}"
    );
    assert!(!root.join("partitions").exists());
}

/// Outside an install root there is no ABI list: `import` and `setup` refuse by name before writing; `status` needs none.
#[test]
fn outside_an_install_root_import_and_setup_are_refused() {
    let root = scratch("no-install").join("root");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_atl-launch"))
            .arg("google-apps")
            .args(args)
            .arg("--data-root")
            .arg(&root)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    for args in [&["import", "/nonexistent.zip"][..], &["setup"]] {
        let out = run(args);
        assert!(!out.status.success(), "{args:?}");
        let err = text(&out.stderr);
        assert!(err.contains("not an install root"), "{err}");
        assert!(err.contains("run <install>/bin/atl-launch"), "{err}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(!root.exists(), "{args:?}");
    }
    assert!(run(&["status"]).status.success());
}
