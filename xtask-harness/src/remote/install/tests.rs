// SPDX-License-Identifier: AGPL-3.0-or-later
//! `local:` targets: the same scripts and rsync as an ssh host, on a directory of this machine, with synthetic trees.

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::time::Duration;

use atl::manifest::sha256_hex;

use super::*;

/// A scratch dir removed at the end of the test.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("xtask-install-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+rwX"])
            .arg(&self.0)
            .status();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn arches() -> Arches {
    arches::parse(include_str!("../../../../arches.toml")).unwrap()
}

/// Writes `content` to `f`; a rewrite of an existing file gets an mtime 2 s after the old one's. rsync's quick check compares whole seconds and the size, so a v1 -> v2 rewrite of the same size inside one second (a fast test) would be skipped, the manifest included: a real rebuild differs by more. The test of that very gap sets its own mtime afterwards.
fn write_newer(f: &Path, content: &str) {
    let old = std::fs::metadata(f).and_then(|m| m.modified()).ok();
    std::fs::write(f, content).unwrap();
    if let Some(old) = old {
        std::fs::File::options()
            .write(true)
            .open(f)
            .unwrap()
            .set_modified(old + Duration::from_secs(2))
            .unwrap();
    }
}

/// Writes `files` (a file is rewritten only when its content changed, so an unchanged file keeps its mtime) and a link `lib/link.so -> a.so` under `dir`, with their `install.manifest` for x86_64.
fn tree(dir: &Path, files: &[(&str, &str)], needs: &[&str]) -> Manifest {
    let mut entries = Vec::new();
    for (p, c) in files {
        let f = dir.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        if std::fs::read_to_string(&f).ok().as_deref() != Some(*c) {
            write_newer(&f, c);
        }
        entries.push(Entry::File {
            sha256: sha256_hex(c.as_bytes()),
            size: c.len() as u64,
            executable: false,
            path: (*p).to_owned(),
        });
    }
    if !dir.join("lib/link.so").exists() {
        std::os::unix::fs::symlink("a.so", dir.join("lib/link.so")).unwrap();
    }
    entries.push(Entry::Link {
        path: "lib/link.so".into(),
        target: "a.so".into(),
    });
    let m = Manifest {
        arch: "x86_64".into(),
        isa: "x86_64".into(),
        glibc: "2.31".into(),
        components: vec!["base".into()],
        needs: needs.iter().map(|n| (*n).to_owned()).collect(),
        entries,
        ..Manifest::default()
    };
    write_newer(&dir.join(MANIFEST), &m.render());
    m
}

const V1: [(&str, &str); 2] = [("lib/a.so", "aaa"), ("bin/atl", "v1")];
const V2: [(&str, &str); 2] = [("lib/a.so", "aaa"), ("bin/atl", "v2")];

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

