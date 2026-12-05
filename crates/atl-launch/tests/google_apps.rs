// SPDX-License-Identifier: MIT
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

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_atl-launch")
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

#[test]
fn unsigned_apk_is_refused_naming_it() {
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
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("product/priv-app/X/X.apk"), "{err}");
    assert!(!root.join("partitions").exists());
}
