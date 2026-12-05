// SPDX-License-Identifier: MIT
//! Check step `source-scan`: one walk of the tree the next commit can contain (spdx.rs `Tree`, each file read once), then every source rule over it ([`RULES`]).
//! Each rule keeps its own judgement and prints its own verdict line under its old step name (`spdx: ...`, `env-reads: FAILED: ...`); the step fails naming every failed rule, the first one leading.

use std::path::Path;

use anyhow::{Result, bail};

use crate::spdx::Tree;

/// A source rule: its verdict-line name (the step it was) and its check over the checkout and the tree.
type Rule = (&'static str, fn(&Path, &Tree) -> Result<()>);

/// Report order = the old step order.
pub const RULES: [Rule; 11] = [
    // SPDX header on every tracked or new, non-ignored file
    ("spdx", crate::spdx::check),
    // libbinder's driver I/O goes only through BinderDriver.h (patches/aosp/frameworks/native 0002), in the AOSP tree this checkout builds (not the tracked tree)
    ("seam", crate::seam_gate::check),
    // ART's riscv64 .S files use Zba/Zbb/Zbs only under #if defined(__riscv_<ext>) (patches/aosp/art 0006), in the AOSP tree this checkout builds
    ("riscv-asm-isa", crate::riscv_asm_isa::check),
    // Android path literals (`/system`, `/data`, ...) only in crate atl-android-paths, others allowed by android-paths.toml with a reason
    ("android-paths", crate::android_paths::check),
    // tracked code never invokes Soong (`soong_ui`, `lunch`; Soong retired a84d9b6): comments and Markdown pass
    ("soong", crate::soong::check),
    // no crate logs a free-text `refused` / `unimplemented` line: API outcomes go through atl-diag
    ("diag-shape", crate::diag_shape::check),
    // the WebView provider throws UnsupportedOperationException only for the class-C methods listed with a reason
    ("provider-refusals", crate::provider_refusals::check),
    // product code reads no environment-variable switch; no Cargo.toml enables a `break-*` / `tier-*` feature
    ("env-reads", crate::env_reads::check),
    // Linux timer fds (timerfd_*, Timerfd* types) only in the platform crate atl-platform-host-linux; the alarm service takes its timers through atl_platform_host::AlarmTimers
    ("timerfd", timerfd_only_in_the_platform),
    // the boot clock (CLOCK_BOOTTIME, rustix ClockId::Boottime) only in the -linux platform crates; the rest reads both clocks through atl_platform_host::now()
    ("boottime", boottime_only_in_the_platform),
    // a `@@` note marker opening a doc or comment line of a committed .rs file: the note belongs in docs/.agent/hidden-note (notes.py extract), not in the repo
    ("hidden-notes", hidden_note_markers),
];

/// Runs every rule over one walk; fails naming each failed rule (`<rule>: <error>`, one per line, the first failed rule first).
pub fn check(root: &Path) -> Result<()> {
    let tree = Tree::load(root)?;
    let fails = run(root, &tree, &RULES);
    if fails.is_empty() {
        eprintln!(
            "source-scan: ok ({} rules over {} files)",
            RULES.len(),
            tree.len()
        );
        return Ok(());
    }
    bail!("{}", fails.join("\n"))
}

/// Every rule's outcome in order: a failed rule's `<rule>: <error>` line (also printed as its verdict line).
fn run(root: &Path, tree: &Tree, rules: &[Rule]) -> Vec<String> {
    let mut fails = Vec::new();
    for (name, rule) in rules {
        if let Err(e) = rule(root, tree) {
            eprintln!("{name}: FAILED: {e:#}");
            fails.push(format!("{name}: {e:#}"));
        }
    }
    fails
}

/// Rule `timerfd`: a line naming timerfd (case-insensitive: the calls and the `Timerfd*` types) in a `.rs` file under `crates/`, outside `crates/atl-platform-host-linux/`, fails; comments included.
/// The alarm service reaches its timers through `atl_platform_host::AlarmTimers`; the Linux implementation is the only timer fd user.
fn timerfd_only_in_the_platform(_root: &Path, tree: &Tree) -> Result<()> {
    only_in_the_platform(
        tree,
        "timerfd",
        &["crates/atl-platform-host-linux/"],
        |line| line.to_ascii_lowercase().contains("timerfd"),
    )
}

/// Rule `boottime`: a line naming the boot clock (`CLOCK_BOOTTIME`, rustix `ClockId::Boottime`) in a `.rs` file under `crates/` fails, comments included, unless it is in a platform crate: the `-linux` implementations and the two group facades (AGENTS: host OS behind one platform layer).
/// Each process group reads the clock through its own platform crate: atld through `atl_platform_host::now()`, the app process through `atl_platform_ui::boottime_ns()`.
fn boottime_only_in_the_platform(_root: &Path, tree: &Tree) -> Result<()> {
    only_in_the_platform(
        tree,
        "boot clock",
        &[
            "crates/atl-platform-host/",
            "crates/atl-platform-host-linux/",
            "crates/atl-platform-ui/",
            "crates/atl-platform-ui-linux/",
        ],
        |line| line.contains("CLOCK_BOOTTIME") || line.contains("ClockId::Boottime"),
    )
}

/// Fails every line of a `.rs` file under `crates/` outside the `platform` dirs that `hit` matches, named `path:line: text`.
fn only_in_the_platform(
    tree: &Tree,
    what: &str,
    platform: &[&str],
    hit: impl Fn(&str) -> bool,
) -> Result<()> {
    let mut bad = Vec::new();
    let core = |p: &str| {
        p.starts_with("crates/")
            && p.ends_with(".rs")
            && !platform.iter().any(|dir| p.starts_with(*dir))
    };
    for (path, text) in tree.texts(core)? {
        for (n, line) in text.lines().enumerate() {
            if hit(line) {
                bad.push(format!("{path}:{}: {}", n + 1, line.trim()));
            }
        }
    }
    if !bad.is_empty() {
        bail!(
            "{what} outside {}:\n{}",
            platform.join(", "),
            bad.join("\n")
        );
    }
    Ok(())
}

/// Rule `hidden-notes`: a `.rs` line whose doc or comment text opens with `@@` (`/// @@x`, `//! @@x`, `// @@x`) fails, naming file:line.
/// Such a line is a note directive: `notes.py extract --write` moves its text to docs/.agent/hidden-note and strips the marker, so a committed copy would ship the note.
fn hidden_note_markers(_root: &Path, tree: &Tree) -> Result<()> {
    let mut bad = Vec::new();
    for (path, text) in tree.texts(|f| f.ends_with(".rs"))? {
        for (n, line) in text.lines().enumerate() {
            if is_note_marker(line) {
                bad.push(format!("{path}:{}: {}", n + 1, line.trim()));
            }
        }
    }
    if !bad.is_empty() {
        bail!(
            "note marker in committed source; move each note to docs/.agent/hidden-note with `notes.py extract --write` (`--checkout DIR` in a worktree), which strips the marker:\n{}",
            bad.join("\n")
        );
    }
    Ok(())
}

/// A line comment (`//`, `///`, `//!`) whose text after the marker starts with `@@`.
fn is_note_marker(line: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix("//") else {
        return false;
    };
    let rest = rest.strip_prefix(['/', '!']).unwrap_or(rest);
    rest.trim_start().starts_with("@@")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(_: &Path, _: &Tree) -> Result<()> {
        Ok(())
    }

    fn fail(_: &Path, tree: &Tree) -> Result<()> {
        bail!("{} files seen", tree.len())
    }

    /// Every rule runs whatever an earlier one judged; the failures name their rule, in rule order.
    #[test]
    fn each_failed_rule_is_named_and_every_rule_runs() {
        let tree = Tree::of(&[("a.rs", b"x"), ("b.md", b"y")]);
        let rules: [Rule; 3] = [("one", fail), ("two", pass), ("three", fail)];
        assert_eq!(
            run(Path::new("/"), &tree, &rules),
            ["one: 2 files seen", "three: 2 files seen"]
        );
    }

    /// timerfd is the Linux platform crate's alone: the same line passes there and fails, with its line number, in a core crate.
    #[test]
    fn timerfd_stays_in_the_platform_crate() {
        let platform = Tree::of(&[(
            "crates/atl-platform-host-linux/src/alarm_timer.rs",
            b"let fd = timerfd_create(ClockId::Boottime, flags);",
        )]);
        assert!(timerfd_only_in_the_platform(Path::new("/"), &platform).is_ok());
        let core = Tree::of(&[(
            "crates/atl-services/src/alarm.rs",
            b"let t = 1;\n// Timerfd_settime here\n",
        )]);
        let err =
            timerfd_only_in_the_platform(Path::new("/"), &core).expect_err("core names timerfd");
        assert!(
            format!("{err:#}").contains("crates/atl-services/src/alarm.rs:2"),
            "{err:#}"
        );
    }

    /// The boot clock is the platform crates' alone (the `-linux` implementations and the group facades): the same line passes there and fails, with its line number, in a core crate.
    #[test]
    fn boottime_stays_in_the_platform_crates() {
        let host = Tree::of(&[(
            "crates/atl-platform-host-linux/src/iio/mod.rs",
            b"let t = clock_gettime(ClockId::Boottime);",
        )]);
        assert!(boottime_only_in_the_platform(Path::new("/"), &host).is_ok());
        let ui = Tree::of(&[(
            "crates/atl-platform-ui-linux/src/presentation.rs",
            b"const CLOCK_BOOTTIME: u32 = 7;",
        )]);
        assert!(boottime_only_in_the_platform(Path::new("/"), &ui).is_ok());
        let facade = Tree::of(&[(
            "crates/atl-platform-ui/src/lib.rs",
            b"let t = clock_gettime(ClockId::Boottime);",
        )]);
        assert!(boottime_only_in_the_platform(Path::new("/"), &facade).is_ok());
        let api = Tree::of(&[(
            "crates/atl-platform-host-api/src/lib.rs",
            b"let t = 1;\n/// CLOCK_BOOTTIME, ns.\n",
        )]);
        let err = boottime_only_in_the_platform(Path::new("/"), &api)
            .expect_err("the API names the boot clock");
        assert!(
            format!("{err:#}").contains("crates/atl-platform-host-api/src/lib.rs:2"),
            "{err:#}"
        );
    }

    /// A planted `/// @@x` fails at its own line with the fix; a marker mid-sentence or inside a string passes.
    #[test]
    fn a_planted_note_marker_fails_at_its_line() {
        let tree = Tree::of(&[(
            "crates/atl-x/src/lib.rs",
            b"//! crate doc\n/// Plain doc @@ mid-sentence passes.\nlet s = \"@@\";\n/// @@x\npub fn f() {}\n",
        )]);
        let err = hidden_note_markers(Path::new("/"), &tree).expect_err("a marker line is refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("crates/atl-x/src/lib.rs:4: /// @@x"), "{msg}");
        assert!(msg.contains("notes.py extract --write"), "{msg}");
        assert!(!msg.contains("lib.rs:2:"), "{msg}");
    }

    /// Only a comment line whose text opens with the marker is a directive: `///`, `//!` and `//` alike.
    #[test]
    fn only_a_comment_line_opening_with_the_marker_is_refused() {
        assert!(is_note_marker("/// @@x"));
        assert!(is_note_marker("    //! @@ note"));
        assert!(is_note_marker("// @@x"));
        assert!(is_note_marker("///@@x"));
        assert!(!is_note_marker("/// a note @@ mid-sentence"));
        assert!(!is_note_marker("let s = \"@@\";"));
    }

    #[test]
    fn a_kept_file_that_is_not_utf8_is_named() {
        let tree = Tree::of(&[("bin.rs", &[0xff, 0xfe])]);
        let err = tree.texts(|_| true).expect_err("not UTF-8");
        assert!(format!("{err:#}").contains("bin.rs"), "{err:#}");
        assert!(tree.texts(|r| r.ends_with(".md")).unwrap().is_empty());
    }
}