#[test]
fn install_update_status_uninstall_keep_data_and_purge_removes_it() {
    let d = Dir::new("flow");
    let a = arches();
    let project = d.0.join("proj");
    let (src, slot) = (d.0.join("src"), project.join("install"));
    let ctx = Ctx::new(Host::Local(project.clone()), &a).unwrap();
    let m1 = tree(&src, &V1, &[]);

    let r = ctx
        .copy(Mode::Install, &src, &m1, "install", false, false)
        .unwrap();
    assert!(r.lines[0].contains("dry run"), "{:?}", r.lines);
    assert!(!slot.exists(), "a dry run copies nothing");
    let err = ctx
        .copy(Mode::Update, &src, &m1, "install", true, false)
        .unwrap_err();
    assert!(err.to_string().contains("remote install"), "{err}");

    let r = ctx
        .copy(Mode::Install, &src, &m1, "install", true, false)
        .unwrap();
    assert!(r.fails.is_empty(), "{:?}", r.lines);
    assert_eq!(read(&slot.join("bin/atl")), "v1");
    let err = ctx
        .copy(Mode::Install, &src, &m1, "install", true, false)
        .unwrap_err();
    assert!(err.to_string().contains("remote update"), "{err}");

    let same = m1.clone();
    let r = ctx.status("install", &move |_| Some(same.clone())).unwrap();
    assert!(r.fails.is_empty(), "{:?}", r.lines);
    assert!(
        r.lines.iter().any(|l| l.contains("up to date")),
        "{:?}",
        r.lines
    );

    let m2 = tree(&src, &V2, &[]);
    let built = m2.clone();
    let r = ctx
        .status("install", &move |_| Some(built.clone()))
        .unwrap();
    assert!(
        r.lines.iter().any(|l| l.contains("stale, 1 file(s)")),
        "{:?}",
        r.lines
    );

    let ino = std::fs::metadata(slot.join("lib/a.so")).unwrap().ino();
    let r = ctx
        .copy(Mode::Update, &src, &m2, "install", true, false)
        .unwrap();
    assert!(r.fails.is_empty(), "{:?}", r.lines);
    assert_eq!(read(&slot.join("bin/atl")), "v2");
    assert_eq!(
        std::fs::metadata(slot.join("lib/a.so")).unwrap().ino(),
        ino,
        "an unchanged file is hard-linked against the old tree"
    );
    assert!(!project.join("install.new").exists() && !project.join("install.old").exists());

    // uninstall keeps data
    std::fs::create_dir_all(project.join("data/atl-gapps")).unwrap();
    std::fs::write(project.join("data/atl-gapps/token"), "x").unwrap();
    let r = ctx
        .uninstall(SlotKind::Install, "install", false, false)
        .unwrap();
    assert!(slot.exists() && r.lines.iter().any(|l| l.contains("would remove")));
    ctx.uninstall(SlotKind::Install, "install", true, false)
        .unwrap();
    assert!(!slot.exists());
    assert!(project.join("data/atl-gapps/token").exists(), "data stays");
    let err = ctx
        .uninstall(SlotKind::Install, "install", false, true)
        .unwrap_err();
    assert!(err.to_string().contains("--execute"), "{err}");
    ctx.uninstall(SlotKind::Install, "install", true, true)
        .unwrap();
    assert!(
        !project.join("data/atl-gapps").exists(),
        "--purge-data removes it"
    );
}

#[test]
fn a_corrupted_file_turns_status_red() {
    let d = Dir::new("corrupt");
    let a = arches();
    let project = d.0.join("proj");
    let ctx = Ctx::new(Host::Local(project.clone()), &a).unwrap();
    let src = d.0.join("src");
    let m = tree(&src, &V1, &[]);
    ctx.copy(Mode::Install, &src, &m, "install", true, false)
        .unwrap();
    std::fs::write(project.join("install/lib/a.so"), "aab").unwrap();
    let r = ctx.status("install", &|_| None).unwrap();
    assert!(
        r.fails.iter().any(|f| f.contains("lib/a.so")),
        "{:?}",
        r.lines
    );
}

