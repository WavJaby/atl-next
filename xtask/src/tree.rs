// SPDX-License-Identifier: MIT
//! The AOSP tree a repo checkout builds from: always `src/aosp`. A task with AOSP task copies builds inside a mount namespace where each task copy is bind-mounted over its `src/aosp/<project>`
//! ([`enter`]: xtask re-executes itself in a [`Stage`], util-linux `unshare` + `mount`), so every path, canonical or not, is the one a plain build sees.
//! [`Stage`] is the one namespace form of the build tools: this tree, delta.rs's overlay (same stage, mounted first), the bootstrap gate's hidden dirs, the harness's staged `/system` and small-pid runs.
//! Why not a link farm (removed): javac checks `--patch-module` membership by canonical path (a farm's libcore resolved into `src-wt/` -> "package exists in another module: java.base"), and `#include "../.."` leaving an edited project resolved physically.
//! Only AOSP task copies are bound: the other upstreams (llvm-project, qemu, boringssl …) are built by their own build systems from `Layout::locate`'s real directory, so no path is resolved through another tree.
//! Plus one repo bind in every checkout: the repo's [`VENDOR_SRC`] at `src/aosp/`[`VENDOR_PROJECT`], AOSP's place for product code outside the platform tree, so our `Android.bp` modules are converted, signed and installed like the tree's. Its mount point is an empty dir xtask makes in the shared tree (no checkout holds `vendor/`, so the drift test never sees it); no build writes below it.
//! Remaining risk: `ninja` run by hand outside the namespace reads the unpatched `src/aosp`; `cargo xtask native --shell` opens a shell inside it.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail, ensure};
use atl_layout::Layout;

use crate::sources::{Checkout, Pin};

/// Set inside the namespace to the overlay set it was entered with ([`describe`]), so the re-executed xtask does not enter again. `fetch --migrate-git-dirs` looks for it in other processes.
pub const ENV: &str = "ATL_XTASK_OVERLAYS";

/// The shared AOSP tree, `src/aosp`: its root holds no checkout of its own, so only the tree-wide readers (the converter, the prune markers, manifest links) take it whole.
pub fn shared_tree(layout: &Layout) -> PathBuf {
    layout.src().join("aosp")
}

/// AOSP's keyboard files (`frameworks/base/data/keyboards`), the ones [`KEYBOARD_FILES`] lists: the input service loads the `.kcm` maps through atl-libinput at start, the app's input thread the `.kl` layout; the parcel gate hands Virtual.kcm's Parcel form to its driver.
pub fn keyboards(layout: &Layout) -> PathBuf {
    shared_tree(layout).join("frameworks/base/data/keyboards")
}

/// The keyboard files the runtime uses and where each goes below /system (AOSP's own places: InputDevice.cpp getInputDeviceConfigurationFilePathByName, `usr/keylayout` / `usr/keychars`).
pub const KEYBOARD_FILES: [(&str, &str); 3] = [
    ("Virtual.kcm", "usr/keychars"),
    ("Generic.kcm", "usr/keychars"),
    ("Generic.kl", "usr/keylayout"),
];

/// One bind mount: the task copy `copy` shown at `target` (`src/aosp/<project>`). Git needs no binds of its own: both `.git` gitfiles point into `src/.git-dirs/` (atl_layout::Layout::git_dir), which no bind covers.
#[derive(Debug, Clone, PartialEq)]
pub struct Overlay {
    /// Project path in the manifest (`frameworks/native`).
    pub project: String,
    pub copy: PathBuf,
    pub target: PathBuf,
}