#[test]
fn a_rebuild_with_the_same_size_and_mtime_is_caught_and_repaired_by_checksum() {
    let d = Dir::new("quick");
    let a = arches();
    let project = d.0.join("proj");
    let ctx = Ctx::new(Host::Local(project.clone()), &a).unwrap();
    let src = d.0.join("src");
    let m1 = tree(&src, &V1, &[]);
    ctx.copy(Mode::Install, &src, &m1, "install", true, false)
        .unwrap();
    let mtime = std::fs::metadata(src.join("bin/atl"))
        .unwrap()
        .modified()
        .unwrap();
    let m2 = tree(&src, &V2, &[]);
    std::fs::File::options()
        .write(true)
        .open(src.join("bin/atl"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let err = ctx
        .copy(Mode::Update, &src, &m2, "install", true, false)
        .unwrap_err();
    assert!(
        err.to_string().contains("--checksum") && err.to_string().contains("bin/atl"),
        "{err}"
    );
    assert_eq!(
        read(&project.join("install/bin/atl")),
        "v1",
        "the live tree is untouched"
    );
    ctx.copy(Mode::Update, &src, &m2, "install", true, true)
        .unwrap();
    assert_eq!(read(&project.join("install/bin/atl")), "v2");
}

/// Kills the process it holds at the end of the test.
struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn update_is_refused_while_a_process_runs_from_the_slot() {
    let d = Dir::new("live");
    let a = arches();
    let project = d.0.join("proj");
    let ctx = Ctx::new(Host::Local(project.clone()), &a).unwrap();
    let src = d.0.join("src");
    let m1 = tree(&src, &V1, &[]);
    ctx.copy(Mode::Install, &src, &m1, "install", true, false)
        .unwrap();
    let sleeper = project.join("install/lib/sleeper");
    atl_exec_fixture::copy_exe(Path::new("/bin/sleep"), &sleeper);
    let mut child = Child(
        std::process::Command::new(&sleeper)
            .arg("30")
            .spawn()
            .unwrap(),
    );
    let m2 = tree(&src, &V2, &[]);
    let err = ctx
        .copy(Mode::Update, &src, &m2, "install", true, false)
        .unwrap_err();
    let pid = child.0.id().to_string();
    assert!(err.to_string().contains(&format!("pid {pid}")), "{err}");
    assert_eq!(read(&project.join("install/bin/atl")), "v1");
    let err = ctx
        .uninstall(SlotKind::Install, "install", true, false)
        .unwrap_err();
    assert!(err.to_string().contains("refused"), "{err}");
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    ctx.copy(Mode::Update, &src, &m2, "install", true, false)
        .unwrap();
    assert_eq!(read(&project.join("install/bin/atl")), "v2");
}

#[test]
fn a_library_the_target_lacks_is_named_and_the_tree_is_still_installed() {
    let d = Dir::new("gap");
    let a = arches();
    let project = d.0.join("proj");
    let ctx = Ctx::new(Host::Local(project.clone()), &a).unwrap();
    let src = d.0.join("src");
    let m = tree(&src, &V1, &["libc.so.6", "libatl-no-such-9.so"]);
    let r = ctx
        .copy(Mode::Install, &src, &m, "install", true, false)
        .unwrap();
    assert_eq!(r.fails.len(), 1, "{:?}", r.lines);
    assert!(r.fails[0].contains("libatl-no-such-9.so"), "{:?}", r.fails);
    assert!(project.join("install/bin/atl").exists());
}

#[test]
fn a_purge_waits_for_a_data_root_in_use() {
    let d = Dir::new("lock");
    let a = arches();
    let project = d.0.join("proj");
    let ctx = Ctx::new(Host::Local(project.clone()), &a).unwrap();
    let root = project.join("data/atl-gapps");
    std::fs::create_dir_all(&root).unwrap();
    let lock = root.join(DATA_LOCK);
    let _holder = Child(
        // `exec sleep`: the child is the lock's holder itself, so killing it frees the lock and leaves no process behind
        std::process::Command::new("sh")
            .args(["-c", "exec 9>>\"$1\" && flock -n 9 && exec sleep 30", "sh"])
            .arg(&lock)
            .spawn()
            .unwrap(),
    );
    while !lock.exists() {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(300));
    let err = ctx
        .uninstall(SlotKind::Install, "install", true, true)
        .unwrap_err();
    assert!(err.to_string().contains("holds its lock"), "{err}");
    assert!(root.exists());
}

fn riscv(isa: &str) -> Facts {
    Facts {
        machine: "riscv64".into(),
        isa: Some(isa.into()),
        hwprobe: None,
        glibc: Some("2.43".into()),
    }
}

fn manifest_of(arch: &str, isa: &str, glibc: &str) -> Manifest {
    Manifest {
        arch: arch.into(),
        isa: isa.into(),
        glibc: glibc.into(),
        ..Manifest::default()
    }
}

#[test]
fn a_tree_beyond_the_targets_isa_is_refused() {
    let a = arches();
    let facts = riscv("rv64imafdc_zicntr_zicsr_zifencei_zba");
    let err = runnable(
        &a,
        &manifest_of("riscv64", "rv64gc_zba_zbb", "2.39"),
        &facts,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("zbb") && err.contains("SIGILL"), "{err}");
    runnable(&a, &manifest_of("riscv64-gc", "rv64gc", "2.39"), &facts).unwrap();
    let with_b = riscv("rv64imafdc_zicsr_zifencei_zba_zbb");
    runnable(
        &a,
        &manifest_of("riscv64", "rv64gc_zba_zbb", "2.39"),
        &with_b,
    )
    .unwrap();
    let err = runnable(
        &a,
        &manifest_of("riscv64", "rv64gc_zba_zbb", "2.99"),
        &with_b,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("GLIBC_2.99"), "{err}");
    let x86 = Facts {
        machine: "x86_64".into(),
        isa: None,
        hwprobe: None,
        glibc: Some("2.43".into()),
    };
    let err = runnable(&a, &manifest_of("riscv64", "rv64gc_zba_zbb", "2.39"), &x86)
        .unwrap_err()
        .to_string();
    assert!(err.contains("x86_64"), "{err}");
}

#[test]
fn the_most_capable_row_the_target_contains_is_chosen() {
    let a = arches();
    assert_eq!(
        choose(&a, &riscv("rv64imafdc_zicsr_zifencei_zba_zbb"), None).unwrap(),
        "riscv64"
    );
    assert_eq!(
        choose(&a, &riscv("rv64imafdc_zicsr_zifencei_zba"), None).unwrap(),
        "riscv64-gc"
    );
    let err = choose(&a, &riscv("rv64imafdc_zicsr_zifencei_zba"), Some("riscv64"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("zbb"), "{err}");
    let err = choose(&a, &riscv("rv64imafd"), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no host build runs"), "{err}");
    let x86 = Facts {
        machine: "x86_64".into(),
        isa: None,
        hwprobe: None,
        glibc: None,
    };
    assert_eq!(choose(&a, &x86, None).unwrap(), "x86_64");
}

#[test]
fn the_isa_line_expands_g_and_implied_extensions() {
    let set = host_extensions("rv64gc_zba").unwrap();
    for e in [
        "i", "m", "a", "f", "d", "c", "zicsr", "zifencei", "zmmul", "zaamo", "zca", "zba",
    ] {
        assert!(set.contains(e), "{e} in {set:?}");
    }
    assert!(!set.contains("zbb"));
    assert!(host_extensions("armv8").is_err());
}

// Real reports, read 2026-12-16 from /proc/cpuinfo and riscv_hwprobe (keys 3 and 4) on the test hosts.
/// ademo, kernel 6.1.47: the `isa` line lists single letters only; riscv_hwprobe fails ENOSYS (before 6.4).
const ADEMO_ISA: &str = "rv64imafdc";
/// sifive, kernel 6.12.33: `isa` line, and hwprobe `ext0` (FD, C, ZBA, ZBB; bits above 5 are not read).
const SIFIVE_ISA: &str = "rv64imafdch_zicsr_zifencei_zca_zcd_zba_zbb_sscofpmf";
const SIFIVE_HWPROBE: Hwprobe = Hwprobe {
    base: 1,
    ext0: 0x28000000001b,
};
/// k3, kernel 6.18.3: hwprobe `ext0` low byte 0xff (FD, C, V, ZBA, ZBB, ZBS and two more).
const K3_HWPROBE: Hwprobe = Hwprobe {
    base: 1,
    ext0: 0x038d_bff9_ffff_00ff,
};

fn probed(isa: Option<&str>, hwprobe: Option<Hwprobe>) -> Facts {
    Facts {
        machine: "riscv64".into(),
        isa: isa.map(str::to_owned),
        hwprobe,
        glibc: Some("2.44".into()),
    }
}

#[test]
fn a_kernel_isa_line_that_predates_the_z_listing_still_fits_the_gc_row() {
    // zicsr and zifencei follow from `i` (the kernel needs both), so the 6.1 line `rv64imafdc` holds the rv64gc closure
    let set = host_extensions(ADEMO_ISA).unwrap();
    for e in ["i", "m", "a", "f", "d", "c", "zicsr", "zifencei"] {
        assert!(set.contains(e), "{e} in {set:?}");
    }
    // zba and zbb are never implied: no report, no proof
    assert!(!set.contains("zba") && !set.contains("zbb"), "{set:?}");

    let a = arches();
    let facts = probed(Some(ADEMO_ISA), None);
    assert_eq!(choose(&a, &facts, None).unwrap(), "riscv64-gc");
    assert_eq!(
        choose(&a, &facts, Some("riscv64-gc")).unwrap(),
        "riscv64-gc"
    );
    let err = choose(&a, &facts, Some("riscv64")).unwrap_err().to_string();
    assert!(
        err.contains("zba, zbb") && !err.contains("zifencei"),
        "{err}"
    );
    runnable(&a, &manifest_of("riscv64-gc", "rv64gc", "2.39"), &facts).unwrap();
    let err = runnable(
        &a,
        &manifest_of("riscv64", "rv64gc_zba_zbb", "2.39"),
        &facts,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("zba, zbb") && err.contains("SIGILL"), "{err}");
}

#[test]
fn a_missing_zba_is_still_refused() {
    let a = arches();
    // Zbb without Zba: the riscv64 row needs both
    let facts = probed(Some("rv64imafdc_zicsr_zifencei_zbb"), None);
    let err = choose(&a, &facts, Some("riscv64")).unwrap_err().to_string();
    assert!(err.contains("needs zba which"), "{err}");
    assert_eq!(choose(&a, &facts, None).unwrap(), "riscv64-gc");
    let err = runnable(
        &a,
        &manifest_of("riscv64", "rv64gc_zba_zbb", "2.39"),
        &facts,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("needs zba which"), "{err}");
    // the same through hwprobe: FD | C | ZBB (bits 0, 1, 4)
    let facts = probed(
        None,
        Some(Hwprobe {
            base: 1,
            ext0: 0x13,
        }),
    );
    let err = choose(&a, &facts, Some("riscv64")).unwrap_err().to_string();
    assert!(err.contains("needs zba which"), "{err}");
}

#[test]
fn hwprobe_decides_where_the_isa_line_is_silent() {
    let a = arches();
    let sifive = hwprobe_extensions(SIFIVE_HWPROBE);
    for e in [
        "i", "m", "a", "f", "d", "c", "zba", "zbb", "zicsr", "zifencei",
    ] {
        assert!(sifive.contains(e), "{e} in {sifive:?}");
    }
    assert!(
        !sifive.contains("v") && !sifive.contains("zbs"),
        "{sifive:?}"
    );
    // hwprobe alone (no isa line at all), and the line plus hwprobe, give the same row
    assert_eq!(
        choose(&a, &probed(None, Some(SIFIVE_HWPROBE)), None).unwrap(),
        "riscv64"
    );
    assert_eq!(
        choose(&a, &probed(Some(SIFIVE_ISA), Some(SIFIVE_HWPROBE)), None).unwrap(),
        "riscv64"
    );
    let k3 = hwprobe_extensions(K3_HWPROBE);
    for e in ["v", "zba", "zbb", "zbs"] {
        assert!(k3.contains(e), "{e} in {k3:?}");
    }
    // a line without Zba (6.1 style) plus a hwprobe that has it: hwprobe adds
    let facts = probed(Some(ADEMO_ISA), Some(SIFIVE_HWPROBE));
    assert_eq!(choose(&a, &facts, None).unwrap(), "riscv64");
    // a kernel that reports neither proves nothing
    let err = choose(&a, &probed(None, None), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("neither riscv_hwprobe"), "{err}");
}

#[test]
fn the_refusal_names_every_refused_row() {
    let a = arches();
    // no C: both riscv rows need it
    let err = choose(&a, &probed(Some("rv64imafd"), None), None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("riscv64 (isa rv64gc_zba_zbb) needs")
            && err.contains("riscv64-gc (isa rv64gc) needs"),
        "{err}"
    );
}

#[test]
fn the_probe_output_parses_with_and_without_hwprobe() {
    let f = parse_facts("machine riscv64\nisa rv64imafdc\nglibc 2.44\n").unwrap();
    assert_eq!(f, probed(Some("rv64imafdc"), None));
    let f = parse_facts(&format!(
        "machine riscv64\nisa {SIFIVE_ISA}\nhwprobe-base 1\nhwprobe-ext0 28000000001b\nglibc 2.44\n"
    ))
    .unwrap();
    assert_eq!(f, probed(Some(SIFIVE_ISA), Some(SIFIVE_HWPROBE)));
    // one key only (the kernel did not know the other): no hwprobe
    let f = parse_facts("machine riscv64\nhwprobe-base 1\n").unwrap();
    assert_eq!(f.hwprobe, None);
    assert!(parse_facts("machine riscv64\nhwprobe-base zz\nhwprobe-ext0 1\n").is_err());
}

#[test]
fn the_probe_script_runs_here_and_asks_hwprobe_only_on_riscv64() {
    let out = std::process::Command::new("sh")
        .args(["-c", PROBE_SH])
        .output()
        .unwrap();
    let facts = parse_facts(&String::from_utf8(out.stdout).unwrap()).unwrap();
    if facts.machine != "riscv64" {
        // syscall 258 is another call on other machines: never made
        assert_eq!(facts.hwprobe, None);
    }
}

#[test]
fn a_purge_removes_a_data_root_with_read_only_dirs() {
    // the product's data root: misc_ce is 0551 (atl-data-root), so a bare `rm -rf` cannot unlink what is inside it
    let d = Dir::new("purge-ro");
    let a = arches();
    let project = d.0.join("proj");
    let ctx = Ctx::new(Host::Local(project.clone()), &a).unwrap();
    let ce = project.join("data/atl-gapps/device/data/misc_ce");
    std::fs::create_dir_all(ce.join("0/com.example")).unwrap();
    std::fs::write(ce.join("0/com.example/state"), "x").unwrap();
    std::fs::set_permissions(&ce, std::fs::Permissions::from_mode(0o551)).unwrap();
    ctx.uninstall(SlotKind::Install, "install", true, true)
        .unwrap();
    assert!(!project.join("data/atl-gapps").exists());
}

#[test]
fn the_target_names_its_project_dir() {
    let home = std::env::temp_dir().join(format!("atl-project-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let asked = || {
        let out = Command::new("sh")
            .args(["-c", PROJECT_DIR_SH])
            .env("HOME", &home)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    assert_eq!(asked(), "atl-next");
    std::fs::create_dir_all(home.join("Projects/atl-next")).unwrap();
    assert_eq!(asked(), "Projects/atl-next");
    std::fs::remove_dir_all(&home).unwrap();
    assert_eq!(
        project_dir(&Host::Local(PathBuf::from("/t/p"))).unwrap(),
        "/t/p"
    );
    assert_eq!(
        slot_rel(SlotKind::Install, "repo", "x86_64").unwrap(),
        "install"
    );
    assert_eq!(
        slot_rel(SlotKind::Run, "repo", "riscv64-gc").unwrap(),
        "run/repo-riscv64-gc"
    );
}

fn installed_with_abis(arch: &str, abis: &[&str]) -> Manifest {
    Manifest {
        arch: arch.into(),
        isa: "rv64gc".into(),
        abis: abis.iter().map(|a| (*a).to_owned()).collect(),
        ..Manifest::default()
    }
}

#[test]
fn an_update_keeps_the_engines_of_the_installed_tree_and_with_is_exactly_its_set() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root");
    let arches = arches::load(root).unwrap();
    let none = dist::With::default();
    let names = |w: Result<dist::With>| w.unwrap().names;
    // the foreign abi rows of the installed manifest are its engines; the host's own abi is not one
    let engine = installed_with_abis("riscv64-gc", &["riscv64=riscv64", "arm64-v8a=arm64"]);
    assert_eq!(
        names(components_for(&arches, &none, &engine)),
        ["engine-arm64"]
    );
    let bare = installed_with_abis("riscv64-gc", &["riscv64=riscv64"]);
    assert_eq!(
        names(components_for(&arches, &none, &bare)),
        Vec::<String>::new()
    );
    // two abis of one isa are one engine
    let twice = installed_with_abis(
        "x86_64",
        &["x86_64=x86_64", "arm64-v8a=arm64", "arm64=arm64"],
    );
    assert_eq!(
        names(components_for(&arches, &none, &twice)),
        ["engine-arm64"]
    );
    // --with given: exactly that set, the installed engine dropped when it is not named
    let asked = dist::With {
        names: vec!["engine-arm".into()],
    };
    assert_eq!(
        names(components_for(&arches, &asked, &engine)),
        ["engine-arm"]
    );
    // a manifest of a row the table lacks cannot name its engines
    let gone = installed_with_abis("mips64", &[]);
    assert!(components_for(&arches, &none, &gone).is_err());
}