/// This repo checkout's AOSP task copies, in project order. A pinned project inside an edited one is refused: the mount would hide its checkout.
pub fn overlays(layout: &Layout, checkouts: &[Checkout]) -> Result<Vec<Overlay>> {
    let shared = shared_tree(layout);
    if layout.task().is_none() {
        return Ok(Vec::new());
    }
    let mut out: Vec<Overlay> = checkouts
        .iter()
        .filter_map(|c| match &c.pin {
            Pin::Aosp(p) => {
                let l = layout.locate(&c.dir);
                let target = shared.join(p);
                l.task.is_some().then(|| Overlay {
                    project: p.clone(),
                    copy: l.dir,
                    target,
                })
            }
            _ => None,
        })
        .collect();
    out.sort_by(|a, b| a.project.cmp(&b.project));
    for o in &out {
        if let Some(inner) = checkouts.iter().find_map(|c| match &c.pin {
            Pin::Aosp(q) if Path::new(q).starts_with(&o.project) && *q != o.project => Some(q),
            _ => None,
        }) {
            bail!(
                "{inner} is a project inside the edited {}: binding the task copy would hide it",
                o.project
            );
        }
    }
    Ok(out)
}

/// The overlay set as one line: `<project>=<task copy>` joined by spaces; empty for none.
pub fn describe(overlays: &[Overlay]) -> String {
    overlays
        .iter()
        .map(|o| format!("{}={}", o.project, o.copy.display()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The copy bound at `project` in the namespace this process runs in (from [`ENV`]); None outside, or with no such bind.
pub fn bound(project: &str) -> Option<PathBuf> {
    let had = std::env::var(ENV).ok()?;
    let prefix = format!("{project}=");
    had.split(' ')
        .find_map(|e| e.strip_prefix(&prefix).map(PathBuf::from))
}

/// One mount of a [`Stage`], made in order by uid 0 of the stage's user namespace.
#[derive(Debug, Clone, PartialEq)]
pub enum Mount {
    /// `src` recursively bound at `dst` (made when missing: a dir for a dir, else an empty file); `ro` = the top mount read-only.
    Bind {
        src: PathBuf,
        dst: PathBuf,
        ro: bool,
    },
    /// An empty tmpfs at the path.
    Tmpfs(PathBuf),
    /// overlayfs with these `-o` options at `dst` (delta.rs).
    Overlay { options: String, dst: PathBuf },
    /// A symlink `link` -> `target` (on a tmpfs the stage mounted).
    Symlink { target: PathBuf, link: PathBuf },
}

/// A command's namespace, util-linux only: `unshare --user --map-root-user --mount` runs `sh`, which makes [`Mount`]s as uid 0 there, then `exec unshare --user --map-user=<uid> --map-group=<gid>`
/// runs the command as the caller's ids again (no capabilities: as a plain run), last through `unshare --user --map-current-user`: the command's own uid_map is the identity `<uid> <uid> 1`, as one plain user namespace shows it.
/// Do not drop that level: a process translating its uid through one uid_map level (atld's D-Bus EXTERNAL uid, atl-platform-host-linux cgroup_scope `bus_uid`) would send 0, and the user bus rejects it. Not a sandbox: the host's `/` stays as is (devices too); only the listed mounts change what a path shows.
/// No `--` closes the stage's own argv: the command follows `sh`'s `$0`, so a harness inserting cargo options before the first `--` finds cargo's.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stage {
    pub mounts: Vec<Mount>,
    /// An empty network namespace (loopback down): offline proof.
    pub net: bool,
    /// A pid namespace of its own (`--fork`, ended with the stage): LP32 bionic needs thread ids <= 65535.
    pub pid: bool,
    /// chroot into this dir after the mounts (a tmpfs the stage filled).
    pub root: Option<PathBuf>,
    /// Working directory, set after the mounts (a cwd inherited across them names the dir under a bind); None = the caller's.
    pub wd: Option<PathBuf>,
}

/// `s` as one single-quoted sh word.
fn quote(s: &OsStr) -> Result<String> {
    let s = s
        .to_str()
        .with_context(|| format!("{s:?} is not UTF-8: cannot pass it to sh"))?;
    Ok(format!("'{}'", s.replace('\'', r"'\''")))
}

impl Stage {
    /// The build namespace: each overlay's copy bound over its target.
    pub fn binding(overlays: &[Overlay]) -> Stage {
        Stage {
            mounts: overlays
                .iter()
                .map(|o| Mount::Bind {
                    src: o.copy.clone(),
                    dst: o.target.clone(),
                    ro: false,
                })
                .collect(),
            ..Stage::default()
        }
    }

    /// The stage's argv (program first) for caller ids `uid`/`gid`; the command's argv follows it.
    /// A bind source below an earlier tmpfs or overlay is opened as fd 3..=9 before any mount and bound through `/proc/self/fd/<n>`: by path the earlier mount hides it (the bootstrap gate binds its target back under the tmpfs over `out`).
    pub fn argv_as(&self, uid: u32, gid: u32) -> Result<Vec<OsString>> {
        let mut script = String::from("set -e\n");
        let mut covers: Vec<&Path> = Vec::new();
        let mut held = Vec::new();
        for m in &self.mounts {
            match m {
                Mount::Tmpfs(p) | Mount::Overlay { dst: p, .. } => covers.push(p),
                Mount::Bind { src, .. } if covers.iter().any(|c| src.starts_with(c)) => {
                    let fd = 3 + held.len();
                    ensure!(fd <= 9, "more than 7 bind sources below earlier mounts");
                    script.push_str(&format!("exec {fd}< {}\n", quote(src.as_os_str())?));
                    held.push(src);
                }
                _ => {}
            }
        }
        for m in &self.mounts {
            let line = match m {
                Mount::Bind { src, dst, ro } => {
                    let s = match held.iter().position(|h| *h == src) {
                        Some(i) => format!("/proc/self/fd/{}", 3 + i),
                        None => quote(src.as_os_str())?,
                    };
                    let d = quote(dst.as_os_str())?;
                    let mut l = format!(
                        "if [ ! -e {d} ]; then if [ -d {s} ]; then mkdir -p {d}; else mkdir -p \"$(dirname {d})\"; : > {d}; fi; fi\nmount --rbind {s} {d}\n"
                    );
                    if *ro {
                        l.push_str(&format!("mount -o remount,bind,ro {d}\n"));
                    }
                    l
                }
                Mount::Tmpfs(p) => {
                    let p = quote(p.as_os_str())?;
                    format!("mkdir -p {p}\nmount -t tmpfs tmpfs {p}\n")
                }
                Mount::Overlay { options, dst } => format!(
                    "mount -t overlay overlay -o {} {}\n",
                    quote(OsStr::new(options))?,
                    quote(dst.as_os_str())?
                ),
                Mount::Symlink { target, link } => format!(
                    "ln -s {} {}\n",
                    quote(target.as_os_str())?,
                    quote(link.as_os_str())?
                ),
            };
            script.push_str(&line);
        }
        script.push_str(&format!(
            "exec unshare --user --map-user={uid} --map-group={gid}"
        ));
        if self.pid {
            script.push_str(" --pid --fork --kill-child");
        }
        // chroot on the last level, after its user namespace is made: the kernel refuses CLONE_NEWUSER to a chrooted process
        script.push_str(" -- unshare --user --map-current-user");
        if let Some(r) = &self.root {
            script.push_str(&format!(" --root={}", quote(r.as_os_str())?));
        }
        if let Some(w) = &self.wd {
            script.push_str(&format!(" --wd={}", quote(w.as_os_str())?));
        }
        script.push_str(" -- \"$@\"\n");
        let mut argv: Vec<OsString> = [
            "unshare",
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
        ]
        .map(OsString::from)
        .to_vec();
        if self.net {
            argv.push("--net".into());
        }
        argv.extend(["sh", "-c"].map(OsString::from));
        argv.push(script.into());
        argv.push("sh".into());
        Ok(argv)
    }

    /// [`Stage::argv_as`] with this process's ids.
    pub fn argv(&self) -> Result<Vec<OsString>> {
        self.argv_as(
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        )
    }

    /// The stage as a command; the caller adds the program and its arguments.
    pub fn command(&self) -> Result<Command> {
        let argv = self.argv()?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        Ok(cmd)
    }
}

/// Every overlay is in effect: its target is the task copy's directory (same device + inode). Fails outside the namespace, or with the wrong copy bound.
pub fn verify(overlays: &[Overlay]) -> Result<()> {
    for o in overlays {
        let id = |p: &Path| -> Result<(u64, u64)> {
            let m = std::fs::metadata(p).with_context(|| format!("stat {}", p.display()))?;
            Ok((m.dev(), m.ino()))
        };
        ensure!(
            id(&o.target)? == id(&o.copy)?,
            "{} is not the task copy {} (xtask is outside the task-copy namespace, or another copy is bound there)",
            o.target.display(),
            o.copy.display()
        );
    }
    Ok(())
}

/// The tree path of the repo's product modules: AOSP's `vendor/<name>/` convention for code outside the platform tree.
pub const VENDOR_PROJECT: &str = "vendor/atl";
/// The repo dir shown there.
pub const VENDOR_SRC: &str = "java";

/// The repo bind: the checkout at `root`'s [`VENDOR_SRC`] over `src/aosp/`[`VENDOR_PROJECT`].
pub fn vendor_overlay(layout: &Layout, root: &Path) -> Overlay {
    Overlay {
        project: VENDOR_PROJECT.into(),
        copy: root.join(VENDOR_SRC),
        target: shared_tree(layout).join(VENDOR_PROJECT),
    }
}

/// The repo checkout at `root`'s AOSP task copies: what makes a task build differ from a plain one (build_state, the compiler cache's view). The repo bind is not among them: the checkout's own state covers it, and it holds no C/C++ a compiler cache would see.
pub fn overlays_of(root: &Path) -> Result<Vec<Overlay>> {
    let layout = Layout::of(root)?;
    overlays(&layout, &crate::sources::load(root)?.checkouts(None))
}

/// Every bind of the build namespace ([`enter`], [`verify`]): the task copies, the repo bind, then the checkout's build dir at the canonical build path (`out::build_bind`, which makes the dir on first use). A pinned project at or below the repo bind's path is refused: the bind would hide it.
pub fn binds_of(root: &Path) -> Result<Vec<Overlay>> {
    binds_with(root, crate::out::build_bind(root)?)
}

/// [`binds_of`] with the build dir's bind `build` as given: the outer process names a ram dir by path only (its contents exist only inside delta's mount).
fn binds_with(root: &Path, build: Overlay) -> Result<Vec<Overlay>> {
    let layout = Layout::of(root)?;
    let checkouts = crate::sources::load(root)?.checkouts(None);
    let mut out = overlays(&layout, &checkouts)?;
    if let Some(q) = checkouts.iter().find_map(|c| match &c.pin {
        Pin::Aosp(q) if Path::new(q).starts_with(VENDOR_PROJECT) => Some(q),
        _ => None,
    }) {
        bail!("{q} is a pinned project below the repo bind {VENDOR_PROJECT}");
    }
    out.push(vendor_overlay(&layout, root));
    out.push(build);
    Ok(out)
}

/// The AOSP file `rel` (tree-relative) as the build reads it, for a reader outside the namespace: in its task copy when one covers it, else in the shared tree.
pub fn build_file(root: &Path, rel: &str) -> Result<PathBuf> {
    let layout = Layout::of(root)?;
    Ok(overlays_of(root)?
        .into_iter()
        .find_map(|o| {
            Path::new(rel)
                .strip_prefix(&o.project)
                .ok()
                .map(|r| o.copy.join(r))
        })
        .unwrap_or_else(|| shared_tree(&layout).join(rel)))
}

/// xtask re-executed in a [`Stage`] for the checkout at `root`: `first` (delta's overlay at the build dir's real path) mounted before anything else; with `tree` Some, then every bind of [`binds_of`], [`ENV`]
/// naming them and `tree`'s variables in the re-executed xtask's environment. `tree` None = `first` only (delta's own namespace for a command outside the tree's).
pub fn stage_command(
    root: &Path,
    first: Option<Mount>,
    tree: Option<&[(&'static str, OsString)]>,
) -> Result<Command> {
    let mut stage = Stage {
        wd: Some(std::env::current_dir()?),
        ..Stage::default()
    };
    stage.mounts.extend(first);
    let mut vars: Vec<(&'static str, OsString)> = Vec::new();
    if let Some(env) = tree {
        let binds = binds_with(root, crate::out::build_path(root)?)?;
        mount_points(&binds)?;
        stage.mounts.extend(Stage::binding(&binds).mounts);
        let want = describe(&binds);
        println!("tree: bound: {want}");
        vars.push((ENV, want.into()));
        vars.extend(env.iter().cloned());
    }
    let mut cmd = stage.command()?;
    cmd.arg(std::env::current_exe().context("finding xtask's executable")?)
        .args(std::env::args_os().skip(1))
        .envs(vars);
    Ok(cmd)
}

/// `status`'s exit code, as the command's own (killed -> failure).
pub fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    match status.code() {
        Some(c) => ExitCode::from(u8::try_from(c).unwrap_or(1)),
        None => ExitCode::FAILURE,
    }
}

/// Run the rest of this xtask invocation in the build namespace (task copies, repo bind, build dir; [`binds_of`]): Some(exit code) = re-executed there (pool tier: delta.rs entered none), the caller returns it;
/// None = already inside, every bind verified. `env` goes into the re-executed xtask's environment (`out::pending_target`).
pub fn enter(root: &Path, env: &[(&'static str, OsString)]) -> Result<Option<ExitCode>> {
    if let Ok(had) = std::env::var(ENV) {
        let binds = binds_of(root)?;
        let want = describe(&binds);
        ensure!(
            had == want,
            "entered the task-copy namespace with [{had}], the checkout now has [{want}]"
        );
        verify(&binds)?;
        return Ok(None);
    }
    // a pool dir is made before it is bound (a ram dir is delta's, made before its stage)
    crate::out::ensure(root)?;
    let status = stage_command(root, None, Some(env))?
        .status()
        .context("running unshare (build namespace)")?;
    Ok(Some(exit_code(status)))
}

/// Makes the mount points xtask owns and checks the others exist.
fn mount_points(overlays: &[Overlay]) -> Result<()> {
    for o in overlays {
        // the repo bind's mount point is xtask's to make: an empty dir in the shared tree; a task copy's is its src/ checkout
        if o.project == VENDOR_PROJECT {
            std::fs::create_dir_all(&o.target)
                .with_context(|| format!("making the mount point {}", o.target.display()))?;
        }
        // the canonical build path's mount point: empty and read-only, so outside every namespace a write there fails
        if o.project == crate::out::CANONICAL && !o.target.is_dir() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(&o.target)
                .with_context(|| format!("making the mount point {}", o.target.display()))?;
            std::fs::set_permissions(&o.target, std::fs::Permissions::from_mode(0o555))?;
        }
        ensure!(
            o.target.is_dir(),
            "{} is missing: the task copy needs its src/ checkout as mount point (cargo xtask fetch --execute)",
            o.target.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(path: &str) -> Checkout {
        Checkout {
            dir: Path::new("aosp").join(path),
            url: None,
            rev: "refs/tags/t".into(),
            commit: "c".into(),
            sparse: Vec::new(),
            pin: Pin::Aosp(path.into()),
            licence_key: "aosp".into(),
        }
    }

    /// Workspace with src/aosp/{a/b,a/c} and a task copy of a/b.
    fn workspace(tag: &str) -> PathBuf {
        let ws = std::env::temp_dir().join(format!("xtask-tree-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let layout = Layout::new(&ws, None);
        for d in ["aosp/a/b", "aosp/a/c"] {
            std::fs::create_dir_all(ws.join("src").join(d)).unwrap();
            let store = layout.git_dir(Path::new(d));
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(
                ws.join("src").join(d).join(".git"),
                format!("gitdir: {}\n", store.display()),
            )
            .unwrap();
        }
        let copy = ws.join("src-wt/t/aosp/a/b");
        std::fs::create_dir_all(&copy).unwrap();
        // a worktree of the shared checkout, as `xtask patch --edit` makes it
        let gitdir = layout.git_dir(Path::new("aosp/a/b")).join("worktrees/b");
        std::fs::write(copy.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        std::fs::write(copy.join("patched"), "").unwrap();
        ws
    }

    /// Golden argv, written from the stage's spec: outer `unshare` root-mapped with its own mount namespace, `sh` mounting in order, then the caller's ids again (uid 1000 / gid 100 here), cwd after the mounts;
    /// per overlay one recursive bind of the task copy over its target, nothing for git (the git dir lives in the store, outside the bound tree); the command follows `$0` with no `--` of the stage's own.
    #[test]
    fn stage_argv() {
        let o = Overlay {
            project: "a/b".into(),
            copy: "/c it's".into(),
            target: "/t".into(),
        };
        let mut s = Stage::binding(&[o]);
        s.wd = Some("/w".into());
        let argv = s.argv_as(1000, 100).unwrap();
        let words: Vec<&str> = argv.iter().map(|w| w.to_str().unwrap()).collect();
        assert_eq!(
            words[..8],
            [
                "unshare",
                "--user",
                "--map-root-user",
                "--mount",
                "--propagation",
                "private",
                "sh",
                "-c"
            ]
        );
        assert_eq!(words[9], "sh");
        assert_eq!(words.len(), 10);
        assert!(!words.contains(&"--"), "{words:?}");
        let want = "set -e\n\
            if [ ! -e '/t' ]; then if [ -d '/c it'\\''s' ]; then mkdir -p '/t'; else mkdir -p \"$(dirname '/t')\"; : > '/t'; fi; fi\n\
            mount --rbind '/c it'\\''s' '/t'\n\
            exec unshare --user --map-user=1000 --map-group=100 -- unshare --user --map-current-user --wd='/w' -- \"$@\"\n";
        assert_eq!(words[8], want);
        // the other stage forms: offline, own pids, a filled root
        let s = Stage {
            mounts: vec![
                Mount::Tmpfs("/r".into()),
                Mount::Symlink {
                    target: "usr/lib".into(),
                    link: "/r/lib".into(),
                },
                Mount::Bind {
                    src: "/s".into(),
                    dst: "/r/system".into(),
                    ro: true,
                },
                Mount::Overlay {
                    options: "lowerdir=/l".into(),
                    dst: "/d".into(),
                },
            ],
            net: true,
            pid: true,
            root: Some("/r".into()),
            wd: None,
        };
        let argv = s.argv_as(1, 2).unwrap();
        assert_eq!(argv[6], "--net");
        let script = argv[9].to_str().unwrap();
        for line in [
            "mkdir -p '/r'\nmount -t tmpfs tmpfs '/r'\n",
            "ln -s 'usr/lib' '/r/lib'\n",
            "mount --rbind '/s' '/r/system'\nmount -o remount,bind,ro '/r/system'\n",
            "mount -t overlay overlay -o 'lowerdir=/l' '/d'\n",
            "exec unshare --user --map-user=1 --map-group=2 --pid --fork --kill-child -- unshare --user --map-current-user --root='/r' -- \"$@\"\n",
        ] {
            assert!(script.contains(line), "{line:?} not in {script:?}");
        }
    }

    /// A source below an earlier tmpfs is opened before any mount and bound by fd: by path the tmpfs would hide it (the bootstrap gate's target under `out`).
    #[test]
    fn stage_binds_a_hidden_source_by_fd() {
        let s = Stage {
            mounts: vec![
                Mount::Tmpfs("/o".into()),
                Mount::Bind {
                    src: "/o/t".into(),
                    dst: "/o/t".into(),
                    ro: false,
                },
                Mount::Bind {
                    src: "/x".into(),
                    dst: "/y".into(),
                    ro: false,
                },
            ],
            ..Stage::default()
        };
        let argv = s.argv_as(1, 2).unwrap();
        let script = argv[8].to_str().unwrap();
        assert!(
            script.starts_with("set -e\nexec 3< '/o/t'\nmkdir -p '/o'\n"),
            "{script}"
        );
        assert!(
            script.contains("mount --rbind /proc/self/fd/3 '/o/t'\n"),
            "{script}"
        );
        assert!(script.contains("mount --rbind '/x' '/y'\n"), "{script}");
    }

    /// The stage really binds: a dir bound over another shows the source's file at the target, as the caller's own uid (Linux with util-linux and unprivileged user namespaces; the gates run here).
    #[test]
    fn stage_binds_as_the_caller() {
        let ws = std::env::temp_dir().join(format!("xtask-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("dst")).unwrap();
        std::fs::write(ws.join("src/mark"), "copy").unwrap();
        let s = Stage::binding(&[Overlay {
            project: "p".into(),
            copy: ws.join("src"),
            target: ws.join("dst"),
        }]);
        let o = s
            .command()
            .unwrap()
            .args([
                "sh",
                "-c",
                "cat \"$1\"/mark; id -u; tr -s ' ' < /proc/self/uid_map",
                "sh",
            ])
            .arg(ws.join("dst"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&o.stdout);
        assert!(
            o.status.success(),
            "{text} {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let uid = rustix::process::getuid().as_raw();
        // the command's uid_map is the identity (one plain user namespace's view: atld's bus uid reads one level)
        assert_eq!(text, format!("copy{uid}\n {uid} {uid} 1\n"));
        std::fs::remove_dir_all(&ws).unwrap();
    }

    /// The repo bind: the checkout's java/ at src/aosp/vendor/atl (AOSP's vendor/<name> place), whatever the task.
    #[test]
    fn repo_bind_shape() {
        let ws = Path::new("/ws");
        let want = Overlay {
            project: "vendor/atl".into(),
            copy: "/repo/java".into(),
            target: "/ws/src/aosp/vendor/atl".into(),
        };
        for task in [None, Some("t")] {
            assert_eq!(
                vendor_overlay(&Layout::new(ws, task), Path::new("/repo")),
                want
            );
        }
    }

    #[test]
    fn overlays_follow_task_copies() {
        let ws = workspace("set");
        let layout = Layout::new(&ws, Some("t"));
        let all = [checkout("a/c"), checkout("a/b")];
        let o = overlays(&layout, &all).unwrap();
        assert_eq!(
            o,
            [Overlay {
                project: "a/b".into(),
                copy: ws.join("src-wt/t/aosp/a/b"),
                target: ws.join("src/aosp/a/b"),
            }]
        );
        assert_eq!(
            describe(&o),
            format!("a/b={}", ws.join("src-wt/t/aosp/a/b").display())
        );
        // main: no task copies
        assert!(overlays(&Layout::new(&ws, None), &all).unwrap().is_empty());
        // a pinned project inside the edited one
        let e = format!(
            "{:#}",
            overlays(&layout, &[checkout("a/b"), checkout("a/b/n")]).unwrap_err()
        );
        assert!(
            e.contains("a/b/n is a project inside the edited a/b"),
            "{e}"
        );
        // outside the namespace the overlay is not in effect: verify must fire
        let e = format!("{:#}", verify(&o).unwrap_err());
        assert!(e.contains("outside the task-copy namespace"), "{e}");
        std::fs::remove_dir_all(&ws).unwrap();
    }
}
