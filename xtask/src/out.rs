// SPDX-License-Identifier: AGPL-3.0-or-later
//! Build dirs: the out dir a checkout builds into when `--out` / `--java-out` is not given.
//!
//! Pool `<workspace>/out/pool` (one copy-on-write filesystem where the host has one): `ws/<id>` per checkout -- `repo` for the main checkout, the git worktree name otherwise (`.git/worktrees/<name>`), so no record file exists -- and `base/<commit>`, main's published builds: copies of `ws/land` taken by land after a green verify (`land::LAND_WT`, [`publish`]).
//! The first command that needs a checkout's dir makes it ([`ensure`]): a copy of the newest base whose commit is an ancestor of HEAD (else the newest base, else an empty dir), into a temp name renamed into place, so a half copy is never a build dir. Its `.base` names the base.
//! The copy is one interface with two capability tiers (probed per copy, never by host name): `reflink` (`cp --reflink=always`, extents shared, ~2-3 s for main's 100k-entry build on btrfs) and the baseline `copy` (`cp -a`, any filesystem). The create line names the tier; `pool/tier-<name>.count` counts each.
//! Every build sees its dir at [`CANONICAL`] (the build namespace binds it there), so a base copy stays valid at its new real path.
//! A process that resolves the dir holds its lock shared until it exits (`build_pool::hold_dir`); create, delete and prune take it exclusive, so a dir is never deleted under a build.
//! The checkout's `target/` is a symlink to its dir's `target/` (the only per-checkout switch cargo reads with no tracked file or env var), settled when the outermost process ends ([`settle_target`]): the xtask binary running from the previous `target/` must outlive the swap.
//! Before that, from `git worktree add` on, it links to `<pool>/boot/<id>` (the post-checkout hook [`install_hook`] writes on every xtask run), so cargo's bootstrap build of xtask lands on the pool; settle moves or removes it. A real `target/` happens only for a worktree made before the hook; settle removes it and counts it (`pool/target-real.count`, else `target-boot.count`).
//! A dir leaves with its checkout (land `Cleanup`, [`leave`]), together with the checkout's run dir (out_run.rs, same id and lock); `out prune` deletes the build and run dirs of checkouts removed outside xtask and every base but the newest [`KEEP_BASES`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Mutex;

use anyhow::{Context, Result, bail, ensure};
use atl_layout::Layout;

use crate::build_pool::{self, DirLock};
use crate::git::git;
use crate::out_prune::{self, Outcome};
use crate::red_logs;
use crate::unit_use;

/// The pool root, workspace-relative.
pub const POOL: &str = "out/pool";
/// The main checkout's id; a worktree of that name is refused.
pub const MAIN_ID: &str = "repo";
/// The land worktree's id (`land::LAND_WT`): the one build dir published as a base.
pub const LAND_ID: &str = "land";
/// Bases `out prune` keeps: the newest. An older one stays while a ram dir's record names it; a copy of a base holds the bases lock ([`make`]).
pub const KEEP_BASES: usize = 1;
/// Complete arch parts `out prune` keeps per arch: the newest, plus every part a ram dir's record names (out.rs `part`).
pub const KEEP_PARTS: usize = 1;
/// In an arch part's subtree (`<arch>/`): its record, `commit=`, `arch=`, `base=`; written before the rename, so a complete part has it.
pub(crate) const PART_FILE: &str = ".part";
/// A checkout's cargo target dir: a link to its build dir's `target/`.
const TARGET: &str = "target";
/// In a build dir: the commit of the base it was copied from.
pub(crate) const BASE_FILE: &str = ".base";
/// A build dir's bootstrap-gate target (bootstrap_gate.rs). Its cargo units key on the checkout path: refresh keeps it (out_prune::DIR_ROOTS), publish leaves it out.
pub const BOOTSTRAP_DIR: &str = "bootstrap";
/// Driver probe dirs `<build dir>/<family>` (harness vk_driver.rs, egl_driver.rs): cargo outputs of the probe and driver, regenerable, so they live and go with the checkout's build dir (ram tier for a child, shared from the base by reflink) instead of the root disk.
pub const FAMILIES: [&str; 2] = ["vk-driver", "egl-driver"];

/// The checkout at `root`'s dir of driver probe `family` ([`FAMILIES`]), inside its build dir.
pub fn family_dir(root: &Path, family: &str) -> Result<PathBuf> {
    Ok(dir_of(Layout::of(root)?.workspace(), &checkout_id(root)?).join(family))
}

/// `out` subcommands.
#[derive(clap::Subcommand)]
pub enum Out {
    /// This checkout's build dir, its base, its `target/` link, its run dir, and the pool: free space, bases, arch parts (size, and whether `out prune` keeps each), every build dir.
    Show {
        /// Print only this checkout's run dir (out_run.rs: app data roots and bulky regenerable run data, never cited by a report), making it when missing.
        #[arg(long)]
        run: bool,
        /// Print only this checkout's own paths, as one JSON object; makes nothing. A path may not exist yet; `run_dir` is null until made, `run_dirs` lists where it can be made, `store_dir` is null without a ram store, `task_copies` is null on main or a detached HEAD.
        #[arg(long, conflicts_with = "run")]
        json: bool,
    },
    /// Deletes the build dirs and run dirs whose checkout is gone, every base but the newest, and each live checkout's kept gate logs past the newest runs per bucket (red_logs.rs) (dry run unless --execute).
    ///
    /// A dir a build or another process holds is skipped with a line saying so. With --tasks: instead, the task dirs `out/<task>/` whose worktree, unmerged branch and processes are gone (out_tasks.rs: classes keep / live / orphan / unknown; only orphans are removed). With --units: instead, the cargo units and incremental sessions no build used for --older-than days, and the incremental dirs no kept unit owns, in every build dir plus a real `repo/target`, which no build dir owns; use is what each recorded build wrote (`<tree>/.atl-unit-use.json`), a unit with no entry is judged by its fingerprint dir's mtime.
    Prune {
        /// Prune cargo units and incremental sessions instead of dirs.
        #[arg(long)]
        units: bool,
        /// Prune orphan task dirs at the top of `out/` instead of build dirs.
        #[arg(long, conflicts_with = "units")]
        tasks: bool,
        /// With --units: stale after this many days since the last build that used the unit.
        #[arg(long, value_name = "DAYS", default_value_t = out_prune::PRUNE_AFTER_DAYS)]
        older_than: u64,
        /// Delete (default: print the plan only).
        #[arg(long)]
        execute: bool,
    },
    /// Remakes this checkout's build dir on delta tier `ram` or `pool` (delta.rs), dropping the current dir (dry run unless --execute).
    ///
    /// Build commands choose the tier when they make a dir: `ram` for a child when `delta.ram_store` is set, RAM-backed and its build class fits, else `pool`. A ram dir keeps its tier: a build the store refuses, holds for land or never fits is refused and the dir kept (`delta-refused`); only a new dir takes the pool on refusal. Moving a ram dir to the pool is this command's explicit drop. `pool` is the baseline. Refused while a command of the checkout runs.
    Tier {
        /// `ram` or `pool`.
        #[arg(value_parser = ["ram", "pool"])]
        tier: String,
        /// Drop and remake (default: print the plan only).
        #[arg(long)]
        execute: bool,
    },
    /// Publishes this checkout's `<arch>/` subtree (a cross host's outputs, `native::host_out`) as arch part `pool/part/<arch>/<HEAD>/<arch>` (dry run unless --execute).
    ///
    /// Refused, each by name, unless: `<arch>` is a cross `[host]` row; HEAD is a base; `git status --porcelain` is empty; no task copy is bound; the arch dir's `built-from` is this source state; the dir's lower is a `pool/base` commit that is an ancestor of HEAD and holds no `<arch>/` entry. Before publishing, the arch dir's units no recorded build used for the land window are pruned (in the namespace for a ram dir).
    Part {
        /// The cross host: a `[host]` row other than the build machine.
        #[arg(long)]
        arch: String,
        /// Publish (default: print the plan only).
        #[arg(long)]
        execute: bool,
        /// Internal: the unit prune child of --arch, run in the checkout (`part_prune`).
        #[arg(long, hide = true)]
        prune_units: bool,
    },
}

/// The copy tiers of [`copy_tree`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Reflink,
    Copy,
}

impl Tier {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Tier::Reflink => "reflink",
            Tier::Copy => "copy",
        }
    }
}

pub fn pool(ws: &Path) -> PathBuf {
    ws.join(POOL)
}

/// The build dir of checkout `id`.
pub fn dir_of(ws: &Path, id: &str) -> PathBuf {
    pool(ws).join("ws").join(id)
}

/// The workspace of a build dir path ([`dir_of`]'s inverse).
fn workspace_of(dir: &Path) -> Option<&Path> {
    dir.ancestors().nth(4)
}

/// The workspace whose build-dir pool holds `dst`, when it does: only a copy into the pool writes the pool's metadata.
fn pool_ws(dst: &Path) -> Option<&Path> {
    let ws = workspace_of(dst)?;
    dst.starts_with(pool(ws)).then_some(ws)
}

pub fn base_of(ws: &Path, commit: &str) -> PathBuf {
    pool(ws).join("base").join(commit)
}

/// The id of the checkout at `root`: [`MAIN_ID`] for the main checkout, else its worktree name.
pub fn checkout_id(root: &Path) -> Result<String> {
    let git_dir = git(Some(root), &["rev-parse", "--absolute-git-dir"])?;
    let common = git(
        Some(root),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    id_of(Path::new(&git_dir), Path::new(&common))
}

fn id_of(git_dir: &Path, common: &Path) -> Result<String> {
    if git_dir == common {
        return Ok(MAIN_ID.to_owned());
    }
    let name = git_dir
        .strip_prefix(common.join("worktrees"))
        .ok()
        .and_then(|rest| rest.to_str())
        .filter(|n| !n.is_empty() && !n.contains('/') && !n.starts_with('.'))
        .with_context(|| {
            format!(
                "{} is neither {} nor a worktree dir under it",
                git_dir.display(),
                common.display()
            )
        })?;
    ensure!(
        name != MAIN_ID,
        "worktree name {MAIN_ID:?} is the main checkout's build dir id: rename the worktree (`git worktree move`)"
    );
    Ok(name.to_owned())
}

/// The ids of every checkout of the repository whose git common dir is `common`: the main checkout and each linked worktree whose checkout dir exists.
fn live_ids(common: &Path) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::from([MAIN_ID.to_owned()]);
    let worktrees = common.join("worktrees");
    if worktrees.is_dir() {
        for entry in std::fs::read_dir(&worktrees)
            .with_context(|| format!("reading {}", worktrees.display()))?
        {
            let git_dir = entry?.path();
            let gitfile = git_dir.join("gitdir");
            let Ok(text) = std::fs::read_to_string(&gitfile) else {
                continue;
            };
            // `gitdir` names the worktree's `.git` file; its parent is the checkout
            if Path::new(text.trim()).parent().is_some_and(Path::exists)
                && let Some(name) = git_dir.file_name().and_then(|n| n.to_str())
            {
                ids.insert(name.to_owned());
            }
        }
    }
    Ok(ids)
}

/// The out dir for `--out` / `--java-out` of the checkout at `root`: the explicit dir, else the checkout's build dir (made if missing), held shared until exit. Inside the build namespace that is [`CANONICAL`].
pub fn out_dir(root: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(std::path::absolute(dir)?);
    }
    let ws = Layout::of(root)?.workspace().to_owned();
    let (_, dir) = ensure_held(root)?;
    if crate::tree::bound(CANONICAL).as_deref() == Some(dir.as_path()) {
        return Ok(ws.join(CANONICAL));
    }
    Ok(dir)
}

/// The checkout's id and build dir, made when missing: copied from a base, else empty; a copy gives the checkout the base's mtimes where its content is the base's (`checkout_stamps`). Prints one line when it makes one.
pub fn ensure(root: &Path) -> Result<(String, PathBuf)> {
    make(root, true)
}

/// [`ensure`]; `restore` = [`restore_stamps`] after a base copy. False when outputs the base did not build will be carried into the dir (`checkout_stamps` module doc).
fn make(root: &Path, restore: bool) -> Result<(String, PathBuf)> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let id = checkout_id(root)?;
    let dir = dir_of(&ws, &id);
    if present(&dir)? {
        unmounted_ram(&dir, &id)?;
        return Ok((id, dir));
    }
    let _lock = build_pool::lock_dir(&ws, &id, || {
        eprintln!("out: ws/{id} is being made or deleted by another process, waiting")
    })?;
    if present(&dir)? {
        unmounted_ram(&dir, &id)?;
        return Ok((id, dir));
    }
    let parent = dir.parent().context("build dir has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    // held over the copy: prune must not delete the picked base under it
    let _bases = crate::delta::bases_lock(&ws)?;
    let pick = pick_base(root, &ws)?;
    let line = match pick.as_ref() {
        Some(c) => {
            let tier = copy_tree(&base_of(&ws, c), &dir, Some(c), &[])?;
            count_tier(&ws, tier);
            let stamps = if restore {
                restore_stamps(root, &base_of(&ws, c))?
            } else {
                "mtimes kept: outputs carried in".to_owned()
            };
            let forgot = forget_runs_reading(&dir, &foreign_paths(&ws, &id, false))?;
            format!(
                "out: ws/{id} from base/{c} ({}); {stamps}; {forgot} test/bin unit(s) reading a path this checkout's builds do not see forgotten",
                tier.name()
            )
        }
        None => {
            std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
            format!(
                "out: ws/{id} new and empty: no base under {} (a build from zero)",
                pool(&ws).join("base").display()
            )
        }
    };
    println!("{line}");
    Ok((id, dir))
}

/// The base a new dir of the checkout at `root` starts from: the newest base that is an ancestor of HEAD, else the newest; None without bases.
pub(crate) fn pick_base(root: &Path, ws: &Path) -> Result<Option<String>> {
    let bases = bases(ws)?;
    let pick = bases
        .iter()
        .find(|c| git(Some(root), &["merge-base", "--is-ancestor", c, "HEAD"]).is_ok())
        .or(bases.first());
    Ok(pick.cloned())
}

/// The part of `arch` a ram dir of the checkout at `root` lays: the newest complete part whose commit is an ancestor of HEAD ([`parts_of`] order); None without one.
/// A newer part on a sibling branch is not picked.
pub(crate) fn pick_part(root: &Path, ws: &Path, arch: &str) -> Result<Option<String>> {
    let (complete, _) = parts_of(ws, arch)?;
    Ok(complete
        .into_iter()
        .find(|c| git(Some(root), &["merge-base", "--is-ancestor", c, "HEAD"]).is_ok()))
}

/// Refuses a ram dir (delta.rs) seen outside its namespace: there it is the empty mount point, and a build would write the pool under the overlay's place.
fn unmounted_ram(dir: &Path, id: &str) -> Result<()> {
    unmounted_ram_at(dir, id, crate::delta::stage().is_some())
}

/// [`unmounted_ram`] with `inside` = this process runs in a delta namespace.
pub(crate) fn unmounted_ram_at(dir: &Path, id: &str, inside: bool) -> Result<()> {
    ensure!(
        inside || !dir.join(crate::delta::RECORD).exists(),
        "ws/{id} is a ram delta (delta.rs): reachable only inside its namespace, which build commands enter; this command runs outside it"
    );
    Ok(())
}

/// The paths a base's units may name in `env!` values (bases are built by land: checkout `wt/land`, dir `ws/land`, cargo target either `wt/land/target` or `ws/land/target`) that the builds of checkout `id`'s new dir do not see as that dir's own; `ram` = the dir is a ram delta (delta.rs).
/// Another checkout: all of land's (its own checkout and dir differ). Land on the pool: none (`wt/land/target` links to `ws/land/target`). Land on ram: `wt/land/target`, which links to `pool/boot/land` there (out::settle_target): inside the namespace only `ws/land` shows the overlay (2026-11-22: atl-bionic tests/shape.rs read an empty boot dir as OUT_DIR on land's first ram build).
pub(crate) fn foreign_paths(ws: &Path, id: &str, ram: bool) -> Vec<PathBuf> {
    let land = ws.join(crate::land::LAND_WT);
    match (id == LAND_ID, ram) {
        (false, _) => vec![land, dir_of(ws, LAND_ID)],
        (true, false) => Vec::new(),
        (true, true) => vec![land.join(TARGET)],
    }
}

/// Deletes, in the cargo roots of build dir `dir` (out_prune::DIR_ROOTS), the fingerprint of every test or bin unit whose rustc dep-info records an `env!` value under one of `foreign` ([`foreign_paths`]), so cargo rebuilds it. Returns how many.
/// Why: a unit's key leaves out the checkout and target path, so a base's units are fresh in any checkout; an executable reading `env!("CARGO_MANIFEST_DIR" | "OUT_DIR" | "CARGO_TARGET_TMPDIR")` at run time then reads the path its builder saw (2026-11-17: atl-bionic tests/shape.rs failed 3 tests while ws/land was remade).
/// Executables only: they are leaves (rebuilding one rebuilds nothing else); libs take those values at compile time (`include!`) from outputs equal to the copy's. A lib reading one at run time would need adding here.
/// Retired when cargo runs at one canonical checkout and target path, as native's out dir already does ([`CANONICAL`]): base units are then valid as they are.
pub(crate) fn forget_runs_reading(dir: &Path, foreign: &[PathBuf]) -> Result<usize> {
    let needles: Vec<String> = foreign
        .iter()
        .map(|p| format!("={}/", p.display()))
        .collect();
    let mut n = 0;
    for root in out_prune::DIR_ROOTS {
        for fp in fingerprint_dirs(&dir.join(root))? {
            if reads_any(&fp, &needles)? {
                std::fs::remove_dir_all(&fp)
                    .with_context(|| format!("removing {}", fp.display()))?;
                n += 1;
            }
        }
    }
    Ok(n)
}

/// Whether cargo unit dir `fp` (`<profile>/.fingerprint/<pkg>-<hash>`) is a test or bin whose dep-info (`<profile>/deps/<target>-<hash>.d`) has an `# env-dep:` line containing one of `needles`.
fn reads_any(fp: &Path, needles: &[String]) -> Result<bool> {
    if needles.is_empty() {
        return Ok(false);
    }
    let Some(hash) = fp
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit_once('-'))
        .map(|(_, h)| format!("-{h}"))
    else {
        return Ok(false);
    };
    let executable = std::fs::read_dir(fp)?.flatten().any(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|s| s.starts_with("test-") || s.starts_with("bin-"))
    });
    let Some(deps) = fp.parent().and_then(Path::parent).map(|p| p.join("deps")) else {
        return Ok(false);
    };
    if !executable || !deps.is_dir() {
        return Ok(false);
    }
    for e in std::fs::read_dir(&deps)?.flatten() {
        let p = e.path();
        let ours = p.extension().is_some_and(|x| x == "d")
            && p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with(&hash));
        if ours
            && std::fs::read_to_string(&p).is_ok_and(|t| {
                t.lines().any(|l| {
                    l.starts_with("# env-dep:") && needles.iter().any(|n| l.contains(n.as_str()))
                })
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The unit dirs of every `.fingerprint` under cargo target dir `target`: `<profile>/.fingerprint/*` and `<triple>/<profile>/.fingerprint/*`.
fn fingerprint_dirs(target: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut walk = vec![(target.to_owned(), 0)];
    while let Some((d, depth)) = walk.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            if !e.file_type()?.is_dir() {
                continue;
            }
            let p = e.path();
            if e.file_name() == ".fingerprint" {
                found.extend(std::fs::read_dir(&p)?.flatten().map(|u| u.path()));
            } else if depth < 2 {
                walk.push((p, depth + 1));
            }
        }
    }
    Ok(found)
}

/// The checkout at `root` gets `base`'s recorded mtimes where its content is the recorded one, now elsewhere. Returns the line part. A base published before stamps existed restores nothing: every path gets now.
pub(crate) fn restore_stamps(root: &Path, base: &Path) -> Result<String> {
    let file = base.join(crate::checkout_stamps::FILE);
    let Ok(text) = std::fs::read_to_string(&file) else {
        crate::checkout_stamps::restore(root, "")?;
        return Ok(format!(
            "no {}: mtimes set to now",
            crate::checkout_stamps::FILE
        ));
    };
    let (n, m) = crate::checkout_stamps::restore(root, &text)?;
    Ok(format!("restored {n} of {m} mtimes"))
}

/// [`ensure`], then a shared hold until [`after_build`]: refresh, leave and prune skip or wait for the dir meanwhile. For a build that writes its own tree there.
pub fn ensure_held(root: &Path) -> Result<(String, PathBuf)> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let (id, dir) = ensure(root)?;
    hold(&ws, &id)?;
    Ok((id, dir))
}

/// Whether `path` exists as a dir or a link; a link is not followed.
pub(crate) fn present(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Base commits, newest first (by the base dir's mtime: publish order). Temp names (`.`-prefixed) are skipped.
pub(crate) fn bases(ws: &Path) -> Result<Vec<String>> {
    let dir = pool(ws).join("base");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for e in rd {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !e.file_type()?.is_dir() {
            continue;
        }
        found.push((e.metadata()?.modified()?, name));
    }
    found.sort();
    Ok(found.into_iter().rev().map(|(_, n)| n).collect())
}

/// Which tier copies `src` into `dst_parent`: a regular file of `src` reflinked into `dst_parent` succeeds -> `Reflink`, else `Copy`. Probes the real pair, not the host: a source off the pool's filesystem is a `Copy`.
/// Reads `src` only when it holds a top-level file: a write there would bump a base's mtime, the order [`bases`] ranks by, so the base just copied would rank newest. An empty `src` gets a probe file of its own (nothing to rank yet).
pub fn probe(src: &Path, dst_parent: &Path) -> Result<Tier> {
    let pid = std::process::id();
    let to = dst_parent.join(format!(".atl-reflink-probe-{pid}"));
    let existing = std::fs::read_dir(src)
        .with_context(|| format!("reading {}", src.display()))?
        .filter_map(Result::ok)
        .find(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path());
    let (from, made) = match existing {
        Some(f) => (f, false),
        None => {
            let f = src.join(format!(".atl-reflink-probe-{pid}"));
            std::fs::write(&f, b"x").with_context(|| format!("writing {}", f.display()))?;
            (f, true)
        }
    };
    let ok = Command::new("cp")
        .arg("--reflink=always")
        .arg(&from)
        .arg(&to)
        .stderr(std::process::Stdio::null())
        .status()
        .context("running cp")?
        .success();
    if made {
        let _ = std::fs::remove_file(&from);
    }
    let _ = std::fs::remove_file(&to);
    Ok(if ok { Tier::Reflink } else { Tier::Copy })
}

/// Copies dir `src` to the absent `dst` with the probed tier, through a temp name renamed into place; `base` (when given) goes to `dst/.base`; the paths of `skip`, relative to `src`, are left out (a nested one is copied, then removed: no data written where the copy is a reflink). Returns the tier.
pub fn copy_tree(src: &Path, dst: &Path, base: Option<&str>, skip: &[&str]) -> Result<Tier> {
    // outside its namespace a ram dir is its empty mount point: a copy of it would be a base holding only the record
    ensure!(
        !src.join(crate::delta::RECORD).exists(),
        "{} is a ram dir's mount point (delta.rs): its content is lower + upper, never this dir",
        src.display()
    );
    if let Some(ws) = pool_ws(dst) {
        crate::disk_floor::pool_gate(ws, &crate::ws_config::load(ws)?)?;
    }
    let parent = dst.parent().context("copy target has no parent")?;
    let name = dst
        .file_name()
        .context("copy target has no name")?
        .to_string_lossy();
    let tmp = parent.join(format!(".{name}.tmp-{}", std::process::id()));
    remove_tree(&tmp)?;
    let tier = probe(src, parent)?;
    let mut entries = Vec::new();
    for e in std::fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let e = e?;
        if !e.file_name().to_str().is_some_and(|n| skip.contains(&n)) {
            entries.push(e.path());
        }
    }
    std::fs::create_dir(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    if !entries.is_empty() {
        let mut cp = Command::new("cp");
        cp.arg("-a");
        if tier == Tier::Reflink {
            cp.arg("--reflink=always");
        }
        let status = cp
            .arg("-t")
            .arg(&tmp)
            .arg("--")
            .args(&entries)
            .status()
            .context("running cp")?;
        if !status.success() {
            let _ = remove_tree(&tmp);
            bail!(
                "cp -a ({}) {} -> {} failed: {status}",
                tier.name(),
                src.display(),
                tmp.display()
            );
        }
    }
    for nested in skip.iter().filter(|s| s.contains('/')) {
        remove_tree(&tmp.join(nested))?;
    }
    // the top dir keeps src's mode and mtime, as `cp -a -T` gave it: `bases` ranks by mtime
    let meta = std::fs::metadata(src).with_context(|| format!("reading {}", src.display()))?;
    std::fs::set_permissions(&tmp, meta.permissions())
        .with_context(|| format!("setting the mode of {}", tmp.display()))?;
    let mtime = meta
        .modified()
        .with_context(|| format!("reading the mtime of {}", src.display()))?;
    std::fs::File::open(&tmp)
        .and_then(|d| d.set_modified(mtime))
        .with_context(|| format!("setting the mtime of {}", tmp.display()))?;
    let mark = tmp.join(BASE_FILE);
    match base {
        Some(c) => std::fs::write(&mark, format!("{c}\n"))
            .with_context(|| format!("writing {}", mark.display()))?,
        None => {
            let _ = std::fs::remove_file(&mark);
        }
    }
    std::fs::rename(&tmp, dst)
        .with_context(|| format!("renaming {} -> {}", tmp.display(), dst.display()))?;
    Ok(tier)
}

/// Adds one to `pool/tier-<name>.count`. Read-modify-write without a lock: two copies ending at once may count one; the count is a tier-usage signal, not an invariant.
fn count_tier(ws: &Path, tier: Tier) {
    count(ws, &format!("tier-{}", tier.name()));
}

/// Adds one to counter `<pool>/<name>.count`.
pub(crate) fn count(ws: &Path, name: &str) {
    let file = pool(ws).join(format!("{name}.count"));
    let n: u64 = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0);
    if let Err(e) = std::fs::write(&file, format!("{}\n", n + 1)) {
        eprintln!("out: count {}: {e}", file.display());
    }
}

/// The one path every build sees its out dir at (workspace-relative): the build namespace binds the checkout's build dir over it ([`build_bind`]), so build.ninja, CMake caches, dep files and DWARF name it in every build dir and a copy stays valid at another real path.
/// Outside every namespace it is an empty dir, mode 0555 (`tree::enter` makes it): a tool following a logged path there fails loudly instead of reading or writing another checkout's build.
pub const CANONICAL: &str = atl_layout::BUILD;

/// The build namespace's bind of the checkout's build dir (made if missing) over [`CANONICAL`].
pub fn build_bind(root: &Path) -> Result<crate::tree::Overlay> {
    ensure(root)?;
    build_path(root)
}

/// [`build_bind`] by path only, the dir not touched: the outer process of a ram dir names it (its contents exist only inside delta's mount).
pub fn build_path(root: &Path) -> Result<crate::tree::Overlay> {
    let ws = Layout::of(root)?.workspace().to_owned();
    Ok(crate::tree::Overlay {
        project: CANONICAL.into(),
        copy: dir_of(&ws, &checkout_id(root)?),
        target: ws.join(CANONICAL),
    })
}

/// The one path every build sees the repo checkout at (workspace-relative), bound as [`CANONICAL`] is: what a build output records of the checkout (build.ninja's rustc edges and licence gate edge, their depfiles, the strings rustc embeds) is then equal in every checkout, so a base's graph and outputs are current in a fresh one.
/// Only for paths handed to the converter's graph; cargo keeps the real checkout (its units do not key on the path). Outside every namespace an empty dir, mode 0555: printed paths go through [`real`].
/// ! Never run git here: git records the path it was last run at in `.git/worktrees/<id>/gitdir` (once a day), and `git worktree prune` outside the namespace would then take the worktree for gone.
pub const CHECKOUT: &str = "out/checkout";

/// The build namespace's bind of the checkout at `root` over [`CHECKOUT`].
pub fn checkout_bind(root: &Path) -> Result<crate::tree::Overlay> {
    Ok(crate::tree::Overlay {
        project: CHECKOUT.into(),
        copy: root.to_owned(),
        target: Layout::of(root)?.workspace().join(CHECKOUT),
    })
}

/// The dirs the build namespace shows at fixed paths.
struct Bound {
    ws: PathBuf,
    /// Shown at [`CANONICAL`].
    dir: PathBuf,
    /// Shown at [`CHECKOUT`].
    checkout: PathBuf,
}

/// This process's namespace; None outside.
fn bound() -> Option<Bound> {
    let dir = crate::tree::bound(CANONICAL)?;
    let checkout = crate::tree::bound(CHECKOUT)?;
    let ws = workspace_of(&dir)?.to_owned();
    Some(Bound { ws, dir, checkout })
}

impl Bound {
    /// First the checkout's `target`: `/proc/self/exe` names what that link resolves to, a dir of the build dir or `pool/boot/<id>` by the dir's tier, and one recorded path must stand for both.
    fn canonical(&self, path: &Path) -> PathBuf {
        let resolved = |p: PathBuf| std::fs::canonicalize(&p).unwrap_or(p);
        let shown = self.ws.join(CHECKOUT);
        [
            (resolved(self.checkout.join(TARGET)), shown.join(TARGET)),
            (self.dir.clone(), self.ws.join(CANONICAL)),
            (resolved(self.dir.clone()), self.ws.join(CANONICAL)),
            (self.checkout.clone(), shown),
        ]
        .iter()
        .find_map(|(from, to)| path.strip_prefix(from).ok().map(|rest| below(to, rest)))
        .unwrap_or_else(|| path.to_owned())
    }

    fn real(&self, path: &Path) -> PathBuf {
        [(CANONICAL, &self.dir), (CHECKOUT, &self.checkout)]
            .into_iter()
            .find_map(|(shown, to)| {
                path.strip_prefix(self.ws.join(shown))
                    .ok()
                    .map(|rest| below(to, rest))
            })
            .unwrap_or_else(|| path.to_owned())
    }
}

/// `dir/rest`, without the trailing slash `join` gives an empty `rest`.
fn below(dir: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        dir.to_owned()
    } else {
        dir.join(rest)
    }
}

/// `path` below the bound build dir or checkout (as bound, or resolved) shown at the fixed path instead ([`CANONICAL`], [`CHECKOUT`]), for paths a build output records. Other paths, and any path outside a namespace, unchanged.
pub fn canonical(path: &Path) -> PathBuf {
    bound().map_or_else(|| path.to_owned(), |b| b.canonical(path))
}

/// `path` with a fixed prefix translated back to the bound build dir or checkout, for names that must differ per checkout outside the namespace (remote run dirs), for paths printed to the user and before running git; other paths, and any path outside a namespace, unchanged.
pub fn real(path: &Path) -> PathBuf {
    bound().map_or_else(|| path.to_owned(), |b| b.real(path))
}

/// `path` as a shell outside every namespace opens it, for paths printed to the user: [`real`], and in a ram dir (delta.rs: an overlay mounted at the bound dir, its empty mount point outside) the overlay's upper instead.
/// The upper holds what this command wrote (logs, run output); a file only the base holds has no host path under the dir.
pub fn host(path: &Path) -> PathBuf {
    let real = real(path);
    match (bound(), std::fs::read_to_string(crate::mountinfo::PATH)) {
        (Some(b), Ok(info)) => host_in(&real, &b.dir, &info),
        _ => real,
    }
}

/// [`host`] on a given mountinfo: `real` below `dir` moves to the upper of an overlay mounted at `dir`.
fn host_in(real: &Path, dir: &Path, mountinfo: &str) -> PathBuf {
    let upper = crate::mountinfo::holding(mountinfo, dir)
        .filter(|m| m.point == dir && m.fstype == "overlay")
        .and_then(|m| m.super_opt("upperdir").map(PathBuf::from));
    match (upper, real.strip_prefix(dir)) {
        (Some(upper), Ok(rest)) => upper.join(rest),
        _ => real.to_owned(),
    }
}

/// The first real build dir path (`<ws>/out/pool/...`) that `text` names, inside a namespace; None outside, or when `text` names only [`CANONICAL`]. A cache naming one was configured at that real path and would write there.
pub fn foreign_build_dir(text: &str) -> Option<String> {
    let out = format!("{}/out/", bound()?.ws.display());
    text.match_indices(&out).find_map(|(at, _)| {
        let rest = &text[at + out.len()..];
        let seg = rest.split(['/', ';', '\n', ' ', '"']).next()?;
        (seg == "pool").then(|| format!("{out}{seg}"))
    })
}

/// Dir locks this process holds shared, one per (workspace, id); released at exit or by [`after_build`].
static HELD: Mutex<Vec<(PathBuf, String, DirLock)>> = Mutex::new(Vec::new());

fn hold(ws: &Path, id: &str) -> Result<()> {
    let mut held = HELD
        .lock()
        .map_err(|_| anyhow::anyhow!("dir lock table poisoned"))?;
    if held.iter().all(|(w, m, _)| w != ws || m != id) {
        let lock = build_pool::hold_dir(ws, id, || {
            eprintln!("out: ws/{id} is being pruned, waiting")
        })?;
        held.push((ws.to_owned(), id.to_owned(), lock));
    }
    Ok(())
}

/// Drops this process's dir locks under workspace `ws` and returns their ids; other workspaces' holds stay.
fn release_holds(ws: &Path) -> Result<BTreeSet<String>> {
    let mut held = HELD
        .lock()
        .map_err(|_| anyhow::anyhow!("dir lock table poisoned"))?;
    let mut ids = BTreeSet::new();
    held.retain(|(w, m, _)| {
        let mine = w == ws;
        if mine {
            ids.insert(m.clone());
        }
        !mine
    });
    Ok(ids)
}

/// The end of a checkout's build (`native`, `check`, `cross`, the harness commands): the stale incremental sessions of the trees it wrote go, one line per build dir. `result` passes through unless the prune fails.
pub fn after_build(root: &Path, result: Result<ExitCode>) -> Result<ExitCode> {
    match (result, finish_build(root)) {
        (result, Ok(())) => result,
        (Ok(_), Err(e)) => Err(e),
        (Err(e), Err(prune)) => {
            eprintln!("session prune: {prune:#}");
            Err(e)
        }
    }
}

/// Prunes the sessions of the dirs this process held and of the checkout's own.
fn finish_build(root: &Path) -> Result<()> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let now = unit_use::now()?;
    // a shared hold blocks the prune, so the dirs this process resolved are released first
    let mut ids = release_holds(&ws)?;
    ids.insert(checkout_id(root)?);
    for id in ids {
        let line = match out_prune::prune_sessions(&ws, &id, now)? {
            Outcome::NotBuilt => format!("session prune: ws/{id}: not built"),
            Outcome::Busy => {
                format!("session prune: ws/{id}: busy, skipped: another process holds it")
            }
            Outcome::Done(plans) => out_prune::sessions_line(&format!("ws/{id}"), &plans),
        };
        println!("{line}");
    }
    Ok(())
}

/// `<checkout>/target` as found on disk: nothing, a link (its target), a real dir, or another file.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    Absent,
    Link(PathBuf),
    Dir,
    Other,
}

/// What `link` is now; does not follow a symlink.
pub fn entry(link: &Path) -> Result<Entry> {
    let meta = match std::fs::symlink_metadata(link) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Entry::Absent),
        Err(e) => return Err(e).with_context(|| format!("reading {}", link.display())),
    };
    if meta.file_type().is_symlink() {
        let to = std::fs::read_link(link).with_context(|| format!("reading {}", link.display()))?;
        Ok(Entry::Link(to))
    } else if meta.is_dir() {
        Ok(Entry::Dir)
    } else {
        Ok(Entry::Other)
    }
}

/// One change to a checkout's `target/`. `link_steps` plans them, `apply_steps` runs them in order.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Create the build dir's target dir.
    Mkdir(PathBuf),
    /// Move a checkout's own real `target/` into an absent build-dir target, keeping its build.
    Adopt { from: PathBuf, to: PathBuf },
    /// Remove a checkout's own real `target/` on another filesystem than its build dir: rename cannot cross (EXDEV), and cargo's rebuild costs less than a 10-30 GB copy.
    Discard(PathBuf),
    /// Remove a checkout's own real `target/`: its build dir has a target already (copied from the base).
    Remove(PathBuf),
    /// Make `at` a link to `to`, creating `to`; replaces a link at `at`.
    Link { at: PathBuf, to: PathBuf },
}

/// The target `<checkout>/target` links to: the resolved build dir's `target/`.
fn target_of(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir)
        .unwrap_or_else(|_| dir.to_owned())
        .join(TARGET)
}

/// The boot target of build-dir target `want` (`<pool>/ws/<id>/target` -> `<pool>/boot/<id>`): where the [`HOOK`] links a new worktree's `target/` until its build dir exists, so the first `cargo xtask` builds xtask on the pool, never in the checkout.
fn boot_of(want: &Path) -> Option<PathBuf> {
    let id = want.parent()?.file_name()?;
    Some(want.ancestors().nth(3)?.join(BOOT).join(id))
}

/// Steps that make `link` (`<checkout>/target`) a link to `want`: none when it is one already (a missing `want` is created), else a link, after a real dir or the boot target ([`boot_of`]) is moved into an absent `want` or removed.
pub fn link_steps(link: &Path, want: &Path) -> Result<Vec<Step>> {
    let relink = Step::Link {
        at: link.to_owned(),
        to: want.to_owned(),
    };
    Ok(match entry(link)? {
        Entry::Link(to) if to.as_path() == want => {
            if want.exists() {
                Vec::new()
            } else {
                vec![Step::Mkdir(want.to_owned())]
            }
        }
        // the boot dir is on the pool like `want`: rename works
        Entry::Link(to) if Some(&to) == boot_of(want).as_ref() && to.is_dir() => {
            if want.exists() {
                vec![Step::Remove(to), relink]
            } else {
                vec![
                    Step::Adopt {
                        from: to,
                        to: want.to_owned(),
                    },
                    relink,
                ]
            }
        }
        Entry::Absent | Entry::Link(_) => vec![relink],
        Entry::Dir if want.exists() => vec![Step::Remove(link.to_owned()), relink],
        Entry::Dir if !same_filesystem(link, want)? => vec![Step::Discard(link.to_owned()), relink],
        Entry::Dir => vec![
            Step::Adopt {
                from: link.to_owned(),
                to: want.to_owned(),
            },
            relink,
        ],
        Entry::Other => bail!("{} is a file: remove it, then rerun", link.display()),
    })
}

/// Whether `dir` and `want` (missing: its nearest existing ancestor, where it will be created) are on one filesystem, i.e. a rename between them works.
fn same_filesystem(dir: &Path, want: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| {
        std::fs::metadata(p)
            .map(|m| m.dev())
            .with_context(|| format!("reading {}", p.display()))
    };
    let existing = want
        .ancestors()
        .find(|p| p.exists())
        .unwrap_or(Path::new("/"));
    Ok(dev(dir)? == dev(existing)?)
}

/// Runs `steps` in order; the only place they change anything.
pub fn apply_steps(steps: &[Step]) -> Result<()> {
    for step in steps {
        match step {
            Step::Remove(p) | Step::Discard(p) => remove_tree(p)?,
            Step::Mkdir(p) => {
                std::fs::create_dir_all(p).with_context(|| format!("creating {}", p.display()))?;
            }
            Step::Adopt { from, to } => {
                let parent = to.parent().unwrap_or(to);
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
                std::fs::rename(from, to)
                    .with_context(|| format!("moving {} -> {}", from.display(), to.display()))?;
            }
            Step::Link { at, to } => {
                std::fs::create_dir_all(to)
                    .with_context(|| format!("creating {}", to.display()))?;
                if let Entry::Link(_) = entry(at)? {
                    std::fs::remove_file(at)
                        .with_context(|| format!("unlinking {}", at.display()))?;
                }
                std::os::unix::fs::symlink(to, at)
                    .with_context(|| format!("linking {} -> {}", at.display(), to.display()))?;
            }
        }
    }
    Ok(())
}

pub fn describe_step(step: &Step) -> String {
    match step {
        Step::Mkdir(p) => format!("create {}", p.display()),
        Step::Adopt { from, to } => {
            format!(
                "move {} -> {} (keeps its build)",
                from.display(),
                to.display()
            )
        }
        Step::Remove(p) => format!("remove {} (the build dir has a target)", p.display()),
        Step::Discard(p) => format!(
            "remove {} (on another filesystem than the build dir: cannot be moved; cargo rebuilds it)",
            p.display()
        ),
        Step::Link { at, to } => format!("link {} -> {}", at.display(), to.display()),
    }
}

/// The build dir's target while `<checkout>/target` is not yet the link [`settle_target`] makes (a new worktree's first command: `cargo xtask` compiled xtask into a real `target/`); None once linked.
/// The caller hands it to the command's cargo runs as `CARGO_TARGET_DIR`: without it the first command's whole build lands in the real dir on the checkout's disk and is discarded at settle.
pub fn pending_target(root: &Path) -> Result<Option<PathBuf>> {
    // by path: the outer process of a ram dir computes it, where the dir is its empty mount point
    let want = target_of(&build_path(root)?.copy);
    Ok(if link_steps(&root.join(TARGET), &want)?.is_empty() {
        None
    } else {
        Some(want)
    })
}

/// The target dir this process's cargo runs write: `CARGO_TARGET_DIR` ([`pending_target`] sets it), else `<checkout>/target`. For tools placed beside cargo's units (bp2ninja).
pub fn cargo_target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join(TARGET), PathBuf::from)
}

/// Links the checkout's `target/` to its build dir's, when the dir exists. Run by the outermost xtask process as it ends (cli): the running binary may live in the real `target/` this removes, and the namespace re-exec still needs it.
/// Only while no other xtask process holds the dir (its exclusive lock, not waited for): a concurrent build may run its xtask from that `target/` (2026-11-15: `out prune` beside a `native` removed the running binary's dir). Busy: left for a later command.
/// A ram dir (delta.rs) keeps the link at its boot target: cargo's bootstrap of xtask runs outside the namespace, where the dir is an empty mount point; its builds get the dir's target as `CARGO_TARGET_DIR` ([`pending_target`]).
pub fn settle_target(root: &Path) -> Result<()> {
    // the outermost process settles: inside a namespace the ram record is covered by the overlay
    if std::env::var_os(crate::tree::ENV).is_some() || crate::delta::stage().is_some() {
        return Ok(());
    }
    let ws = Layout::of(root)?.workspace().to_owned();
    let id = checkout_id(root)?;
    let dir = dir_of(&ws, &id);
    if !present(&dir)? {
        return Ok(());
    }
    let want = if dir.join(crate::delta::RECORD).exists() {
        boot_of(&target_of(&dir)).context("build dir path has no boot target")?
    } else {
        target_of(&dir)
    };
    if link_steps(&root.join(TARGET), &want)?.is_empty() {
        return Ok(());
    }
    release_holds(&ws)?;
    let Some(_lock) = build_pool::try_lock_dir(&ws, &id)? else {
        return Ok(());
    };
    let steps = link_steps(&root.join(TARGET), &want)?;
    for step in &steps {
        println!("out: target: {}", describe_step(step));
    }
    // which route the first build took: `boot` = on the pool via the hook; `real` = a real dir in the checkout (worktree made before the hook was installed, or its `target` removed by hand)
    let link = root.join(TARGET);
    let real = steps.iter().any(|s| match s {
        Step::Remove(p) | Step::Discard(p) => *p == link,
        Step::Adopt { from, .. } => *from == link,
        _ => false,
    });
    let boot = steps.iter().any(|s| match s {
        Step::Remove(p) => *p != link,
        Step::Adopt { from, .. } => *from != link,
        _ => false,
    });
    if real {
        count(&ws, "target-real");
        println!(
            "out: target: the first build wrote a real {} (not via the post-checkout hook)",
            link.display()
        );
    } else if boot {
        count(&ws, "target-boot");
    }
    apply_steps(&steps)
}

/// A boot target's dir under the pool ([`boot_of`]).
const BOOT: &str = "boot";
/// The first line after the shebang of the post-checkout hook [`install_hook`] writes: marks a hook as ours (rewritten when its text changes).
const HOOK_MARK: &str =
    "# atl-next: generated by cargo xtask (out::install_hook); links target/ into the build pool";

/// The post-checkout hook text for pool `pool` (absolute): on `git worktree add` (previous HEAD all zeros), a checkout without `target` gets `target -> <pool>/boot/<worktree name>`.
/// Why a hook: cargo builds xtask before xtask runs, and the only per-checkout switch cargo reads with no tracked file or env var is `target` itself (`build.target-dir` takes no templates; a relative one resolves per checkout depth). Without it every new worktree's bootstrap writes ~0.6 GB on the checkout's disk.
/// Shell because git runs hooks as executables before any of our binaries exist; generated like the host/bin wrappers, never tracked.
pub fn hook_text(pool: &Path) -> String {
    let boot = pool.join(BOOT);
    format!(
        "#!/bin/sh\n{HOOK_MARK}\n[ \"$1\" = 0000000000000000000000000000000000000000 ] || exit 0\n[ -e target ] || [ -L target ] && exit 0\nid=$(basename \"$(git rev-parse --absolute-git-dir)\")\nmkdir -p '{b}'/\"$id\" && ln -s '{b}'/\"$id\" target\n",
        b = boot.display()
    )
}

/// Writes the post-checkout hook ([`hook_text`]) of the repository at `root` when missing or ours and outdated; returns the line when it writes. A foreign hook is refused: chaining an unknown script is not ours to decide.
pub fn install_hook(root: &Path) -> Result<Option<String>> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let pool = pool(&ws);
    let pool = std::fs::canonicalize(&pool).unwrap_or(pool);
    let path = PathBuf::from(git(
        Some(root),
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "hooks/post-checkout",
        ],
    )?);
    write_hook(&path, &hook_text(&pool))
}

fn write_hook(path: &Path, text: &str) -> Result<Option<String>> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::read_to_string(path) {
        Ok(old) if old == text => return Ok(None),
        Ok(old) if !old.lines().any(|l| l == HOOK_MARK) => bail!(
            "{} is not the hook xtask writes (it links a new worktree's target/ into the build pool, so the first build stays off the checkout's disk): move it aside (`mv {0} {0}.local`) and rerun (xtask then writes its own; call {0}.local from it by hand if still needed)",
            path.display()
        ),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod {}", path.display()))?;
    Ok(Some(format!("out: hook: wrote {}", path.display())))
}

/// The `target/` line of `out show`.
fn describe_entry(e: &Entry, want: &Path) -> String {
    match e {
        Entry::Link(to) if to.as_path() == want => format!("linked to {}", want.display()),
        Entry::Link(to) => format!(
            "links to {}, not this build dir's target: relinked when this command ends",
            to.display()
        ),
        Entry::Dir => "real dir, not linked: moved or removed when this command ends".to_owned(),
        Entry::Absent => "missing: linked when this command ends".to_owned(),
        Entry::Other => "a file: remove it".to_owned(),
    }
}

/// Removes whatever is at `path` (a dir with its content, a link itself); nothing there is fine. The one removal of build dirs, bases, parts, run dirs, data roots and their temps.
/// Every dir gets owner rwx first ([`make_writable`]): a tree that a run wrote holds read-only dirs (a data root's `misc_ce` is 0551, overlay leaves `work/work` 000), whose entries `remove_dir_all` cannot unlink (EACCES). Files keep their modes: unlink needs only the dir.
pub fn remove_tree(path: &Path) -> Result<()> {
    let removing = || format!("removing {}", path.display());
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(removing),
    };
    if !meta.is_dir() {
        return std::fs::remove_file(path).with_context(removing);
    }
    let mut dirs = vec![path.to_owned()];
    while let Some(d) = dirs.pop() {
        make_writable(&d)?;
        for e in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let e = e.with_context(|| format!("reading {}", d.display()))?;
            // the entry's own type: a link to a dir is not followed
            if e.file_type().with_context(removing)?.is_dir() {
                dirs.push(e.path());
            }
        }
    }
    std::fs::remove_dir_all(path).with_context(removing)
}

/// Adds owner rwx to dir `dir` where missing; its other mode bits stay.
pub(crate) fn make_writable(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perm = std::fs::symlink_metadata(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .permissions();
    if perm.mode() & 0o700 != 0o700 {
        perm.set_mode(perm.mode() | 0o700);
        std::fs::set_permissions(dir, perm).with_context(|| format!("chmod {}", dir.display()))?;
    }
    Ok(())
}

/// Land: the checkout's `target/` and build dir leave with it. Refused while a process holds the dir. Returns land's summary line.
pub fn leave(root: &Path, ws: &Path) -> Result<String> {
    let id = checkout_id(root)?;
    let mut removed = Vec::new();
    let link = root.join(TARGET);
    match entry(&link)? {
        Entry::Link(_) => {
            std::fs::remove_file(&link).with_context(|| format!("unlinking {}", link.display()))?;
            removed.push(link.display().to_string());
        }
        Entry::Dir => {
            remove_tree(&link)?;
            removed.push(link.display().to_string());
        }
        Entry::Absent | Entry::Other => {}
    }
    let dir = dir_of(ws, &id);
    let store = crate::ws_config::load(ws)?.delta.ram_store.value;
    let run = crate::out_run::locate(ws, store.as_deref(), &id)?
        .map_or_else(|| crate::out_run::run_dir_of(ws, &id), |(d, _)| d);
    if present(&dir)? || present(&run)? {
        let Some(_lock) = build_pool::try_lock_dir(ws, &id)? else {
            bail!(
                "{} is held by a running process: not removed",
                dir.display()
            );
        };
        if present(&run)? {
            remove_tree(&run)?;
            removed.push(run.display().to_string());
        }
        if let Some(rec) = crate::delta::record(&dir)? {
            crate::delta::drop_ram(ws, &id, &rec)?;
            removed.push(format!(
                "{} (ram delta {})",
                dir.display(),
                rec.dir(&id).display()
            ));
        } else if present(&dir)? {
            remove_tree(&dir)?;
            removed.push(dir.display().to_string());
        }
    }
    Ok(if removed.is_empty() {
        "no build dir".to_owned()
    } else {
        format!("removed: {}", removed.join(", "))
    })
}

/// The land worktree at `land`: its id must be [`LAND_ID`] (the only checkout whose build dir is built from exactly a landed commit at the canonical path).
fn land_id(land: &Path) -> Result<()> {
    let id = checkout_id(land)?;
    ensure!(
        id == LAND_ID,
        "only the land worktree's build dir becomes a base (this is {id})"
    );
    Ok(())
}

/// What `publish` keeps of `ws/land`: all but cross host dirs, cargo's `incremental` dirs (13 to 16 GiB of a base, about 6 GiB on disk; only a unit that is compiled again reads one, and a checkout keeps its own while it lives) and the gate's target ([`BOOTSTRAP_DIR`]). Cargo reuses a target's outputs as fresh when the checkout's sources are older than them, and the unit key does not include the checkout path: a child would pass its gate on the land's artifacts. [`reset_land`] carries the land's own back.
pub(crate) fn copy_base(src: &Path, dst: &Path, skip: &[&str]) -> Result<Tier> {
    copy_tree(src, dst, None, skip)
}

/// Land's Publish: `ws/land` becomes `base/<HEAD of land>` under its exclusive lock (no build runs in it), through a temp name renamed into place; then the dir is laid again ([`relay_land`]). Returns the summary line.
/// A pool dir is copied ([`copy_base`]). A ram dir (delta.rs) is published without mounting it: its lower reflinked, its upper applied (delta_publish.rs), so the data written to the pool is the upper's, the base's new content. Both leave out the gate state ([`BOOTSTRAP_DIR`]), every `incremental` dir of a cargo tree and every cross host dir: those are parts, and a base holding one refuses its part (`part_judge`), e.g. after a killed part build.
pub fn publish(land: &Path) -> Result<String> {
    land_id(land)?;
    let ws = Layout::of(land)?.workspace().to_owned();
    let id = LAND_ID;
    let head = git(Some(land), &["rev-parse", "HEAD"])?;
    let dst = base_of(&ws, &head);
    let src = dir_of(&ws, id);
    if present(&dst)? {
        return Ok(format!("out: base/{head} exists, not published again"));
    }
    ensure!(
        present(&src)?,
        "{} does not exist: nothing to publish",
        src.display()
    );
    let line = {
        let Some(_lock) = build_pool::try_lock_dir(&ws, id)? else {
            bail!(
                "{} is held by a running process: not published",
                src.display()
            );
        };
        let parent = dst.parent().context("base has no parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        let cross = crate::delta::cross_dirs(land)?;
        let mut skip = vec![BOOTSTRAP_DIR.to_owned()];
        skip.extend(cross);
        // the mtimes ws/land was built against, into the base: a child's new dir restores them (`checkout_stamps`)
        let stamps = crate::checkout_stamps::record(land)?;
        match crate::delta::record(&src)? {
            Some(rec) => publish_ram(&ws, &rec, &dst, &stamps, &skip)?,
            None => {
                let file = src.join(crate::checkout_stamps::FILE);
                std::fs::write(&file, stamps)
                    .with_context(|| format!("writing {}", file.display()))?;
                skip.extend(crate::out_prune::incremental_dirs(&src)?);
                let skip: Vec<&str> = skip.iter().map(String::as_str).collect();
                let tier = copy_base(&src, &dst, &skip)?;
                count_tier(&ws, tier);
                format!("out: base/{head} from ws/{id} ({})", tier.name())
            }
        }
    };
    // the base is out: a failed relay costs only the next land a fresh dir
    Ok(match relay_land(land, &ws, true) {
        Ok(laid) => format!("{line}; {laid}"),
        Err(e) => format!("{line}; ws/{id} not laid again: {e:#}"),
    })
}

/// [`publish`] of ram dir `rec` of land as `dst`. Refused while the delta is mounted (an upper is stable only unmounted), or when its lower or upper is gone or the upper was laid over another base: a base is never made from a part.
fn publish_ram(
    ws: &Path,
    rec: &crate::delta::Record,
    dst: &Path,
    stamps: &str,
    skip: &[String],
) -> Result<String> {
    let id = LAND_ID;
    let Some(_mounted) = crate::delta::try_mount_lock(ws, id)? else {
        bail!("ws/{id}'s ram delta is mounted by a running command: not published");
    };
    let lower = base_of(ws, &rec.base);
    let upper = rec.dir(id).join("upper");
    ensure!(
        lower.is_dir(),
        "base/{} under ws/{id}'s delta is gone: not published",
        rec.base
    );
    let on = std::fs::read_to_string(upper.join(BASE_FILE)).with_context(|| {
        format!(
            "ws/{id}'s upper {} is gone or unmarked (store emptied, e.g. a WSL restart): not published",
            upper.display()
        )
    })?;
    ensure!(
        on.trim() == rec.base,
        "ws/{id}'s upper lies over base/{}, its record names base/{}: not published",
        on.trim(),
        rec.base
    );
    let started = std::time::Instant::now();
    let file = crate::checkout_stamps::FILE;
    // a tree is in the lower, the upper or both
    let mut skip = skip.to_vec();
    for dir in [&lower, &upper] {
        skip.extend(crate::out_prune::incremental_dirs(dir)?);
    }
    let skip: Vec<&str> = skip.iter().map(String::as_str).collect();
    let (tier, done) =
        crate::delta_publish::publish(&[&lower], Some(&upper), dst, &skip, &|tmp| {
            std::fs::write(tmp.join(file), stamps)
                .with_context(|| format!("writing {}", tmp.join(file).display()))
        })?;
    let tier = tier.context("a base's publish copies its lower")?;
    count_tier(ws, tier);
    count(ws, "publish-ram");
    Ok(format!(
        "out: {} from base/{} ({}) + ws/{id}'s ram upper in {:.1} s: {}",
        dst.strip_prefix(pool(ws)).unwrap_or(dst).display(),
        rec.base,
        tier.name(),
        started.elapsed().as_secs_f64(),
        done.line()
    ))
}

/// The arch parts of `arch`: `pool/part/<arch>/<commit>/<arch>/`, a cross build's arch subtree over base `<commit>` (`.part` inside it). Not bases: `bases` never lists them.
pub fn part_root(ws: &Path, arch: &str) -> PathBuf {
    pool(ws).join("part").join(arch)
}

/// The arch subtree of part `commit` of `arch` ([`part_root`]).
pub fn part_of(ws: &Path, arch: &str, commit: &str) -> PathBuf {
    part_root(ws, arch).join(commit).join(arch)
}

/// The complete parts of `arch`, newest first by their subtree's mtime (publish order), and the partial ones (no `<arch>/.part`: a publish that did not finish). `.`-prefixed names are temps, neither.
fn parts_of(ws: &Path, arch: &str) -> Result<(Vec<String>, Vec<String>)> {
    let Ok(rd) = std::fs::read_dir(part_root(ws, arch)) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let (mut complete, mut partial) = (Vec::new(), Vec::new());
    for e in rd {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !e.file_type()?.is_dir() {
            continue;
        }
        let sub = e.path().join(arch);
        if sub.join(PART_FILE).is_file() {
            complete.push((std::fs::metadata(&sub)?.modified()?, name));
        } else {
            partial.push(name);
        }
    }
    complete.sort();
    partial.sort();
    Ok((
        complete.into_iter().rev().map(|(_, n)| n).collect(),
        partial,
    ))
}

/// The arch names with a `pool/part/<arch>/` dir, sorted (not checked against arches.toml: a dir of an old arch is still a part to prune).
fn part_arches(ws: &Path) -> Result<Vec<String>> {
    let Ok(rd) = std::fs::read_dir(pool(ws).join("part")) else {
        return Ok(Vec::new());
    };
    let mut arches = Vec::new();
    for e in rd {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && e.file_type()?.is_dir() {
            arches.push(name);
        }
    }
    arches.sort();
    Ok(arches)
}

/// The (arch, commit) parts the records of the build dirs under `ws` name (`Record.parts`).
fn named_parts(ws: &Path) -> Result<BTreeSet<(String, String)>> {
    let mut named = BTreeSet::new();
    for (_, path) in build_dirs(ws)? {
        if let Some(rec) = crate::delta::record(&path)? {
            named.extend(rec.parts);
        }
    }
    Ok(named)
}

/// The cross hosts among `hosts` whose part land builds: in use by a live checkout other than land's, i.e. its ram record names a part of the host or its upper holds `<host>/`. Derived, no demand file.
pub(crate) fn demand_hosts(
    ws: &Path,
    live: &BTreeSet<String>,
    hosts: &[String],
) -> Result<Vec<String>> {
    let mut records = Vec::new();
    for (id, path) in build_dirs(ws)? {
        if id != LAND_ID
            && live.contains(&id)
            && let Some(rec) = crate::delta::record(&path)?
        {
            records.push((id, rec));
        }
    }
    Ok(hosts
        .iter()
        .filter(|h| {
            records.iter().any(|(id, r)| {
                r.parts.contains_key(*h) || crate::delta::upper_host_exists(&r.dir(id), h)
            })
        })
        .cloned()
        .collect())
}

/// The complete parts `out prune` deletes: per arch, every commit past the newest `keep` (`newest_first`) that no record names.
fn stale_parts(
    newest_first: &BTreeMap<String, Vec<String>>,
    named: &BTreeSet<(String, String)>,
    keep: usize,
) -> Vec<(String, String)> {
    let mut stale = Vec::new();
    for (arch, commits) in newest_first {
        for commit in commits.iter().skip(keep) {
            if !named.contains(&(arch.clone(), commit.clone())) {
                stale.push((arch.clone(), commit.clone()));
            }
        }
    }
    stale
}

/// The `.part` stamp of a publish: the part's commit, arch and lower base, and its apparent size ([`part_size`] reads it back).
fn part_stamp(commit: &str, arch: &str, base: &str, size: u64) -> String {
    format!("commit={commit}\narch={arch}\nbase={base}\nsize={size}\n")
}

/// The `size=` of the `.part` stamp in `part` (an arch subtree, [`part_of`]); None when the stamp has none (a publish before it was stamped).
fn part_size(part: &Path) -> Result<Option<u64>> {
    let stamp = std::fs::read_to_string(part.join(PART_FILE))
        .with_context(|| format!("reading {}", part.join(PART_FILE).display()))?;
    Ok(stamp
        .lines()
        .find_map(|l| l.strip_prefix("size="))
        .and_then(|v| v.parse().ok()))
}

/// `out show`'s arch part lines: per arch the complete parts newest first, then the partial ones. The keep rule is `out prune`'s own ([`stale_parts`] over `named`), so each line says what prune does with its part.
fn part_lines(ws: &Path, named: &BTreeSet<(String, String)>) -> Result<Vec<String>> {
    let (mut newest, mut partial) = (BTreeMap::new(), BTreeMap::new());
    for arch in part_arches(ws)? {
        let (complete, rest) = parts_of(ws, &arch)?;
        partial.insert(arch.clone(), rest);
        newest.insert(arch, complete);
    }
    let stale = stale_parts(&newest, named, KEEP_PARTS);
    let mut lines = Vec::new();
    for (arch, commits) in &newest {
        for (i, commit) in commits.iter().enumerate() {
            let size = match part_size(&part_of(ws, arch, commit))? {
                Some(bytes) => format!("{:.2} GiB", gib(bytes)),
                None => "size unknown (no size= in its .part)".to_owned(),
            };
            let keep = if stale.contains(&(arch.clone(), commit.clone())) {
                format!("out prune removes it (past the newest {KEEP_PARTS}, named by no record)")
            } else if i < KEEP_PARTS {
                format!("kept: newest {KEEP_PARTS}")
            } else {
                "kept: named by a record".to_owned()
            };
            lines.push(format!("part {arch}@{commit}: {size}, {keep}"));
        }
    }
    for (arch, commits) in &partial {
        for commit in commits {
            lines.push(format!(
                "part {arch}@{commit}: partial (no .part), out prune removes it"
            ));
        }
    }
    Ok(lines)
}

/// Facts `publish_part` judges: each false one refuses, named.
struct PartFacts {
    /// `<arch>` is a `[host]` row other than the build machine (`native::cross_host_of`).
    cross: bool,
    /// HEAD is a base in `pool/base`.
    head_base: bool,
    /// `git status --porcelain` is empty.
    clean: bool,
    /// No task copy is bound (`tree::overlays_of`).
    no_task_copies: bool,
    /// The arch subtree's `built-from` is this source state (`build_state::ensure_matches`).
    built_from: Result<()>,
    /// The dir's lower (a ram dir's record `base`, a pool dir's `.base`) is a `pool/base` commit and an ancestor of HEAD (`is_lower_ancestor`).
    lower_ancestor: bool,
    /// The lower holds no `<arch>/` entry (`base_has_arch`): the part is the arch's own outputs, not the base's.
    lower_arch_free: bool,
}

/// Refuses on the first false fact. The part is keyed by HEAD; its lower may be any ancestor base that holds no `<arch>/` entry.
fn part_judge(f: &PartFacts) -> Result<()> {
    ensure!(
        f.cross,
        "refused: not a cross host's out dir (a `[host]` row other than the build machine)"
    );
    ensure!(
        f.head_base,
        "refused: HEAD is not a base in pool/base (land publishes one)"
    );
    ensure!(
        f.clean,
        "refused: git status --porcelain is not empty: commit or remove the changes"
    );
    ensure!(
        f.no_task_copies,
        "refused: task copies are bound (tree::overlays_of): a part is built from the shared tree only"
    );
    if let Err(e) = &f.built_from {
        bail!("refused: the arch's built-from is not this source state: {e:#}");
    }
    ensure!(
        f.lower_ancestor,
        "refused: the dir's lower is not a pool/base commit that is an ancestor of HEAD (ram: record base; pool: .base)"
    );
    ensure!(
        f.lower_arch_free,
        "refused: the lower base holds an <arch>/ entry: the part would not be the arch's own outputs"
    );
    Ok(())
}

/// The dir's lower is a `pool/base` commit and an ancestor of HEAD (`part`'s `lower_ancestor` fact; the HEAD commit itself passes).
fn is_lower_ancestor(root: &Path, ws: &Path, lower: &str, head: &str) -> Result<bool> {
    Ok(bases(ws)?.iter().any(|b| b == lower)
        && git(Some(root), &["merge-base", "--is-ancestor", lower, head]).is_ok())
}

/// The base `lower` holds an `<arch>/` entry in any form, a dangling link included (`exists` would miss it); `part`'s `lower_arch_free` is its negation.
fn base_has_arch(ws: &Path, lower: &str, arch: &str) -> bool {
    std::fs::symlink_metadata(base_of(ws, lower).join(arch)).is_ok()
}

/// The pool's free bytes after a publish's writes must stay at or above the floor (`disk.pool_min_free`, GiB). A reflink writes metadata only (`writes` 0); a ram upper's copies write their bytes.
pub(crate) fn part_space(free: u64, writes: u64, floor: u64) -> Result<()> {
    let left = free.saturating_sub(writes);
    ensure!(
        left >= floor,
        "refused: the build-dir pool has {:.2} GiB free, the copy writes {:.2} GiB: {:.2} GiB left, under the {:.2} GiB floor (workspace.toml [disk] pool_min_free)",
        gib(free),
        gib(writes),
        gib(left),
        gib(floor)
    );
    Ok(())
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

/// Bytes of the regular files under `path` (apparent size): what a publish writes from a ram upper.
fn tree_bytes(path: &Path) -> Result<u64> {
    let mut total = 0;
    let mut todo = vec![path.to_owned()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let e = e?;
            let meta = e.metadata()?;
            if meta.is_dir() {
                todo.push(e.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    Ok(total)
}

/// `out part --arch <arch>` (see [`Out::Part`]): the arch dir's unit prune as a child in the checkout (`--prune-units`, entered there), then the publish.
/// Dry run unless `execute`: prints the facts' verdict and the plan. The publish runs under the bases lock (prune judges parts under it) and, for a ram dir, the mount lock (its upper is stable only unmounted).
fn part(root: &Path, ws: &Path, arch: &str, execute: bool) -> Result<ExitCode> {
    let id = checkout_id(root)?;
    let dir = dir_of(ws, &id);
    let head = git(Some(root), &["rev-parse", "HEAD"])?;
    let rec = crate::delta::record(&dir)?;
    let src = match &rec {
        Some(r) => r.dir(&id).join("upper").join(arch),
        None => dir.join(arch),
    };
    ensure!(
        src.is_dir(),
        "refused: {} has no {arch} outputs: nothing to publish",
        src.display()
    );
    let state = crate::build_state::of_build(root)?;
    let lower_base = match &rec {
        Some(r) => r.base.clone(),
        None => std::fs::read_to_string(dir.join(BASE_FILE))
            .map(|b| b.trim().to_owned())
            .unwrap_or_default(),
    };
    let facts = PartFacts {
        cross: crate::native::cross_host_of(root, &dir.join(arch))?.as_deref() == Some(arch),
        head_base: bases(ws)?.contains(&head),
        clean: git(Some(root), &["status", "--porcelain"])?.is_empty(),
        no_task_copies: crate::tree::overlays_of(root)?.is_empty(),
        built_from: crate::build_state::ensure_matches(&state, &src, &format!("the {arch} part"))
            .map_err(|c| {
                crate::build_state::refusal(arch, crate::gate_goals::ALL, None, format!("{c:#}"))
            }),
        lower_ancestor: is_lower_ancestor(root, ws, &lower_base, &head)?,
        lower_arch_free: !base_has_arch(ws, &lower_base, arch),
    };
    part_judge(&facts)?;
    let mut prune = crate::cargo_command();
    prune
        .args(["xtask", "out", "part", "--arch", arch, "--prune-units"])
        .current_dir(root);
    if execute {
        prune.arg("--execute");
    }
    ensure!(
        prune
            .status()
            .context("running the arch unit prune")?
            .success(),
        "the arch unit prune of {arch} failed (its lines are above): nothing published"
    );
    // the part's apparent size goes into its `.part` stamp: `out show` reads it back without a tree walk
    let size = tree_bytes(&src)?;
    let writes = if rec.is_some() { size } else { 0 };
    let cfg = crate::ws_config::load(ws)?;
    part_space(
        free_bytes(&pool(ws))?,
        writes,
        cfg.disk.pool_min_free.value << 30,
    )?;
    let dst = part_of(ws, arch, &head);
    if !execute {
        println!(
            "out part {arch}/{head} from ws/{id} ({}): dry run, would publish {:.2} GiB written; add --execute",
            if rec.is_some() {
                "ram upper"
            } else {
                "pool dir"
            },
            gib(writes)
        );
        return Ok(ExitCode::SUCCESS);
    }
    if present(&dst)? {
        println!("out: part {arch}/{head} exists, not published again");
        return Ok(ExitCode::SUCCESS);
    }
    let parent = dst.parent().context("part has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let _bases = crate::delta::bases_lock(ws)?;
    let stamp = part_stamp(&head, arch, &lower_base, size);
    let finish = |tmp: &Path| {
        std::fs::write(tmp.join(PART_FILE), &stamp)
            .with_context(|| format!("writing {}", tmp.join(PART_FILE).display()))
    };
    let started = std::time::Instant::now();
    let (tier, done) = match &rec {
        Some(r) => {
            let Some(_mounted) = crate::delta::try_mount_lock(ws, &id)? else {
                bail!("ws/{id}'s ram delta is mounted by a running command: not published");
            };
            // a laid part is the lower; with none laid the upper is the whole arch subtree
            let lower = r.parts.get(arch).map(|c| part_of(ws, arch, c));
            crate::delta_publish::publish(
                lower.as_deref().as_slice(),
                Some(&src),
                &dst,
                &[],
                &finish,
            )?
        }
        None => crate::delta_publish::publish(&[&src], None, &dst, &[], &finish)?,
    };
    if let Some(tier) = tier {
        count_tier(ws, tier);
    }
    count(ws, "publish-part");
    println!(
        "out: part {arch}/{head} from ws/{id} ({}) in {:.1} s: {}",
        tier.map_or("upper only", |t| t.name()),
        started.elapsed().as_secs_f64(),
        done.line()
    );
    Ok(ExitCode::SUCCESS)
}

/// The child of [`part`]: prunes `<arch>`'s units in the checkout's namespace (a ram dir is entered here) and prints the summary.
fn part_prune(root: &Path, ws: &Path, arch: &str, execute: bool) -> Result<ExitCode> {
    let id = checkout_id(root)?;
    // deletes only: no admission (delta::enter None)
    if let Some(code) = crate::delta::enter(root, None, None, None)? {
        return Ok(code);
    }
    let inside = crate::delta::stage().is_some();
    println!(
        "{}",
        out_prune::prune_part_roots(ws, &id, arch, unit_use::now()?, execute, inside)?
    );
    Ok(ExitCode::SUCCESS)
}

/// Land's reset after a failed verify: `ws/land` laid again from the newest base that is an ancestor of the land worktree's HEAD ([`relay_land`]): no failed branch's outputs stay in the dir the next base comes from. Returns the line.
pub fn reset_land(land: &Path) -> Result<String> {
    land_id(land)?;
    let ws = Layout::of(land)?.workspace().to_owned();
    relay_land(land, &ws, false)
}

/// Lays land's dir again over the newest base that is an ancestor of the land worktree's HEAD (after Publish: the base just published; after a failed verify: the base before the branch), carrying its gate state ([`BOOTSTRAP_DIR`], which bases leave out: its cargo units key on the land checkout).
/// Tier: ram when the store probes RAM-backed and one admission try of class native (land's next build) fits, never waiting; else pool. `keep_pool`: a pool dir that would stay pool is kept as it is (after Publish it equals the base: nothing to redo).
/// A ram dir's upper then holds only the next land's delta: publishing moved the last one into the base. The worktree's `target` link follows the tier at once (ram: the boot dir), since land's next cargo bootstrap runs before any xtask settles it.
pub fn relay_land(land: &Path, ws: &Path, keep_pool: bool) -> Result<String> {
    let id = LAND_ID;
    let dir = dir_of(ws, id);
    let cfg = crate::ws_config::load(ws)?;
    let rec = crate::delta::record(&dir)?;
    // the configured store: the new dir's tier is decided now, wherever the old upper lives
    let store = cfg.delta.ram_store.value.clone();
    let fits = || {
        crate::delta::fits_now(
            ws,
            id,
            &cfg.delta,
            crate::delta::Class::Native,
            store.as_deref(),
        )
    };
    if keep_pool
        && rec.is_none()
        && present(&dir)?
        && let Err(why) = fits()?
    {
        return Ok(format!("ws/{id} stays on tier pool ({why})"));
    }
    let pid = std::process::id();
    // aside on the filesystem it lives on, so moving it is a rename; no id lists these names
    let (state, aside) = match &rec {
        Some(r) => (
            r.dir(id).join("upper").join(BOOTSTRAP_DIR),
            r.store.join(format!(".{id}-{BOOTSTRAP_DIR}-{pid}")),
        ),
        None => (
            dir.join(BOOTSTRAP_DIR),
            pool(ws).join(format!(".{id}-{BOOTSTRAP_DIR}-{pid}")),
        ),
    };
    let mut kept = false;
    if present(&dir)? {
        let Some(_lock) = build_pool::try_lock_dir(ws, id)? else {
            bail!(
                "{} is held by a running process: not laid again",
                dir.display()
            );
        };
        if present(&state)? {
            std::fs::rename(&state, &aside)
                .with_context(|| format!("moving {} aside", state.display()))?;
            kept = true;
        }
        match &rec {
            Some(r) => crate::delta::drop_ram(ws, id, r)?,
            None => {
                // gone at once: a crash mid-delete must not leave a partial dir that Enter takes for land's (a `.`-name is an orphan to `out prune`)
                let old = dir.with_file_name(format!(".{id}.old-{pid}"));
                std::fs::rename(&dir, &old)
                    .with_context(|| format!("renaming {} -> {}", dir.display(), old.display()))?;
                remove_tree(&old)?;
            }
        }
    }
    // the carried gate state was built from the land's earlier content: no mtime restore under it
    let laid = (|| -> Result<String> {
        Ok(match fits()? {
            Ok(why) => {
                let store = store
                    .as_deref()
                    .context("a ram tier verdict without delta.ram_store")?;
                match crate::delta::make_ram(land, ws, id, store, !kept) {
                    Ok(_) => format!("ram ({why})"),
                    Err(e) => {
                        make(land, !kept)?;
                        format!("pool (ram dir not made: {e:#})")
                    }
                }
            }
            Err(why) => {
                make(land, !kept)?;
                format!("pool ({why})")
            }
        })
    })();
    let laid = match laid {
        Ok(l) => l,
        Err(e) => {
            if kept {
                let _ = remove_tree(&aside);
            }
            return Err(e);
        }
    };
    let ram = crate::delta::record(&dir)?;
    if kept {
        let to = match &ram {
            Some(r) => r.dir(id).join("upper").join(BOOTSTRAP_DIR),
            None => dir.join(BOOTSTRAP_DIR),
        };
        place(&aside, &to)?;
    }
    if ram.is_some() {
        link_target(land, &dir)?;
    } else {
        // a link to the boot dir or to this dir's target stays valid; settle_target moves it at the next command's end
        let target = target_of(&dir);
        std::fs::create_dir_all(&target)
            .with_context(|| format!("creating {}", target.display()))?;
    }
    let base = match &ram {
        Some(r) => r.base.clone(),
        None => std::fs::read_to_string(dir.join(BASE_FILE))
            .map_or("no base".to_owned(), |c| c.trim().to_owned()),
    };
    Ok(format!(
        "ws/{id} laid over base/{base} on tier {laid}{}",
        if kept { "; gate state carried" } else { "" }
    ))
}

/// Moves dir `from` to the absent `to`: a rename on one filesystem, else a copy (`cp -a`) and removal.
fn place(from: &Path, to: &Path) -> Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let ok = Command::new("cp")
        .arg("-a")
        .arg("--")
        .arg(from)
        .arg(to)
        .status()
        .context("running cp")?
        .success();
    ensure!(ok, "cp -a {} -> {} failed", from.display(), to.display());
    remove_tree(from)
}

/// Points the checkout's `target` at what its build dir `dir` needs now: a ram dir's boot target (cargo's bootstrap runs outside the namespace), a pool dir's own `target/` ([`settle_target`]'s rule, applied at once).
fn link_target(root: &Path, dir: &Path) -> Result<()> {
    let want = if dir.join(crate::delta::RECORD).exists() {
        boot_of(&target_of(dir)).context("build dir path has no boot target")?
    } else {
        target_of(dir)
    };
    apply_steps(&link_steps(&root.join(TARGET), &want)?)
}

/// `native`'s refresh after a rebase: when a base newer than the one `ws/<id>` came from (`.base`) is an ancestor of HEAD, the dir is replaced by a copy of it. Returns the line to print; None = nothing to do.
/// Why: the dir's own outputs were built on the old base and are mostly stale after the rebase, while the new base holds main's build of everything the rebase brought; the checkout's compiles hit sccache at the canonical path, so redoing its own delta is cheap.
/// Kept: the dir's cargo target roots (`out_prune::DIR_ROOTS`), moved into the new copy: `target/` holds this running xtask binary (re-executed by path into the namespace), and every root holds the checkout's cargo units, which key on the checkout path a base's units (built in the land worktree) never match: taking the base's cost a 72-crate rebuild (X4 gate).
/// No mtime restore (`checkout_stamps`): the kept roots hold units built from the checkout's own content after the base's recorded mtimes, so an old mtime on a file rebased back to the base's content would make them fresh. Instead every path differing from the new base gets now (`touch_changed_since`): the base's ninja outputs are newer than an old own edit.
/// Only when main brought a large change (maintainer 2026-11-16): at least `build.refresh_min_upstream_files` files under [`UPSTREAM_INPUTS`] changed from the dir's base to the newer one (derivation on ws_config.rs DEFAULT_REFRESH_MIN_UPSTREAM_FILES); below it keeping the old dir rebuilds less.
/// Kept (line `out: keep <reason>`): a dir without `.base` (built from zero), one already on the newest base or whose base is not an ancestor of it, a small change, a dir another process holds. None: the land worktree (land owns `ws/land`) or no dir yet (the first build makes it).
pub fn refresh(root: &Path) -> Result<Option<String>> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let id = checkout_id(root)?;
    let dir = dir_of(&ws, &id);
    if id == LAND_ID {
        return Ok(None);
    }
    match entry(&dir)? {
        Entry::Dir => {}
        Entry::Absent => return Ok(None),
        _ => return Ok(Some(format!("out: keep ws/{id}: not a dir of its own"))),
    }
    // a ram dir (delta.rs) names its base in its record; its .base is in the upper, covered outside
    let ram = crate::delta::record(&dir)?;
    let cur = match &ram {
        Some(r) => r.base.clone(),
        None => {
            let Ok(cur) = std::fs::read_to_string(dir.join(BASE_FILE)) else {
                return Ok(Some(format!(
                    "out: keep ws/{id}: built from zero (no {BASE_FILE})"
                )));
            };
            cur.trim().to_owned()
        }
    };
    let bases = bases(&ws)?;
    let Some(pick) = bases
        .iter()
        .find(|c| git(Some(root), &["merge-base", "--is-ancestor", c, "HEAD"]).is_ok())
    else {
        return Ok(Some(format!(
            "out: keep ws/{id}: no base is an ancestor of HEAD"
        )));
    };
    if *pick == cur {
        return Ok(Some(format!("out: keep ws/{id}: on the newest base/{cur}")));
    }
    if git(Some(root), &["merge-base", "--is-ancestor", &cur, pick]).is_err() {
        return Ok(Some(format!(
            "out: keep ws/{id}: its base/{cur} is not an ancestor of base/{pick}"
        )));
    }
    let changed = upstream_changed(root, &cur, pick)?;
    let min = crate::ws_config::load(&ws)?.refresh_min_upstream_files;
    if !wants_refresh(changed, min.value) {
        return Ok(Some(format!(
            "out: keep ws/{id} on base/{cur}: {changed} upstream input files changed to base/{pick}, under build.refresh_min_upstream_files {min}"
        )));
    }
    if let Some(r) = &ram {
        let why = format!("{changed} upstream input files changed");
        return crate::delta::refresh(root, &ws, &id, r, pick, &why).map(Some);
    }
    let Some(_lock) = build_pool::try_lock_dir(&ws, &id)? else {
        return Ok(Some(format!(
            "out: keep ws/{id}: not refreshed to base/{pick}: another process holds it"
        )));
    };
    let parent = dir.parent().context("build dir has no parent")?;
    let old = parent.join(format!(".{id}.old-{}", std::process::id()));
    std::fs::rename(&dir, &old)
        .with_context(|| format!("renaming {} -> {}", dir.display(), old.display()))?;
    let tier = match copy_tree(&base_of(&ws, pick), &dir, Some(pick), &[]) {
        Ok(t) => t,
        Err(e) => {
            // the old dir back: a failed copy must not cost the checkout its build
            std::fs::rename(&old, &dir)
                .with_context(|| format!("restoring {} after: {e:#}", dir.display()))?;
            return Err(e);
        }
    };
    count_tier(&ws, tier);
    let mut kept = Vec::new();
    for root_name in out_prune::DIR_ROOTS {
        let (own, fresh) = (old.join(root_name), dir.join(root_name));
        if !own.is_dir() {
            continue;
        }
        remove_tree(&fresh)?;
        std::fs::rename(&own, &fresh)
            .with_context(|| format!("moving {} -> {}", own.display(), fresh.display()))?;
        kept.push(root_name);
    }
    remove_tree(&old)?;
    // the new base's outputs postdate an older own edit of the checkout's: its delta to base/pick must read newer
    let touched = crate::checkout_stamps::touch_changed_since(root, pick)?;
    Ok(Some(format!(
        "out: refresh ws/{id} from base/{cur} to base/{pick} ({changed} upstream input files changed; {}); kept: {}; {touched} paths differing from base/{pick} set to now",
        tier.name(),
        kept.join(", ")
    )))
}

/// Repo paths whose change makes native redo ninja/AOSP work a newer base already did: the upstream patches and the pins. Refresh gains only there (see [`refresh`]).
pub const UPSTREAM_INPUTS: [&str; 2] = ["patches", crate::sources::FILE];

/// Files under [`UPSTREAM_INPUTS`] that differ between commits `from` and `to`.
fn upstream_changed(root: &Path, from: &str, to: &str) -> Result<usize> {
    let mut args = vec!["diff", "--name-only", from, to, "--"];
    args.extend(UPSTREAM_INPUTS);
    Ok(git(Some(root), &args)?
        .lines()
        .filter(|l| !l.is_empty())
        .count())
}

/// The refresh decision: `changed` upstream input files reach the threshold `min`.
fn wants_refresh(changed: usize, min: u32) -> bool {
    changed >= min as usize
}

/// The checkout's build dir made ([`ensure`]) with its `target/`, before a parent runs cargo there: the checkout's `target` link may name this dir's target/ already (a dir laid again or deleted), an empty copy (no base) lacks it, and cargo, which runs before any xtask code can settle the link, fails on a dangling one.
/// Land's Enter calls it: a missing land dir is laid with the tier rule of [`relay_land`]; a ram dir needs nothing (its `target` link names the boot dir, which exists).
pub fn prepare(root: &Path) -> Result<PathBuf> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let id = checkout_id(root)?;
    let dir = dir_of(&ws, &id);
    if crate::delta::record(&dir)?.is_some() {
        link_target(root, &dir)?;
        return Ok(dir);
    }
    if id == LAND_ID && !present(&dir)? {
        println!("out: {}", relay_land(root, &ws, false)?);
        return Ok(dir);
    }
    let (_, dir) = make(root, true)?;
    let target = target_of(&dir);
    std::fs::create_dir_all(&target).with_context(|| format!("creating {}", target.display()))?;
    Ok(dir)
}

/// Free bytes for unprivileged writes on the filesystem holding `path`.
pub(crate) fn free_bytes(path: &Path) -> Result<u64> {
    let st = rustix::fs::statvfs(path).with_context(|| format!("statvfs {}", path.display()))?;
    Ok(st.f_bavail * st.f_frsize)
}

/// The build dirs under the pool: (id, path), sorted; temp names (`.`-prefixed, a crashed copy) included as written.
fn build_dirs(ws: &Path) -> Result<Vec<(String, PathBuf)>> {
    let dir = pool(ws).join("ws");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for e in rd {
        let e = e?;
        found.push((e.file_name().to_string_lossy().into_owned(), e.path()));
    }
    found.sort();
    Ok(found)
}

/// `(id, path)` of build dirs.
type Dirs = Vec<(String, PathBuf)>;

/// What `out prune` deletes: build dirs whose id no live checkout has (temp leftovers included) and bases beyond the newest [`KEEP_BASES`] that no live ram dir pins ([`crate::delta::pins`]).
/// A lower must not vanish under an upper (delta.rs: a delta lies over its base). Also returns the pinned bases.
fn orphans(ws: &Path, live: &BTreeSet<String>) -> Result<(Dirs, Vec<PathBuf>, BTreeSet<String>)> {
    let (dirs, kept): (Dirs, Dirs) = build_dirs(ws)?
        .into_iter()
        .partition(|(id, _)| !live.contains(id));
    // each store probed once, inside prune's bases lock; no config or a failed probe: not usable, so the pin stands
    let cfg = crate::ws_config::load(ws).ok().map(|c| c.delta);
    let mut usable: BTreeMap<PathBuf, bool> = BTreeMap::new();
    let mut pinned = BTreeSet::new();
    for (id, path) in &kept {
        let Some(rec) = crate::delta::record(path)? else {
            continue;
        };
        let ok = *usable.entry(rec.store.clone()).or_insert_with(|| {
            cfg.as_ref()
                .is_some_and(|c| matches!(crate::delta::probe(&rec.store, c), Ok(Ok(_))))
        });
        if crate::delta::pins(id, &rec, ok) {
            pinned.insert(rec.base);
        }
    }
    let mut old: Vec<PathBuf> = bases(ws)?
        .into_iter()
        .skip(KEEP_BASES)
        .filter(|c| !pinned.contains(c))
        .map(|c| base_of(ws, &c))
        .collect();
    // temp names under base/ (`.`-prefixed: a publish's copy before its rename) exist only while a publish holds ws/land's lock: with the lock free each is a crashed publish's leftover
    if let Some(_free) = build_pool::try_lock_dir(ws, LAND_ID)?
        && let Ok(rd) = std::fs::read_dir(pool(ws).join("base"))
    {
        old.extend(
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| e.path()),
        );
    }
    Ok((dirs, old, pinned))
}

/// `base/<c>: not pinned by ws/<id>` lines: a lost ram delta released base `c` (no other record pins it) and the keep rule now lists it in `old`. Read-only; prune counts `delta-lost-pin` per line under --execute.
fn released_pins(
    ws: &Path,
    live: &BTreeSet<String>,
    pinned: &BTreeSet<String>,
    old: &[PathBuf],
) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for (id, path) in build_dirs(ws)?.iter().filter(|(id, _)| live.contains(id)) {
        let Some(rec) = crate::delta::record(path)? else {
            continue;
        };
        let Some(why) = crate::delta::lost_upper(id, &rec) else {
            continue;
        };
        if !pinned.contains(&rec.base) && old.contains(&base_of(ws, &rec.base)) {
            lines.push(format!(
                "base/{}: not pinned by ws/{id}: its ram delta is lost ({why})",
                rec.base
            ));
        }
    }
    Ok(lines)
}

/// Boot targets ([`boot_of`]) whose id no live checkout has. Nothing else frees them: once a worktree's build dir exists its `target` is moved there, so a boot dir left behind is a checkout gone before its first build or one whose link was replaced.
fn boot_orphans(ws: &Path, live: &BTreeSet<String>) -> Result<Dirs> {
    let boot = pool(ws).join(BOOT);
    let rd = match std::fs::read_dir(&boot) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", boot.display())),
    };
    let mut out = Dirs::new();
    for entry in rd {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if !live.contains(&id) {
            out.push((id, entry.path()));
        }
    }
    out.sort();
    Ok(out)
}

/// Removes orphan boot dir `path` under build dir `id`'s exclusive lock, as the other orphan classes: `false` when a process of that id still holds it.
fn remove_boot(ws: &Path, id: &str, path: &Path) -> Result<bool> {
    let Some(_lock) = build_pool::try_lock_dir(ws, id)? else {
        return Ok(false);
    };
    remove_tree(path)?;
    Ok(true)
}

/// Sorts prune candidates most paths first and returns each one's path count. A copy's metadata scales with its paths, so this is what a prune frees first.
fn rank_by_paths(dirs: &mut Dirs, old: &mut [PathBuf]) -> Result<BTreeMap<PathBuf, u64>> {
    let mut counts = BTreeMap::new();
    for path in dirs.iter().map(|(_, p)| p).chain(old.iter()) {
        counts.insert(path.clone(), path_count(path)?);
    }
    dirs.sort_by_key(|(_, p)| std::cmp::Reverse(counts[p]));
    old.sort_by_key(|p| std::cmp::Reverse(counts[p]));
    Ok(counts)
}

/// The ` (N paths)` note a ranked candidate prints with; empty when unranked.
fn paths_note(counts: &BTreeMap<PathBuf, u64>, path: &Path) -> String {
    counts
        .get(path)
        .map_or_else(String::new, |n| format!(" ({n} paths)"))
}

/// Entries under `dir`, recursively, symlinks not followed.
fn path_count(dir: &Path) -> Result<u64> {
    let mut count = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let entry = entry?;
            count += 1;
            if entry.file_type()?.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Ok(count)
}

fn age(path: &Path) -> String {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or("?".to_owned(), |d| {
            format!("{:.1} h", d.as_secs_f64() / 3600.0)
        })
}

/// The ids of the live checkouts of `root`'s repository: a build dir or remote run dir named otherwise is an orphan.
pub fn live_ids_of(root: &Path) -> Result<BTreeSet<String>> {
    let common = PathBuf::from(git(
        Some(root),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    live_ids(&common)
}

/// The ids of the build dirs whose checkout is live (`root`'s repository).
pub fn live_dirs(root: &Path) -> Result<Vec<String>> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let live = live_ids_of(root)?;
    Ok(build_dirs(&ws)?
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| live.contains(id))
        .collect())
}

/// `out show --json`: every path checkout `id` owns, from the functions the builds use. Read-only. A ram build dir's own record names its store (it may differ from the configured `store`).
fn paths_json(
    root: &Path,
    ws: &Path,
    id: &str,
    copies: Option<&Path>,
    store: Option<&Path>,
) -> Result<serde_json::Value> {
    let dir = dir_of(ws, id);
    let delta = crate::delta::record(&dir)?;
    let tier = match &delta {
        Some(_) => Some("ram"),
        None if present(&dir)? => Some("pool"),
        None => None,
    };
    let store_dir = delta
        .as_ref()
        .map(|rec| rec.dir(id))
        .or_else(|| store.map(|s| s.join(id)));
    let run = crate::out_run::locate(ws, store, id)?;
    let mut run_dirs = vec![crate::out_run::run_dir_of(ws, id)];
    run_dirs.extend(store.map(|s| crate::out_run::ram_run_dir_of(s, id)));
    Ok(serde_json::json!({
        "workspace": ws,
        "checkout": root,
        "id": id,
        "build_dir": dir,
        "build_tier": tier,
        "boot_dir": boot_of(&target_of(&dir)),
        "store_dir": store_dir,
        "run_dir": run.as_ref().map(|(p, _)| p),
        "run_tier": run.as_ref().map(|(_, rec)| &rec.tier),
        "run_dirs": run_dirs,
        "task_copies": copies,
    }))
}

pub fn run(root: &Path, cmd: &Out) -> Result<ExitCode> {
    let ws = Layout::of(root)?.workspace().to_owned();
    let live = live_ids_of(root)?;
    match cmd {
        Out::Show { run: true, .. } => {
            let (_, run, _held) = crate::out_run::ensure(root)?;
            println!("{}", run.display());
        }
        Out::Show { json: true, .. } => {
            let cfg = crate::ws_config::load(&ws)?;
            let layout = Layout::of(root)?;
            let copies = layout.task().map(|(_, dir)| dir);
            let store = cfg.delta.ram_store.value.as_deref();
            let paths = paths_json(root, &ws, &checkout_id(root)?, copies, store)?;
            println!("{paths:#}");
        }
        Out::Show { .. } => {
            let id = checkout_id(root)?;
            let dir = dir_of(&ws, &id);
            if let Some(rec) = crate::delta::record(&dir)? {
                println!(
                    "out: ws/{id}: {} (tier ram: overlay of base/{} + {}; outside build commands the dir is its empty mount point)",
                    dir.display(),
                    rec.base,
                    rec.dir(&id).join("upper").display()
                );
                for (arch, commit) in &rec.parts {
                    println!(
                        "out: ws/{id} part {arch}@{commit} laid ({})",
                        part_root(&ws, arch).join(commit).display()
                    );
                }
                let boot = boot_of(&target_of(&dir)).unwrap_or_default();
                println!(
                    "target: {}",
                    describe_entry(&entry(&root.join(TARGET))?, &boot)
                );
            } else if present(&dir)? {
                let real = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                let base = std::fs::read_to_string(dir.join(BASE_FILE))
                    .map_or("no base".to_owned(), |c| format!("from base/{}", c.trim()));
                println!("out: ws/{id}: {} (tier pool, {base})", real.display());
                let state = describe_entry(&entry(&root.join(TARGET))?, &target_of(&dir));
                println!("target: {state}");
            } else {
                println!("out: ws/{id}: not made yet: the next build command makes it");
            }
            let cfg = crate::ws_config::load(&ws)?;
            match crate::out_run::locate(&ws, cfg.delta.ram_store.value.as_deref(), &id)? {
                Some((run, rec)) => println!("run={} ({})", run.display(), rec.tier),
                None => println!(
                    "run=: not made yet (`cargo xtask out show --run` or an app run makes it, on the ram store when class run fits, else {})",
                    crate::out_run::run_dir_of(&ws, &id).display()
                ),
            }
            let shown = cfg
                .delta
                .ram_store
                .value
                .as_deref()
                .map_or_else(|| "unset".to_owned(), |p| p.display().to_string());
            match crate::delta::probe_store(cfg.delta.ram_store.value.as_deref(), &cfg.delta)? {
                Ok(s) => {
                    println!("delta store {shown}: {}", s.line());
                    let h = crate::delta::hold_now(&ws, &cfg.delta, &s)?;
                    println!(
                        "land hold: {:.2} GiB RAM / {:.2} GiB raw (class native peak at the store ratio; 0 = no land queued or running, or land's reservation stands in, or native never fits)",
                        h.ram as f64 / (1u64 << 30) as f64,
                        h.raw as f64 / (1u64 << 30) as f64
                    );
                }
                Err(why) => println!("delta store {shown}: unusable: {why}"),
            }
            for c in crate::delta::Class::ALL {
                print!(
                    "{}{} {:.1} GiB",
                    if c == crate::delta::Class::Small {
                        "delta peaks: "
                    } else {
                        ", "
                    },
                    c.name(),
                    c.peak(&cfg.delta) as f64 / 1_073_741_824.0
                );
            }
            print!(", regrow {} GiB", cfg.delta.regrow_gib.value);
            println!();
            let p = pool(&ws);
            match free_bytes(&p) {
                Ok(b) => println!(
                    "pool: {} free {:.1} GiB",
                    p.display(),
                    b as f64 / 1_073_741_824.0
                ),
                Err(e) => println!("pool: {}: {e:#}", p.display()),
            }
            match crate::ws_config::load(&ws)
                .and_then(|cfg| crate::disk_floor::pool_rows(&ws, &cfg))
            {
                Ok(rows) => {
                    for (line, short) in rows {
                        println!("{line}{}", if short { " [SHORT]" } else { "" });
                    }
                }
                Err(e) => println!("pool disk rows: {e:#}"),
            }
            for c in bases(&ws)? {
                println!("base/{c}: {}", age(&base_of(&ws, &c)));
            }
            for line in part_lines(&ws, &named_parts(&ws)?)? {
                println!("{line}");
            }
            for (id, path) in build_dirs(&ws)? {
                let state = if live.contains(&id) { "live" } else { "orphan" };
                let tier = if path.join(crate::delta::RECORD).exists() {
                    "ram"
                } else {
                    "pool"
                };
                println!("ws/{id}: {state}, {tier}, {}", age(&path));
            }
            for name in ["ram", "pool", "wait", "refused", "lost", "over"] {
                let n = std::fs::read_to_string(p.join(format!("delta-{name}.count")))
                    .map_or("0".to_owned(), |t| t.trim().to_owned());
                print!(
                    "{}delta-{name} {n}",
                    if name == "ram" { "counts: " } else { ", " }
                );
            }
            let published = std::fs::read_to_string(p.join("publish-ram.count"))
                .map_or("0".to_owned(), |t| t.trim().to_owned());
            println!(", publish-ram {published}");
            let runs = [
                "run-dir-ram",
                "run-dir-pool",
                "run-ram",
                "run-pool",
                "run-full",
            ]
            .map(|n| {
                let v = std::fs::read_to_string(p.join(format!("{n}.count")))
                    .map_or("0".to_owned(), |t| t.trim().to_owned());
                format!("{n} {v}")
            });
            println!("run counts: {}", runs.join(", "));
        }
        Out::Tier { tier, execute } => return set_tier(root, &ws, tier == "ram", *execute),
        Out::Part {
            arch,
            execute,
            prune_units,
        } => {
            return if *prune_units {
                part_prune(root, &ws, arch, *execute)
            } else {
                part(root, &ws, arch, *execute)
            };
        }
        Out::Prune {
            tasks: true,
            execute,
            ..
        } => return crate::out_tasks::run(root, &ws, *execute),
        Out::Prune {
            units: true,
            older_than,
            execute,
            ..
        } => {
            let sweep = out_prune::sweep(&ws, &live_dirs(root)?, true, *older_than, *execute)?;
            return Ok(if sweep.failed == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        Out::Prune {
            units: false,
            execute,
            ..
        } => {
            if prune_dirs(&ws, &live, *execute)?.failed > 0 {
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `out tier`: drops the checkout's build dir and makes it again on tier `ram` (delta.rs make_ram) or `pool` ([`ensure`]); dry run unless `execute`.
fn set_tier(root: &Path, ws: &Path, ram: bool, execute: bool) -> Result<ExitCode> {
    let id = checkout_id(root)?;
    let dir = dir_of(ws, &id);
    let rec = crate::delta::record(&dir)?;
    let now = match (&rec, present(&dir)?) {
        (Some(_), _) => "ram",
        (None, true) => "pool",
        (None, false) => "not made",
    };
    let want = if ram { "ram" } else { "pool" };
    let cfg = crate::ws_config::load(ws)?;
    if ram
        && let Err(why) =
            crate::delta::probe_store(cfg.delta.ram_store.value.as_deref(), &cfg.delta)?
    {
        bail!("no ram tier for ws/{id}: {why}");
    }
    // the run dir follows the explicit choice too (off = exact baseline); its data is regenerable
    crate::out_run::set_tier(root, ws, &cfg.delta, ram, execute)?;
    if now == want {
        println!("out tier: ws/{id} is on tier {want} already");
        return Ok(ExitCode::SUCCESS);
    }
    // ram -> pool moves the dir (delta::spill): the outputs and `built-from` of its last build stay
    let spill = rec.is_some() && !ram;
    if !execute {
        if spill {
            println!(
                "out tier: would spill ws/{id} (ram) to the pool: its merged view copied, outputs kept (dry run; add --execute)"
            );
        } else {
            println!(
                "out tier: would drop ws/{id} ({now}) and make it on tier {want} (dry run; add --execute)"
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    if spill {
        match crate::delta::spill(ws, &id, cfg.disk.pool_min_free.value << 30)? {
            crate::delta::Spilled::Moved(line) => {
                println!("{line}");
                println!("out tier: ws/{id} now on tier pool");
                return Ok(ExitCode::SUCCESS);
            }
            crate::delta::Spilled::Lost(why) => println!(
                "out tier: ws/{id}'s ram delta is lost ({why}): nothing to keep, dropped and made again"
            ),
        }
    }
    {
        let Some(_lock) = build_pool::try_lock_dir(ws, &id)? else {
            bail!("ws/{id} is held by a running command: not changed");
        };
        match &rec {
            Some(r) => crate::delta::drop_ram(ws, &id, r)?,
            None if present(&dir)? => remove_tree(&dir)?,
            None => {}
        }
    }
    if ram {
        let store = cfg
            .delta
            .ram_store
            .value
            .as_deref()
            .context("ram tier without delta.ram_store")?;
        crate::delta::make_ram(root, ws, &id, store, true)?;
    } else {
        make(root, true)?;
    }
    println!("out tier: ws/{id} now on tier {want}");
    Ok(ExitCode::SUCCESS)
}

/// The ids whose ram store dir prune keeps: a build dir holding a ram record, or a live checkout with no build dir yet (make_ram lays the store dir before the mount point). Stray: a checkout gone with no ram dir (a crash between dropping the mount point and the store dir, a checkout removed by hand), and a pool dir's leftover (delta::spill crashed before its last step).
pub(crate) fn store_keep(ws: &Path, live: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut keep: BTreeSet<String> = live
        .iter()
        .filter(|id| !dir_of(ws, id).exists())
        .cloned()
        .collect();
    for (id, path) in build_dirs(ws)? {
        // an unreadable record keeps its store dir: no upper is removed on a guess
        if !matches!(crate::delta::record(&path), Ok(None)) {
            keep.insert(id);
        }
    }
    Ok(keep)
}

/// `out prune` without a flag: build dirs whose checkout is not in `live`, bases beyond the keep rule, and each live checkout's kept gate logs past [`red_logs::KEEP_RUNS`] (red_logs::prune); lists them, `execute` removes them. Returns what was removed and how many removals failed (a busy dir is skipped, not failed).
/// Also `land`'s cleanup child, after the landed worktree is gone. The orphans and bases are under the maintainer's standing approval; the kept gate logs past the keep (red_logs.rs) are not on that list, yet this land cleanup (execute) removes them too.
pub fn prune_dirs(ws: &Path, live: &BTreeSet<String>, execute: bool) -> Result<Pruned> {
    let rows =
        match crate::ws_config::load(ws).and_then(|cfg| crate::disk_floor::pool_rows(ws, &cfg)) {
            Ok(rows) => rows,
            Err(e) => {
                println!("pool metadata: {e:#}");
                Vec::new()
            }
        };
    for (line, _) in &rows {
        println!("{line}");
    }
    // held to the end: a ram dir made meanwhile cannot record a base this prune is deleting
    let _pins = crate::delta::bases_lock(ws)?;
    let (mut dirs, mut old, pinned) = orphans(ws, live)?;
    for c in &pinned {
        println!("base/{c}: kept: a ram delta lies over it");
    }
    for line in released_pins(ws, live, &pinned, &old)? {
        println!("{line}");
        if execute {
            count(ws, "delta-lost-pin");
        }
    }
    let counts = if rows.iter().any(|(_, short)| *short) {
        println!(
            "out prune: a pool row is short: candidates ranked most paths first (a copy's metadata scales with its paths)"
        );
        rank_by_paths(&mut dirs, &mut old)?
    } else {
        BTreeMap::new()
    };
    let mut done = Pruned::default();
    for (id, path) in &dirs {
        if !execute {
            done.dirs += 1;
            println!(
                "orphan ws/{id}: {} (checkout gone){}",
                path.display(),
                paths_note(&counts, path)
            );
            continue;
        }
        let gone = |path: &Path| match crate::delta::record(path)? {
            Some(rec) => crate::delta::drop_ram(ws, id, &rec),
            None => remove_tree(path),
        };
        match build_pool::try_lock_dir(ws, id)? {
            None => println!("orphan ws/{id}: busy, skipped: a process holds it"),
            Some(_lock) => match gone(path) {
                Ok(()) => {
                    done.dirs += 1;
                    println!("orphan ws/{id}: removed");
                }
                Err(e) => {
                    done.failed += 1;
                    println!("orphan ws/{id}: FAILED: {e:#}");
                }
            },
        }
    }
    let store = crate::ws_config::load(ws)?.delta.ram_store.value;
    let runs = crate::out_run::orphans(ws, store.as_deref(), live)?;
    for (id, path) in &runs {
        if !execute {
            done.runs += 1;
            println!("orphan run/{id}: {} (checkout gone)", path.display());
            continue;
        }
        match build_pool::try_lock_dir(ws, id)? {
            None => println!("orphan run/{id}: busy, skipped: a process holds it"),
            Some(_lock) => match remove_tree(path) {
                Ok(()) => {
                    done.runs += 1;
                    println!("orphan run/{id}: removed");
                }
                Err(e) => {
                    done.failed += 1;
                    println!("orphan run/{id}: FAILED: {e:#}");
                }
            },
        }
    }
    let boots = boot_orphans(ws, live)?;
    for (id, path) in &boots {
        if !execute {
            done.boots += 1;
            println!("orphan boot/{id}: {} (checkout gone)", path.display());
            continue;
        }
        match remove_boot(ws, id, path) {
            Ok(true) => {
                done.boots += 1;
                println!("orphan boot/{id}: removed");
            }
            Ok(false) => println!("orphan boot/{id}: busy, skipped: a process holds it"),
            Err(e) => {
                done.failed += 1;
                println!("orphan boot/{id}: FAILED: {e:#}");
            }
        }
    }
    let keep = store_keep(ws, live)?;
    // an unset store has no dirs to sweep: a store removed from workspace.toml keeps its strays until the line is back
    let strays = store
        .as_deref()
        .map_or_else(Vec::new, |s| crate::delta::orphan_store_dirs(s, ws, &keep));
    for (id, path) in &strays {
        if !execute {
            done.strays += 1;
            println!("orphan ram delta {id}: {} (checkout gone)", path.display());
            continue;
        }
        match crate::delta::remove_orphan_store(ws, id, path) {
            Ok(true) => {
                done.strays += 1;
                println!("orphan ram delta {id}: removed");
            }
            Ok(false) => println!("orphan ram delta {id}: busy, skipped: mounted"),
            Err(e) => {
                done.failed += 1;
                println!("orphan ram delta {id}: FAILED: {e:#}");
            }
        }
    }
    for path in &old {
        if !execute {
            done.bases += 1;
            println!("old base {}{}", path.display(), paths_note(&counts, path));
            continue;
        }
        match remove_tree(path) {
            Ok(()) => {
                done.bases += 1;
                println!("old base {}: removed", path.display());
            }
            Err(e) => {
                done.failed += 1;
                println!("old base {}: FAILED: {e:#}", path.display());
            }
        }
    }
    // arch parts: complete ones past the newest KEEP_PARTS that no record names, and partial publishes (no `.part`)
    let named = named_parts(ws)?;
    let mut newest = BTreeMap::new();
    let mut parts: Vec<(String, String, bool)> = Vec::new();
    for arch in part_arches(ws)? {
        let (complete, partial) = parts_of(ws, &arch)?;
        parts.extend(partial.into_iter().map(|c| (arch.clone(), c, false)));
        newest.insert(arch, complete);
    }
    parts.extend(
        stale_parts(&newest, &named, KEEP_PARTS)
            .into_iter()
            .map(|(arch, c)| (arch, c, true)),
    );
    for (arch, commit, complete) in &parts {
        let label = if *complete {
            "old part"
        } else {
            "partial part"
        };
        let path = part_root(ws, arch).join(commit);
        if !execute {
            done.parts += 1;
            println!("{label} {arch}/{commit}");
            continue;
        }
        match remove_tree(&path) {
            Ok(()) => {
                done.parts += 1;
                println!("{label} {arch}/{commit}: removed");
            }
            Err(e) => {
                done.failed += 1;
                println!("{label} {arch}/{commit}: FAILED: {e:#}");
            }
        }
    }
    let (kept_runs, kept_failed) = red_logs::prune(ws, live, execute)?;
    done.kept_runs = kept_runs;
    done.failed += kept_failed;
    println!("{}", done.line(execute));
    Ok(done)
}

/// What [`prune_dirs`] removed (dry run: would remove), per class. A busy skip is in no count.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub dirs: usize,
    pub runs: usize,
    pub boots: usize,
    pub strays: usize,
    pub bases: usize,
    pub parts: usize,
    pub kept_runs: usize,
    /// Removals that failed.
    pub failed: usize,
}

impl Pruned {
    fn line(&self, execute: bool) -> String {
        let verb = if execute {
            "removed"
        } else {
            "dry run, would remove (add --execute)"
        };
        let failed = match self.failed {
            0 => String::new(),
            n => format!("; FAILED to remove {n} (rows above)"),
        };
        format!(
            "out prune: {verb} {} orphan build dir(s), {} orphan run dir(s), {} orphan boot dir(s), {} orphan ram delta(s), {} old base(s), {} arch part(s) and {} kept gate-log run(s) past the keep{failed}",
            self.dirs, self.runs, self.boots, self.strays, self.bases, self.parts, self.kept_runs
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_exec_fixture::write_exe;

    fn all_true() -> PartFacts {
        PartFacts {
            cross: true,
            head_base: true,
            clean: true,
            no_task_copies: true,
            built_from: Ok(()),
            lower_ancestor: true,
            lower_arch_free: true,
        }
    }

    /// Gate: each refusal trips on its own false fact, by name; all true passes. Break: dropping a check passes its case -> red.
    #[test]
    fn part_refuses_each_fact_by_name() {
        assert!(part_judge(&all_true()).is_ok());
        let cases: [(PartFacts, &str); 7] = [
            (
                PartFacts {
                    cross: false,
                    ..all_true()
                },
                "cross host",
            ),
            (
                PartFacts {
                    head_base: false,
                    ..all_true()
                },
                "not a base",
            ),
            (
                PartFacts {
                    clean: false,
                    ..all_true()
                },
                "porcelain",
            ),
            (
                PartFacts {
                    no_task_copies: false,
                    ..all_true()
                },
                "task copies",
            ),
            (
                PartFacts {
                    built_from: Err(anyhow::anyhow!("another source state")),
                    ..all_true()
                },
                "built-from",
            ),
            (
                PartFacts {
                    lower_ancestor: false,
                    ..all_true()
                },
                "ancestor of HEAD",
            ),
            (
                PartFacts {
                    lower_arch_free: false,
                    ..all_true()
                },
                "<arch>/ entry",
            ),
        ];
        // every case reported, so a red run names each check it lost
        let mut missed = Vec::new();
        for (facts, phrase) in cases {
            match part_judge(&facts) {
                Err(e) if format!("{e:#}").contains(phrase) => {}
                other => missed.push(format!("{phrase}: {other:?}")),
            }
        }
        assert!(missed.is_empty(), "not refused by name: {missed:#?}");
    }

    /// Gate: a lower that is a `pool/base` commit and an ancestor of HEAD passes; HEAD itself (the old rule's case) too. Break: `is_lower_ancestor` refuses every lower -> red.
    #[test]
    fn lower_that_is_an_ancestor_base_passes() {
        let ws = scratch("lower-ancestor");
        let repo = ws.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let g = |args: &[&str]| git(Some(&repo), args).expect("git");
        let commit = |msg: &str| {
            g(&["add", "-A"]);
            g(&[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                msg,
            ]);
            g(&["rev-parse", "HEAD"])
        };
        g(&["init", "-q", "-b", "main"]);
        put(&repo.join("f"));
        let base = commit("a");
        put(&repo.join("g"));
        let head = commit("b");
        for c in [&base, &head] {
            std::fs::create_dir_all(base_of(&ws, c)).expect("base");
        }
        assert!(is_lower_ancestor(&repo, &ws, &base, &head).expect("judge"));
        assert!(is_lower_ancestor(&repo, &ws, &head, &head).expect("judge"));
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Gate: a `pool/base` commit off HEAD's history (a side branch) is refused. Break: `is_lower_ancestor` without the ancestry test passes it -> red.
    #[test]
    fn lower_on_a_side_branch_is_refused() {
        let ws = scratch("lower-side");
        let repo = ws.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let g = |args: &[&str]| git(Some(&repo), args).expect("git");
        let commit = |msg: &str| {
            g(&["add", "-A"]);
            g(&[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                msg,
            ]);
            g(&["rev-parse", "HEAD"])
        };
        g(&["init", "-q", "-b", "main"]);
        put(&repo.join("f"));
        commit("a");
        g(&["checkout", "-q", "-b", "side"]);
        put(&repo.join("s"));
        let side = commit("side");
        g(&["checkout", "-q", "main"]);
        put(&repo.join("g"));
        let head = commit("b");
        for c in [&side, &head] {
            std::fs::create_dir_all(base_of(&ws, c)).expect("base");
        }
        assert!(!is_lower_ancestor(&repo, &ws, &side, &head).expect("judge"));
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Gate: a `pool/base` holding an `<arch>/` entry is refused (a dir; a dangling link too); an arch-free base and another arch's dir are not. Break: `base_has_arch` answers false -> red.
    #[test]
    fn base_with_an_arch_entry_is_refused() {
        let ws = scratch("base-arch");
        let base = base_of(&ws, "c1");
        std::fs::create_dir_all(base.join("x86_64")).expect("other arch");
        assert!(!base_has_arch(&ws, "c1", "riscv64"));
        put(&base.join("riscv64").join("out"));
        assert!(base_has_arch(&ws, "c1", "riscv64"));
        assert!(!base_has_arch(&ws, "c1", "arm64"));
        std::os::unix::fs::symlink("/nonexistent", base.join("arm64")).expect("link");
        assert!(base_has_arch(&ws, "c1", "arm64"));
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Gate: the pool keeps its floor after the writes; exactly at the floor passes. Break: no check passes a short pool -> red.
    #[test]
    fn part_space_keeps_the_floor_after_the_writes() {
        let g = 1u64 << 30;
        assert!(part_space(10 * g, 4 * g, 5 * g).is_ok());
        assert!(
            part_space(10 * g, 5 * g, 5 * g).is_ok(),
            "exactly the floor"
        );
        let err = part_space(10 * g, 6 * g, 5 * g).expect_err("4 GiB left under a 5 GiB floor");
        assert!(format!("{err:#}").contains("4.00 GiB left"), "{err:#}");
    }

    /// Gate: per arch the newest `keep` are kept, the older listed; a commit a record names is kept whatever its age. Break: ignoring the records lists `c1` -> red.
    #[test]
    fn stale_parts_keep_the_newest_and_the_named() {
        let commits = |v: &[&str]| v.iter().map(|c| (*c).to_owned()).collect::<Vec<String>>();
        let newest = BTreeMap::from([
            ("riscv64".to_owned(), commits(&["c3", "c2", "c1"])),
            ("arm64".to_owned(), commits(&["a1"])),
        ]);
        let none = BTreeSet::new();
        let riscv = |c: &str| ("riscv64".to_owned(), c.to_owned());
        assert_eq!(
            stale_parts(&newest, &none, KEEP_PARTS),
            [riscv("c2"), riscv("c1")]
        );
        let named = BTreeSet::from([riscv("c1")]);
        assert_eq!(stale_parts(&newest, &named, KEEP_PARTS), [riscv("c2")]);
        assert!(stale_parts(&newest, &none, 3).is_empty());
    }

    /// `out show`'s part lines on a fixture: each complete part's size from its `.part` stamp, and the keep rule `out prune` applies (the newest and the named parts stay). A stamp without size and a partial publish say so.
    /// Break: named parts ignored, so c2 reads as removed.
    #[test]
    fn part_lines_name_size_and_keep_rule() {
        let ws = scratch("part-lines");
        // created oldest first, so c3 is the newest by publish mtime
        for (commit, stamp) in [
            ("c1", "commit=c1\narch=riscv64\nbase=b0\n"),
            ("c2", "commit=c2\narch=riscv64\nbase=b0\nsize=2147483648\n"),
            ("c3", "commit=c3\narch=riscv64\nbase=b0\nsize=3221225472\n"),
        ] {
            let sub = part_of(&ws, "riscv64", commit);
            std::fs::create_dir_all(&sub).expect("part");
            std::fs::write(sub.join(PART_FILE), stamp).expect("stamp");
        }
        // a partial publish: its arch subtree has no .part
        std::fs::create_dir_all(part_of(&ws, "riscv64", "c0")).expect("partial");
        let named = BTreeSet::from([("riscv64".to_owned(), "c2".to_owned())]);
        assert_eq!(
            part_lines(&ws, &named).expect("lines"),
            [
                "part riscv64@c3: 3.00 GiB, kept: newest 1",
                "part riscv64@c2: 2.00 GiB, kept: named by a record",
                "part riscv64@c1: size unknown (no size= in its .part), out prune removes it (past the newest 1, named by no record)",
                "part riscv64@c0: partial (no .part), out prune removes it",
            ]
        );
    }

    /// The stamp a publish writes carries the size `out show` reads back; a stamp without one reads as none.
    /// Break: the stamp writes size 0.
    #[test]
    fn part_stamp_carries_the_size_show_reads() {
        let dir = scratch("part-stamp");
        std::fs::write(
            dir.join(PART_FILE),
            part_stamp("c1", "riscv64", "b0", 3 << 30),
        )
        .expect("stamp");
        assert_eq!(part_size(&dir).expect("size"), Some(3 << 30));
        std::fs::write(dir.join(PART_FILE), "commit=c1\narch=riscv64\nbase=b0\n")
            .expect("old stamp");
        assert_eq!(part_size(&dir).expect("size"), None);
    }

    /// Complete parts (a `<arch>/.part`) newest first by publish mtime; a commit without the record is partial; a `.`-prefixed temp is neither.
    #[test]
    fn parts_of_lists_complete_then_partial() {
        let ws = scratch("parts");
        for c in ["c1", "c2"] {
            let p = part_of(&ws, "riscv64", c);
            std::fs::create_dir_all(&p).expect("part");
            std::fs::write(p.join(PART_FILE), "commit=x\n").expect("record");
        }
        // c2 published before c1
        std::fs::File::open(part_of(&ws, "riscv64", "c2"))
            .and_then(|d| {
                d.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000))
            })
            .expect("mtime");
        std::fs::create_dir_all(part_of(&ws, "riscv64", "c3")).expect("partial");
        std::fs::create_dir_all(part_root(&ws, "riscv64").join(".c4.pub-1")).expect("temp");
        let (complete, partial) = parts_of(&ws, "riscv64").expect("parts");
        assert_eq!(complete, ["c1", "c2"]);
        assert_eq!(partial, ["c3"]);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Demand is derived: a live record (land's excluded) naming a part of the host, or its upper holding `<host>/`.
    #[test]
    fn demand_is_a_live_record_naming_a_part_or_an_upper_holding_the_host() {
        let ws = scratch("demand");
        let store = ws.join("store");
        let ram = |id: &str, parts: &str, upper: &[&str]| {
            let dir = dir_of(&ws, id);
            std::fs::create_dir_all(&dir).expect("ws");
            let text = format!("base=b\nstore={}\n{parts}", store.display());
            std::fs::write(dir.join(crate::delta::RECORD), text).expect("record");
            for host in upper {
                std::fs::create_dir_all(store.join(id).join("upper").join(host)).expect("upper");
            }
        };
        let live = BTreeSet::from(["idle", "land", "a", "b"].map(str::to_owned));
        let hosts = ["riscv64".to_owned(), "riscv64-gc".to_owned()];
        let demand = || demand_hosts(&ws, &live, &hosts).expect("demand");
        ram("idle", "", &[]);
        ram(LAND_ID, "part=riscv64@c\n", &["riscv64"]);
        ram("gone", "part=riscv64@c\n", &["riscv64"]);
        assert_eq!(demand(), [""; 0]);
        ram("a", "part=riscv64-gc@c\n", &[]);
        assert_eq!(demand(), ["riscv64-gc"]);
        ram("b", "", &["riscv64"]);
        assert_eq!(demand(), ["riscv64", "riscv64-gc"]);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// A variant host (`<arch>-<v>`) is its own cross host: its out dir, its part, its own-bytes skip.
    #[test]
    fn a_variant_host_has_its_own_part() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo");
        let gc = "riscv64-gc";
        let cross = crate::delta::cross_dirs(root).expect("cross");
        assert!(cross.iter().any(|h| h == gc), "{cross:?}");
        let host = crate::native::cross_host_of(root, Path::new("ws/x/riscv64-gc"));
        assert_eq!(host.expect("host").as_deref(), Some(gc));
        let ws = scratch("variant-part");
        let head = git(Some(root), &["rev-parse", "HEAD"]).expect("head");
        let part = part_of(&ws, gc, &head);
        std::fs::create_dir_all(&part).expect("part");
        std::fs::write(part.join(PART_FILE), "commit=x\n").expect("stamp");
        assert_eq!(pick_part(root, &ws, gc).expect("pick"), Some(head));
        assert_eq!(pick_part(root, &ws, "riscv64").expect("pick"), None);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// A scratch workspace whose delta store is absent (pool tier): a test never reaches the host's store, which every workspace shares by id (2026-11-21 and 2026-11-22: scratch runs wrote and deleted store dirs of live ids).
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-out-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("scratch");
        let toml = format!(
            "[delta]\nram_store = \"{}\"\n",
            d.join("no-ram-store").display()
        );
        std::fs::write(d.join("workspace.toml"), toml).expect("workspace.toml");
        d
    }

    /// Writes a cargo unit under build dir `dir`: fingerprint `<profile>/.fingerprint/<pkg>-<hash>` with kind file `<kind>-<pkg>`, dep-info recording `env` as an `# env-dep:` line. Returns the fingerprint dir.
    fn cargo_unit(
        dir: &Path,
        profile: &str,
        pkg: &str,
        hash: &str,
        kind: &str,
        env: &str,
    ) -> PathBuf {
        let fp = dir
            .join(profile)
            .join(".fingerprint")
            .join(format!("{pkg}-{hash}"));
        std::fs::create_dir_all(&fp).unwrap();
        std::fs::write(fp.join(format!("{kind}-{pkg}")), "").unwrap();
        let deps = dir.join(profile).join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(
            deps.join(format!("{}-{hash}.d", pkg.replace('-', "_"))),
            format!("x: a.rs\n\n# env-dep:{env}\n"),
        )
        .unwrap();
        fp
    }

    /// Land's own dir: on the pool every path its base's units name is its own (`wt/land/target` links to `ws/land/target`), so nothing goes; on ram `wt/land/target` links to the boot dir, so a test whose OUT_DIR goes through it goes (the 2026-11-22 shape.rs case), while one naming the checkout's sources or `ws/land/target` (what cargo gets inside the namespace) stays.
    #[test]
    fn land_on_ram_forgets_executables_reading_through_its_target_link() {
        let ws = Path::new("/w");
        let make = |name: &str| {
            let dir = scratch(name);
            let link = cargo_unit(
                &dir,
                "target/debug",
                "atl-bionic",
                "aa",
                "test-integration-test",
                "OUT_DIR=/w/wt/land/target/debug/build/atl-bionic-1/out",
            );
            let src = cargo_unit(
                &dir,
                "target/debug",
                "tool",
                "bb",
                "bin",
                "CARGO_MANIFEST_DIR=/w/wt/land/crates/tool",
            );
            let real = cargo_unit(
                &dir,
                "target/debug",
                "x",
                "cc",
                "test-lib",
                "OUT_DIR=/w/out/pool/ws/land/target/debug/build/x-1/out",
            );
            (dir, link, src, real)
        };
        let (dir, link, src, real) = make("forget-land-pool");
        assert_eq!(
            forget_runs_reading(&dir, &foreign_paths(ws, LAND_ID, false)).unwrap(),
            0
        );
        assert!(link.exists() && src.exists() && real.exists());
        let _ = std::fs::remove_dir_all(&dir);
        let (dir, link, src, real) = make("forget-land-ram");
        assert_eq!(
            forget_runs_reading(&dir, &foreign_paths(ws, LAND_ID, true)).unwrap(),
            1
        );
        assert!(!link.exists() && src.exists() && real.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only a test or bin unit whose dep-info names land's checkout or dir loses its fingerprint in another checkout's dir: a lib naming it, a test naming another path, and the cross-target layout's units stay or go by the same rule.
    #[test]
    fn copied_executables_reading_the_builder_are_forgotten() {
        let dir = scratch("forget-runs");
        let ws = Path::new("/w");
        let unit = |profile: &str, pkg: &str, hash: &str, kind: &str, env: &str| {
            cargo_unit(&dir, profile, pkg, hash, kind, env)
        };
        let land_dir = "OUT_DIR=/w/wt/land/target/debug/build/b-1/out";
        // a base land built on ram: cargo got `ws/land/target` as CARGO_TARGET_DIR
        let ram_built = unit(
            "target/debug",
            "atl-gfx",
            "ff",
            "test-integration-test",
            "OUT_DIR=/w/out/pool/ws/land/target/debug/build/g-1/out",
        );
        let test = unit(
            "target/debug",
            "atl-bionic",
            "aa",
            "test-integration-test",
            land_dir,
        );
        let bin = unit(
            "target/x86_64-unknown-linux-gnu/debug",
            "tool",
            "bb",
            "bin",
            "CARGO_MANIFEST_DIR=/w/wt/land/crates/tool",
        );
        let lib = unit("target/debug", "atl-layout", "cc", "lib", land_dir);
        let own = unit(
            "target/debug",
            "atl-bionic",
            "dd",
            "test-integration-test",
            "CARGO_MANIFEST_DIR=/w/wt/child/crates/atl-bionic",
        );
        // `/w/wt/landing` shares the prefix but is another checkout
        let near = unit(
            "target/debug",
            "x",
            "ee",
            "test-lib",
            "CARGO_MANIFEST_DIR=/w/wt/landing/crates/x",
        );
        for ram in [false, true] {
            assert_eq!(
                foreign_paths(ws, "child", ram),
                foreign_paths(ws, "child", false)
            );
        }
        assert_eq!(
            forget_runs_reading(&dir, &foreign_paths(ws, "child", false)).unwrap(),
            3
        );
        assert!(!test.exists() && !bin.exists() && !ram_built.exists());
        assert!(lib.exists() && own.exists() && near.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn put(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, "x\n").expect("file");
    }

    /// Independent counts: a = 3 files; b = 1 file + dir s with 2 files = 4 entries; c = empty = 0. Ranked most paths first.
    #[test]
    fn prune_ranks_candidates_by_paths() {
        let root = scratch("rank");
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        for i in 0..3 {
            put(&a.join(format!("f{i}")));
        }
        put(&b.join("f0"));
        put(&b.join("s").join("f0"));
        put(&b.join("s").join("f1"));
        std::fs::create_dir_all(&c).expect("empty dir");
        let mut dirs = vec![("x".to_owned(), a.clone()), ("y".to_owned(), c.clone())];
        let mut old = vec![b.clone()];
        let counts = rank_by_paths(&mut dirs, &mut old).expect("ranked");
        assert_eq!(old.as_slice(), std::slice::from_ref(&b));
        assert_eq!(
            dirs.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>(),
            [a.clone(), c.clone()]
        );
        assert_eq!(counts[&a], 3);
        assert_eq!(counts[&b], 4);
        assert_eq!(counts[&c], 0);
        assert_eq!(paths_note(&counts, &b), " (4 paths)");
        assert_eq!(paths_note(&BTreeMap::new(), &b), "");
    }

    /// Only a copy into `<ws>/out/pool` writes the pool's metadata; a copy elsewhere is not gated.
    #[test]
    fn pool_ws_is_the_workspace_of_a_pool_copy_only() {
        assert_eq!(
            pool_ws(Path::new("/w/out/pool/ws/repo")),
            Some(Path::new("/w"))
        );
        assert_eq!(
            pool_ws(Path::new("/w/out/pool/base/c1")),
            Some(Path::new("/w"))
        );
        assert_eq!(pool_ws(Path::new("/w/out/other/c1")), None);
    }

    #[test]
    fn ids_are_main_or_the_worktree_name() {
        let common = Path::new("/r/.git");
        assert_eq!(id_of(common, common).expect("main"), MAIN_ID);
        assert_eq!(
            id_of(&common.join("worktrees/snap-x3"), common).expect("worktree"),
            "snap-x3"
        );
        assert!(id_of(&common.join("worktrees/repo"), common).is_err());
        assert!(id_of(Path::new("/elsewhere/.git"), common).is_err());
    }

    #[test]
    fn workspace_of_inverts_dir_of() {
        let ws = Path::new("/home/u/atl-next");
        assert_eq!(workspace_of(&dir_of(ws, "a")), Some(ws));
    }

    #[test]
    fn live_ids_skip_worktrees_whose_checkout_is_gone() {
        let d = scratch("live");
        let common = d.join("repo/.git");
        for (name, checkout) in [("here", d.join("wt/here")), ("gone", d.join("wt/gone"))] {
            put(&common.join("worktrees").join(name).join("gitdir"));
            std::fs::write(
                common.join("worktrees").join(name).join("gitdir"),
                format!("{}\n", checkout.join(".git").display()),
            )
            .expect("gitdir");
        }
        std::fs::create_dir_all(d.join("wt/here")).expect("checkout");
        let ids = live_ids(&common).expect("ids");
        assert_eq!(ids, BTreeSet::from([MAIN_ID.to_owned(), "here".to_owned()]));
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// Both tiers copy the same tree and leave no temp name; `/dev/shm` (tmpfs, no reflink) must probe `Copy`. The `Reflink` tier is gated on the btrfs pool by hand (`cargo xtask out show` after a fresh worktree's first build): a test cannot assume a reflink filesystem.
    #[test]
    fn copy_tree_copies_through_a_temp_name_with_the_probed_tier() {
        let d = PathBuf::from("/dev/shm").join(format!("xtask-out-tier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        put(&d.join("base/c1/build.ninja"));
        put(&d.join("base/c1/sub/x.o"));
        std::os::unix::fs::symlink("sub/x.o", d.join("base/c1/link")).expect("link");
        std::fs::create_dir_all(d.join("ws")).expect("ws");
        assert_eq!(
            probe(&d.join("base/c1"), &d.join("ws")).expect("probe"),
            Tier::Copy
        );
        let tier = copy_tree(&d.join("base/c1"), &d.join("ws/a"), Some("c1"), &[]).expect("copy");
        assert_eq!(tier, Tier::Copy);
        assert!(d.join("ws/a/sub/x.o").is_file());
        assert_eq!(
            std::fs::read_link(d.join("ws/a/link")).expect("link kept"),
            Path::new("sub/x.o")
        );
        assert_eq!(
            std::fs::read_to_string(d.join("ws/a").join(BASE_FILE)).expect(".base"),
            "c1\n"
        );
        let names: Vec<String> = std::fs::read_dir(d.join("ws"))
            .expect("ws")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["a".to_owned()],
            "a temp name or probe file stayed"
        );
        assert!(!d.join("base/c1").join(".atl-reflink-probe").exists());
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// A publish copy keeps the gate's target out of a base and every other entry in: a child reflinks the base, so a path-keyed target there would be inherited.
    #[test]
    fn a_base_copy_leaves_the_bootstrap_target_out() {
        let d = scratch("base-skip");
        put(&d.join("ws/land/target/x"));
        put(&d.join("ws/land/cargo/y"));
        put(&d.join("ws/land").join(BOOTSTRAP_DIR).join("z"));
        std::fs::create_dir_all(d.join("base")).expect("base");
        copy_base(&d.join("ws/land"), &d.join("base/c"), &[BOOTSTRAP_DIR]).expect("copy");
        assert!(d.join("base/c/target/x").is_file());
        assert!(d.join("base/c/cargo/y").is_file());
        assert!(!d.join("base/c").join(BOOTSTRAP_DIR).exists());
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// Holds are per workspace root: a second root's hold is taken although the id is held under the first (the table was keyed by id alone), and releasing one root leaves the other held.
    #[test]
    fn a_hold_is_taken_for_each_workspace_root() {
        let (a, b) = (scratch("hold-a"), scratch("hold-b"));
        hold(&a, "x").expect("hold a");
        hold(&b, "x").expect("hold b");
        let busy = |ws: &Path| build_pool::try_lock_dir(ws, "x").expect("probe").is_none();
        assert!(busy(&a) && busy(&b), "a root's hold was skipped");
        assert_eq!(
            release_holds(&a).expect("release a"),
            BTreeSet::from(["x".to_owned()])
        );
        assert!(!busy(&a), "releasing root a left it held");
        assert!(busy(&b), "releasing root a dropped root b's hold");
        release_holds(&b).expect("release b");
        std::fs::remove_dir_all(&a).expect("cleanup a");
        std::fs::remove_dir_all(&b).expect("cleanup b");
    }

    /// A publish's temp under base/ is a prune candidate only while no publish can be writing it (ws/land's lock free); bases() never ranks it.
    #[test]
    fn base_temps_are_pruned_only_with_land_idle() {
        let ws = scratch("base-temps");
        let tmp = pool(&ws).join("base").join(".c1.pub-1");
        put(&tmp.join("f"));
        put(&base_of(&ws, "c0").join("f"));
        assert_eq!(bases(&ws).expect("bases"), ["c0"]);
        let live = BTreeSet::from([MAIN_ID.to_owned()]);
        let (_, old, _) = orphans(&ws, &live).expect("orphans");
        assert_eq!(old, vec![tmp.clone()]);
        let held = build_pool::try_lock_dir(&ws, LAND_ID)
            .expect("lock")
            .expect("free");
        let (_, old, _) = orphans(&ws, &live).expect("orphans");
        assert!(old.is_empty(), "a publish may be writing it: {old:?}");
        drop(held);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Old bases holding read-only dirs: 4 bases and a publish temp = 3 past the keep + 1 temp. A removal that fails (base/ unwritable) is counted as failed, not removed; once writable all 4 go and the newest stays.
    #[test]
    fn prune_removes_read_only_trees_and_counts_only_removals() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).expect("chmod");
        };
        let ws = scratch("prune-ro");
        let base = pool(&ws).join("base");
        let trees = ["c0", "c1", "c2", "c3", ".c4.pub-1"].map(|n| base.join(n));
        for tree in &trees {
            put(&tree.join("root.data/misc_ce/0/f"));
            mode(&tree.join("root.data/misc_ce"), 0o551);
        }
        let live = BTreeSet::from([MAIN_ID.to_owned()]);
        let want = |bases, failed| Pruned {
            bases,
            failed,
            ..Pruned::default()
        };
        assert_eq!(prune_dirs(&ws, &live, false).expect("dry run"), want(4, 0));
        mode(&base, 0o555);
        let held = prune_dirs(&ws, &live, true);
        mode(&base, 0o755);
        let held = held.expect("prune");
        assert_eq!(held, want(0, 4));
        assert!(
            held.line(true).contains("0 old base(s)")
                && held.line(true).contains("FAILED to remove 4"),
            "{}",
            held.line(true)
        );
        assert_eq!(prune_dirs(&ws, &live, true).expect("prune"), want(4, 0));
        assert_eq!(trees.iter().filter(|t| t.exists()).count(), 1);
        remove_tree(&ws).expect("cleanup");
    }

    /// Land on the ram tier, end to end without a build tool: laid over base/A, a "build" through the mounted overlay (modify, delete, replace a dir, gate state), publish -> base/B equals the merged view the build saw (minus gate state and `.base`, plus the stamps), ws/land laid again over base/B with the gate state carried and an otherwise empty upper; reset keeps ram; with the store gone reset falls back to the pool and keeps the gate state; a pool dir that would stay pool is kept by publish.
    #[test]
    fn land_on_ram_publishes_and_lays_again() {
        let ws = scratch("land-ram");
        let store =
            Path::new("/dev/shm").join(format!("xtask-out-{}-land-ram", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        std::fs::create_dir_all(&store).expect("store");
        // tiny peaks: the tier rule, not this host's free RAM, is under test
        let toml = |store: &Path| {
            format!(
                "[delta]\nram_store = \"{}\"\npeak_native_gib = 0.01\nram_margin_gib = 0\n",
                store.display()
            )
        };
        std::fs::write(ws.join("workspace.toml"), toml(&store)).expect("toml");
        let repo = ws.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let g = |dir: &Path, args: &[&str]| git(Some(dir), args).expect("git");
        let commit = |msg: &str| {
            g(&repo, &["add", "-A"]);
            g(
                &repo,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "-m",
                    msg,
                ],
            );
            g(&repo, &["rev-parse", "HEAD"])
        };
        g(&repo, &["init", "-q", "-b", "main"]);
        put(&repo.join("f"));
        // publish reads the cross hosts from the checkout's table
        let arches = Path::new(env!("CARGO_MANIFEST_DIR")).join("../arches.toml");
        std::fs::copy(arches, repo.join(crate::arches::FILE)).expect("arches.toml");
        let a = commit("a");
        let land = ws.join("wt").join("land");
        g(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                land.to_str().expect("utf-8"),
                &a,
            ],
        );
        assert_eq!(checkout_id(&land).expect("id"), LAND_ID);
        let base_a = base_of(&ws, &a);
        for p in [
            "target/debug/own",
            "target/debug/.fingerprint/u/f",
            "target/debug/incremental/old/s",
            "gone",
            "dir/x",
            "kept",
        ] {
            put(&base_a.join(p));
        }
        let laid = relay_land(&land, &ws, false).expect("lay");
        assert!(laid.contains("tier ram"), "{laid}");
        let dir = dir_of(&ws, LAND_ID);
        let rec = crate::delta::record(&dir)
            .expect("record")
            .expect("a ram dir");
        assert_eq!(rec.base, a);
        assert!(
            rec.dir(LAND_ID).join("fresh").exists(),
            "land's ram dir forgets units reading through its target link, which stays at boot (below)"
        );
        assert_eq!(
            entry(&land.join(TARGET)).expect("entry"),
            Entry::Link(boot_of(&target_of(&dir)).expect("boot"))
        );
        // the build, through the overlay as stage mount mounts it; the merged listing taken there
        let merged = ws.join("merged.list");
        let list = "find . -mindepth 1 \\( -type d -printf '%P d %m %T@\\n' \\) -o -printf '%P %y %m %T@ %s\\n' | LC_ALL=C sort";
        let build = format!(
            "set -e; mount -t overlay overlay -o \"$1\" \"$2\"; cd \"$2\"; echo more >> target/debug/own; touch -d 2001-01-01 target/debug/own; rm gone; rm -rf dir && mkdir dir && echo y > dir/y; mkdir -p bootstrap/debug && echo s > bootstrap/debug/state; mkdir riscv64-gc && echo p > riscv64-gc/out; mkdir target/debug/incremental/new && echo s > target/debug/incremental/new/s; {list} > \"$3\""
        );
        let ok = Command::new("unshare")
            .args([
                "--user",
                "--map-root-user",
                "--mount",
                "--propagation",
                "private",
                "--",
                "sh",
                "-c",
            ])
            .arg(&build)
            .arg("sh")
            .arg(crate::delta::mount_options(&ws, LAND_ID, &rec).expect("opts"))
            .arg(&dir)
            .arg(&merged)
            .status()
            .expect("unshare")
            .success();
        assert!(ok, "build in the overlay");
        put(&repo.join("g"));
        let b = commit("b");
        g(&land, &["checkout", "-q", "--detach", &b]);
        let line = publish(&land).expect("publish");
        assert!(
            line.contains("ram upper") && line.contains("tier ram"),
            "{line}"
        );
        let base_b = base_of(&ws, &b);
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("cd \"$1\" && {list}"))
            .arg("sh")
            .arg(&base_b)
            .output()
            .expect("find");
        let strip = |text: &str, extra: &str| -> String {
            text.lines()
                .filter(|l| {
                    !l.starts_with("bootstrap")
                        && !l.starts_with("riscv64-gc")
                        && !l.starts_with(".base ")
                        && !l.starts_with("target/debug/incremental")
                        && !l.starts_with(extra)
                })
                .map(|l| format!("{l}\n"))
                .collect()
        };
        let got = String::from_utf8(out.stdout).expect("utf-8");
        let want = std::fs::read_to_string(&merged).expect("merged");
        assert!(
            want.contains("dir/y f")
                && !want.contains("gone")
                && want.contains("bootstrap/debug/state"),
            "{want}"
        );
        // neither the lower's sessions nor the upper's reach a base
        assert!(want.contains("target/debug/incremental/new/s f"), "{want}");
        assert!(!base_b.join("target/debug/incremental").exists());
        assert_eq!(
            strip(&got, crate::checkout_stamps::FILE),
            strip(&want, "-"),
            "base/B vs the merged view"
        );
        assert!(
            base_b.join(crate::checkout_stamps::FILE).is_file()
                && !base_b.join(BOOTSTRAP_DIR).exists()
                && !base_b.join("riscv64-gc").exists()
                && !base_b.join(BASE_FILE).exists()
        );
        // laid again: over base/B, gate state carried, nothing else of the old upper
        let rec = crate::delta::record(&dir)
            .expect("record")
            .expect("still ram");
        assert_eq!(rec.base, b);
        let upper = rec.dir(LAND_ID).join("upper");
        let mut names: Vec<_> = std::fs::read_dir(&upper)
            .expect("upper")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, [BASE_FILE, BOOTSTRAP_DIR]);
        assert!(upper.join("bootstrap/debug/state").is_file());
        // reset after a failed verify: ram again, gate state kept
        let line = reset_land(&land).expect("recopy");
        assert!(
            line.contains("tier ram") && line.contains("gate state carried"),
            "{line}"
        );
        // the store gone: the pool tier, gate state copied off the store
        std::fs::write(ws.join("workspace.toml"), toml(&ws.join("no-ram-store"))).expect("toml");
        let line = reset_land(&land).expect("recopy to pool");
        assert!(
            line.contains("tier pool") && line.contains("gate state carried"),
            "{line}"
        );
        assert!(crate::delta::record(&dir).expect("record").is_none());
        assert!(dir.join("bootstrap/debug/state").is_file() && dir.join("dir/y").is_file());
        assert!(!rec.dir(LAND_ID).exists(), "the old store dir stays behind");
        // a pool dir that stays pool is kept as it is by publish
        put(&dir.join("target/debug/incremental/own/s"));
        put(&repo.join("h"));
        let c = commit("c");
        g(&land, &["checkout", "-q", "--detach", &c]);
        let line = publish(&land).expect("publish pool");
        assert!(line.contains("stays on tier pool"), "{line}");
        assert!(base_of(&ws, &c).join("dir/y").is_file());
        assert!(
            base_of(&ws, &c)
                .join("target/debug/.fingerprint/u/f")
                .is_file()
        );
        assert!(!base_of(&ws, &c).join("target/debug/incremental").exists());
        assert!(dir.join("target/debug/incremental/own/s").is_file());
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&store)
            .status();
        std::fs::remove_dir_all(&store).expect("cleanup store");
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// The land's gate state is its own: publish leaves it out of the base (other checkouts would reuse it as fresh), and reset_land puts the land's back, so the next land's gate runs warm.
    #[test]
    fn a_land_reset_keeps_the_gate_state() {
        let ws = scratch("recopy");
        let repo = ws.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let g = |args: &[&str]| git(Some(&repo), args).expect("git");
        g(&["init", "-q", "-b", "main"]);
        put(&repo.join("f"));
        g(&["add", "f"]);
        g(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "a",
        ]);
        let head = g(&["rev-parse", "HEAD"]);
        let land = ws.join("land");
        let land_str = land.to_str().expect("utf-8 path");
        g(&["worktree", "add", "-q", "--detach", land_str, head.as_str()]);
        let dir = dir_of(&ws, LAND_ID);
        put(&dir.join(BOOTSTRAP_DIR).join("debug/own"));
        put(&dir.join(TARGET).join("debug/own"));
        // the base as publish copies it (copy_base, without publish's lock)
        std::fs::create_dir_all(pool(&ws).join("base")).expect("base dir");
        copy_base(&dir, &base_of(&ws, &head), &[BOOTSTRAP_DIR]).expect("base");
        assert!(
            !base_of(&ws, &head).join(BOOTSTRAP_DIR).exists(),
            "the base carries the gate state"
        );
        reset_land(&land).expect("reset");
        assert!(
            dir.join(BOOTSTRAP_DIR).join("debug/own").is_file(),
            "reset dropped the land's gate state"
        );
        assert!(
            dir.join(TARGET).join("debug/own").is_file(),
            "reset did not copy the base"
        );
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// The threshold: the two measured cases (D11: 0 upstream files changed, README-only and 40 crate/bp2ninja files) keep at the default; any upstream change refreshes.
    #[test]
    fn refresh_wants_an_upstream_change_at_the_default_threshold() {
        let min = crate::ws_config::DEFAULT_REFRESH_MIN_UPSTREAM_FILES;
        assert!(
            !wants_refresh(0, min),
            "D11 cases changed no upstream input"
        );
        assert!(wants_refresh(1, min));
    }

    /// A checkout rebased past a newer base: native keeps its dir while the rebase changed no upstream input, refreshes it from the newest base (keeping target/) once one changed, and is then a no-op; a dir whose base is not older is left alone.
    #[test]
    fn a_rebased_checkout_is_refreshed_from_the_newer_base_keeping_target() {
        let ws = scratch("refresh");
        let repo = ws.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let g = |args: &[&str]| git(Some(&repo), args).expect("git");
        g(&["init", "-q", "-b", "main"]);
        // a commit writing `file` (None = empty)
        let commit = |m: &str, file: Option<&str>| {
            if let Some(f) = file {
                put(&repo.join(f));
                std::fs::write(repo.join(f), m).expect("write");
                g(&["add", f]);
            }
            g(&[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                m,
            ]);
            g(&["rev-parse", "HEAD"])
        };
        let a = commit("a", None);
        let b = commit("b", Some("crates/x/src/lib.rs"));
        let c = commit("c", Some("patches/aosp/x/0001-x.patch"));
        for (i, c) in [&a, &b, &c].iter().enumerate() {
            let base = base_of(&ws, c);
            put(&base.join("from"));
            std::fs::write(base.join("from"), c.as_str()).expect("mark");
            std::fs::create_dir_all(base.join(TARGET)).expect("base target");
            let t =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i as u64);
            std::fs::File::open(&base)
                .expect("open")
                .set_modified(t)
                .expect("mtime");
        }
        // HEAD at a: the dir came from base a, nothing newer is an ancestor
        g(&["checkout", "-q", "--detach", &a]);
        std::fs::create_dir_all(pool(&ws).join("ws")).expect("pool ws");
        copy_tree(&base_of(&ws, &a), &dir_of(&ws, MAIN_ID), Some(&a), &[]).expect("copy a");
        put(&dir_of(&ws, MAIN_ID).join("target/debug/own"));
        put(&dir_of(&ws, MAIN_ID).join(BOOTSTRAP_DIR).join("debug/own"));
        let line = refresh(&repo).expect("refresh").expect("line");
        assert!(
            line.starts_with("out: keep") && line.contains("newest"),
            "{line}"
        );
        let dir = dir_of(&ws, MAIN_ID);
        // a small rebase: HEAD at b, only a crate changed -> kept
        g(&["checkout", "-q", "--detach", &b]);
        let line = refresh(&repo).expect("refresh").expect("line");
        assert!(
            line.starts_with("out: keep") && line.contains("0 upstream input files"),
            "{line}"
        );
        assert_eq!(std::fs::read_to_string(dir.join("from")).expect("from"), a);
        // the large rebase: HEAD at c, a patch changed -> refreshed
        g(&["checkout", "-q", "--detach", &c]);
        let line = refresh(&repo).expect("refresh").expect("refreshed");
        assert!(
            line.starts_with("out: refresh")
                && line.contains(&format!("from base/{a} to base/{c}")),
            "{line}"
        );
        assert_eq!(std::fs::read_to_string(dir.join("from")).expect("from"), c);
        assert!(dir.join("target/debug/own").is_file(), "target/ not kept");
        assert!(
            dir.join(BOOTSTRAP_DIR).join("debug/own").is_file(),
            "the gate's target not kept"
        );
        let line = refresh(&repo).expect("refresh").expect("line");
        assert!(line.starts_with("out: keep"), "second refresh: {line}");
        let leftovers: Vec<_> = std::fs::read_dir(dir.parent().expect("parent"))
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(leftovers, [MAIN_ID], "old dir or temp left");
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Boot dirs: a gone checkout's is listed and removed, a live checkout's is never listed, a held orphan is skipped.
    #[test]
    fn boot_dirs_of_gone_checkouts_are_pruned_unless_held() {
        let ws = scratch("boot-orphans");
        for id in ["live", "gone", "held"] {
            put(&pool(&ws).join(BOOT).join(id).join("debug/f"));
        }
        let live = BTreeSet::from([MAIN_ID.to_owned(), "live".to_owned()]);
        let ids = |ws: &Path| -> Vec<String> {
            boot_orphans(ws, &live)
                .expect("boots")
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        };
        assert_eq!(ids(&ws), ["gone", "held"]);
        let lock = build_pool::try_lock_dir(&ws, "held")
            .expect("lock")
            .expect("free");
        for (id, path) in boot_orphans(&ws, &live).expect("boots") {
            let removed = remove_boot(&ws, &id, &path).expect("remove");
            assert_eq!(removed, id == "gone", "{id}");
        }
        assert_eq!(ids(&ws), ["held"]);
        assert!(pool(&ws).join(BOOT).join("live/debug/f").is_file());
        drop(lock);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    #[test]
    fn prune_lists_dirs_of_gone_checkouts_and_bases_beyond_the_newest() {
        let ws = scratch("orphans");
        for id in ["repo", "live", "gone", ".x.tmp-1"] {
            std::fs::create_dir_all(dir_of(&ws, id)).expect("dir");
        }
        for (i, c) in ["c1", "c2", "c3"].iter().enumerate() {
            let b = base_of(&ws, c);
            std::fs::create_dir_all(&b).expect("base");
            let t =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i as u64);
            std::fs::File::open(&b)
                .expect("open")
                .set_modified(t)
                .expect("mtime");
        }
        let live = BTreeSet::from(["repo".to_owned(), "live".to_owned()]);
        let (dirs, old, pinned) = orphans(&ws, &live).expect("orphans");
        let ids: Vec<&str> = dirs.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec![".x.tmp-1", "gone"]);
        assert_eq!(old, vec![base_of(&ws, "c2"), base_of(&ws, "c1")]);
        assert!(pinned.is_empty());
        assert_eq!(bases(&ws).expect("bases"), vec!["c3", "c2", "c1"]);
        // a live ram dir over c1 keeps it; a gone checkout's ram dir pins nothing
        std::fs::write(
            dir_of(&ws, "live").join(crate::delta::RECORD),
            "base=c1\nstore=/s\n",
        )
        .expect("record");
        std::fs::write(
            dir_of(&ws, "gone").join(crate::delta::RECORD),
            "base=c2\nstore=/s\n",
        )
        .expect("record");
        let (_, old, pinned) = orphans(&ws, &live).expect("orphans");
        assert_eq!(old, vec![base_of(&ws, "c2")]);
        assert_eq!(pinned, BTreeSet::from(["c1".to_owned()]));
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Live checkout `live` with a record over `c1` (the oldest of three bases) in `store`; the caller lays out the store.
    fn lost_pin_ws(name: &str, store: &Path) -> PathBuf {
        let ws = scratch(name);
        std::fs::create_dir_all(dir_of(&ws, "live")).expect("dir");
        for (i, c) in ["c1", "c2", "c3"].iter().enumerate() {
            let b = base_of(&ws, c);
            std::fs::create_dir_all(&b).expect("base");
            let t =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i as u64);
            std::fs::File::open(&b)
                .expect("open")
                .set_modified(t)
                .expect("mtime");
        }
        let rec = dir_of(&ws, "live").join(crate::delta::RECORD);
        let text = format!("base=c1\nstore={}\n", store.display());
        std::fs::write(rec, text).expect("record");
        ws
    }

    /// Whether [`crate::delta::probe`] reads `store` as a usable (RAM-backed) store: the premise of each test below.
    fn probes_usable(store: &Path) -> bool {
        let cfg = crate::ws_config::parse("", Path::new("/w/workspace.toml"))
            .unwrap()
            .delta;
        matches!(crate::delta::probe(store, &cfg), Ok(Ok(_)))
    }

    /// A fresh tmpfs store under /dev/shm (RAM-backed).
    fn shm_store(tag: &str) -> PathBuf {
        let pid = std::process::id();
        let store = Path::new("/dev/shm").join(format!("xtask-lost-pin-{pid}-{tag}"));
        let _ = std::fs::remove_dir_all(&store);
        std::fs::create_dir_all(&store).expect("store");
        store
    }

    /// A usable store without the checkout's upper: its record pins nothing, c1 is old, and the prune says why.
    #[test]
    fn lost_ram_delta_pins_no_base() {
        let store = shm_store("lost");
        assert!(
            probes_usable(&store),
            "premise: {} is a usable store",
            store.display()
        );
        let ws = lost_pin_ws("lost-pin", &store);
        let live = BTreeSet::from(["live".to_owned()]);
        let (dirs, old, pinned) = orphans(&ws, &live).expect("orphans");
        assert!(dirs.is_empty(), "{dirs:?}");
        assert_eq!(old, vec![base_of(&ws, "c2"), base_of(&ws, "c1")]);
        assert!(pinned.is_empty(), "{pinned:?}");
        let lines = released_pins(&ws, &live, &pinned, &old).expect("released");
        let want = "base/c1: not pinned by ws/live: its ram delta is lost (no upper in ";
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with(want), "{lines:?}");
        std::fs::remove_dir_all(&ws).expect("cleanup");
        std::fs::remove_dir_all(&store).expect("cleanup");
    }

    /// The same usable store with the checkout's upper and work: its record pins c1, which the prune keeps.
    #[test]
    fn intact_ram_delta_pins_its_base() {
        let store = shm_store("intact");
        assert!(
            probes_usable(&store),
            "premise: {} is a usable store",
            store.display()
        );
        std::fs::create_dir_all(store.join("live/upper")).expect("upper");
        std::fs::create_dir_all(store.join("live/work")).expect("work");
        let ws = lost_pin_ws("intact-pin", &store);
        let live = BTreeSet::from(["live".to_owned()]);
        let (_, old, pinned) = orphans(&ws, &live).expect("orphans");
        assert_eq!(old, vec![base_of(&ws, "c2")]);
        assert_eq!(pinned, BTreeSet::from(["c1".to_owned()]));
        let lines = released_pins(&ws, &live, &pinned, &old).expect("released");
        assert!(lines.is_empty(), "{lines:?}");
        std::fs::remove_dir_all(&ws).expect("cleanup");
        std::fs::remove_dir_all(&store).expect("cleanup");
    }

    /// A disk store (/var/tmp; /tmp is tmpfs on some hosts) proves nothing about the upper it lacks: the pin stands.
    #[test]
    fn unprobed_store_pins_its_base() {
        let pid = std::process::id();
        let store = Path::new("/var/tmp").join(format!("xtask-lost-pin-{pid}-disk"));
        let _ = std::fs::remove_dir_all(&store);
        std::fs::create_dir_all(&store).expect("store");
        assert!(
            !probes_usable(&store),
            "premise: {} is not RAM-backed here",
            store.display()
        );
        let ws = lost_pin_ws("disk-pin", &store);
        let live = BTreeSet::from(["live".to_owned()]);
        let (_, old, pinned) = orphans(&ws, &live).expect("orphans");
        assert_eq!(old, vec![base_of(&ws, "c2")]);
        assert_eq!(pinned, BTreeSet::from(["c1".to_owned()]));
        std::fs::remove_dir_all(&ws).expect("cleanup");
        std::fs::remove_dir_all(&store).expect("cleanup");
    }

    #[test]
    fn a_fresh_checkout_links_its_build_dir_target() {
        let d = scratch("link-fresh");
        let root = d.join("wt/this");
        std::fs::create_dir_all(&root).expect("checkout");
        let want = d.join("pool/ws/this/target");
        let steps = link_steps(&root.join(TARGET), &want).expect("steps");
        assert_eq!(
            steps,
            vec![Step::Link {
                at: root.join(TARGET),
                to: want.clone(),
            }]
        );
        apply_steps(&steps).expect("apply");
        assert_eq!(
            entry(&root.join(TARGET)).expect("entry"),
            Entry::Link(want.clone())
        );
        assert!(
            link_steps(&root.join(TARGET), &want)
                .expect("again")
                .is_empty()
        );
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    #[test]
    fn an_own_real_target_is_moved_into_an_absent_build_dir_target() {
        let d = scratch("link-adopt");
        let root = d.join("wt/this");
        put(&root.join(TARGET).join("debug/build.txt"));
        let want = d.join("pool/ws/this/target");
        let steps = link_steps(&root.join(TARGET), &want).expect("steps");
        assert_eq!(
            steps[0],
            Step::Adopt {
                from: root.join(TARGET),
                to: want.clone(),
            }
        );
        apply_steps(&steps).expect("apply");
        assert!(want.join("debug/build.txt").is_file());
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// The build dir on another filesystem (the pool's own mount; here /dev/shm's tmpfs): the own target is removed, not renamed (EXDEV, os error 18).
    #[test]
    fn an_own_real_target_on_another_filesystem_is_discarded() {
        let d = scratch("link-xdev");
        let root = d.join("wt/this");
        put(&root.join(TARGET).join("own.txt"));
        let disk = PathBuf::from("/dev/shm").join(format!("xtask-out-xdev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&disk);
        std::fs::create_dir_all(&disk).expect("disk");
        let want = disk.join(TARGET);
        assert!(
            !same_filesystem(&root.join(TARGET), &want).expect("dev"),
            "fixture: /dev/shm shares the scratch filesystem, the case is not exercised"
        );
        let steps = link_steps(&root.join(TARGET), &want).expect("steps");
        assert_eq!(steps[0], Step::Discard(root.join(TARGET)));
        apply_steps(&steps).expect("apply");
        assert!(want.is_dir());
        std::fs::remove_dir_all(&disk).expect("cleanup disk");
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// The hook's boot target, the build dir made without a target: the bootstrap build moves in (same pool filesystem), the checkout keeps no dir.
    #[test]
    fn a_boot_target_is_moved_into_an_absent_build_dir_target() {
        let d = scratch("link-boot-adopt");
        let root = d.join("wt/this");
        let boot = d.join("pool/boot/this");
        put(&boot.join("debug/xtask"));
        std::fs::create_dir_all(&root).expect("checkout");
        std::os::unix::fs::symlink(&boot, root.join(TARGET)).expect("hook link");
        let want = d.join("pool/ws/this/target");
        let steps = link_steps(&root.join(TARGET), &want).expect("steps");
        assert_eq!(
            steps[0],
            Step::Adopt {
                from: boot.clone(),
                to: want.clone(),
            }
        );
        apply_steps(&steps).expect("apply");
        assert!(want.join("debug/xtask").is_file());
        assert!(!boot.exists());
        assert_eq!(entry(&root.join(TARGET)).expect("entry"), Entry::Link(want));
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// The build dir copied from a base has a target: the boot target goes, the link moves to the build dir's.
    #[test]
    fn a_boot_target_is_removed_when_the_build_dir_has_one() {
        let d = scratch("link-boot-remove");
        let root = d.join("wt/this");
        let boot = d.join("pool/boot/this");
        put(&boot.join("debug/xtask"));
        std::fs::create_dir_all(&root).expect("checkout");
        std::os::unix::fs::symlink(&boot, root.join(TARGET)).expect("hook link");
        let want = d.join("pool/ws/this/target");
        put(&want.join("kept.txt"));
        let steps = link_steps(&root.join(TARGET), &want).expect("steps");
        assert_eq!(steps[0], Step::Remove(boot.clone()));
        apply_steps(&steps).expect("apply");
        assert!(!boot.exists() && want.join("kept.txt").is_file());
        assert_eq!(entry(&root.join(TARGET)).expect("entry"), Entry::Link(want));
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// Another checkout's boot dir is not ours to move: only relinked.
    #[test]
    fn a_link_to_another_boot_dir_is_only_relinked() {
        let d = scratch("link-boot-other");
        let root = d.join("wt/this");
        let other = d.join("pool/boot/other");
        put(&other.join("x"));
        std::fs::create_dir_all(&root).expect("checkout");
        std::os::unix::fs::symlink(&other, root.join(TARGET)).expect("link");
        let want = d.join("pool/ws/this/target");
        let steps = link_steps(&root.join(TARGET), &want).expect("steps");
        assert_eq!(
            steps,
            vec![Step::Link {
                at: root.join(TARGET),
                to: want,
            }]
        );
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// The generated hook, run as git runs it on `git worktree add` (previous HEAD all zeros) in a fresh repo: `target` links to `<pool>/boot/<git dir name>`, which exists; a checkout switch (non-zero previous HEAD) does nothing.
    #[test]
    fn the_hook_links_a_new_checkouts_target_into_the_pool() {
        let d = scratch("hook-run");
        let repo = d.join("wt/new");
        std::fs::create_dir_all(&repo).expect("repo");
        git(Some(&repo), &["init", "-q"]).expect("git init");
        let hook = d.join("post-checkout");
        // write_exe, not write_hook: no write fd of this process may be open on the file the exec below runs
        write_exe(&hook, &hook_text(&d.join("pool")));
        let run = |prev: &str| {
            let st = Command::new(&hook)
                .args([prev, "1111111111111111111111111111111111111111", "1"])
                .current_dir(&repo)
                .status()
                .expect("run hook");
            assert!(st.success());
        };
        run("2222222222222222222222222222222222222222");
        assert_eq!(entry(&repo.join(TARGET)).expect("entry"), Entry::Absent);
        run("0000000000000000000000000000000000000000");
        let boot = d.join("pool").join(BOOT).join(".git");
        assert_eq!(
            entry(&repo.join(TARGET)).expect("entry"),
            Entry::Link(boot.clone())
        );
        assert!(boot.is_dir());
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// Ours is rewritten when its text changes and left alone when equal; a foreign hook is refused with the move-aside command.
    #[test]
    fn a_foreign_hook_is_refused_and_ours_is_kept_current() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("hook-write");
        let hook = d.join("hooks/post-checkout");
        assert!(
            write_hook(&hook, &hook_text(Path::new("/p1")))
                .expect("new")
                .is_some()
        );
        // no exec test runs write_hook's file now, so its mode bits and shebang are asserted here
        assert_eq!(
            std::fs::metadata(&hook).expect("stat").permissions().mode() & 0o777,
            0o755
        );
        assert!(
            std::fs::read_to_string(&hook)
                .expect("read")
                .starts_with("#!/bin/sh\n")
        );
        assert!(
            write_hook(&hook, &hook_text(Path::new("/p1")))
                .expect("same")
                .is_none()
        );
        assert!(
            write_hook(&hook, &hook_text(Path::new("/p2")))
                .expect("changed")
                .is_some()
        );
        std::fs::write(&hook, "#!/bin/sh\necho mine\n").expect("foreign");
        let err = write_hook(&hook, &hook_text(Path::new("/p2"))).expect_err("refused");
        assert!(format!("{err:#}").contains(".local"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(&hook).expect("kept"),
            "#!/bin/sh\necho mine\n"
        );
        std::fs::remove_dir_all(&d).expect("cleanup");
    }

    /// What the graph records of a checkout is equal in two checkouts, whatever tier their build dirs have: one's `target` resolves into its pool build dir, the other's (ram) to its boot dir. And each reads its own back.
    #[test]
    fn graph_paths_are_equal_in_every_checkout() {
        let ws = std::env::temp_dir().join(format!("xtask-out-fixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).expect("scratch");
        let ws = std::fs::canonicalize(&ws).expect("scratch");
        let recorded = |id: &str, target: &str| {
            let b = Bound {
                ws: ws.clone(),
                dir: ws.join("out/pool/ws").join(id),
                checkout: ws.join("wt").join(id),
            };
            let target = ws.join(target);
            for d in [&b.dir, &b.checkout, &target] {
                std::fs::create_dir_all(d).expect("dir");
            }
            std::os::unix::fs::symlink(&target, b.checkout.join("target")).expect("link");
            let source = b.checkout.join("crates/c/src/lib.rs");
            let shown = b.canonical(&source);
            assert_eq!(b.real(&shown), source);
            let gate = crate::native::licence_gate_command(
                &b.canonical(&b.checkout),
                &b.canonical(&target.join("debug/xtask")),
                &b.canonical(&b.dir),
            );
            (shown, gate)
        };
        let a = recorded("a", "out/pool/ws/a/target");
        let b = recorded("b", "out/pool/boot/b");
        assert_eq!(a, b);
        assert_eq!(a.0, ws.join("out/checkout/crates/c/src/lib.rs"));
        let w = ws.display();
        assert_eq!(
            a.1,
            format!(
                "cd '{w}/out/checkout' && '{w}/out/checkout/target/debug/xtask' licence-gate --out '{w}/out/build' --artifacts $out.rsp --report $out --depfile $out.d"
            )
        );
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// A ram dir's files open at its overlay's upper (the mount point is empty outside the namespace); a pool dir's, and paths outside the dir, stay as they are.
    #[test]
    fn host_paths_of_a_ram_dir_name_its_upper() {
        let dir = Path::new("/w/out/pool/ws/x");
        let log = Path::new("/w/out/pool/ws/x/run-apk/root/log");
        let ram = "\
1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 0:50 / /w/out/pool/ws/x rw - overlay overlay rw,lowerdir=/w/out/pool/base/c,upperdir=/zram/x/upper,workdir=/zram/x/work,userxattr
";
        assert_eq!(
            host_in(log, dir, ram),
            Path::new("/zram/x/upper/run-apk/root/log")
        );
        assert_eq!(host_in(Path::new("/tmp/y"), dir, ram), Path::new("/tmp/y"));
        let pool = "\
1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 8:64 / /w/out/pool rw - btrfs /dev/sde rw
";
        assert_eq!(host_in(log, dir, pool), log);
    }

    /// `out show --json` names the paths AGENTS.md documents (the literals), before anything is made and once the dirs exist, and makes nothing itself.
    #[test]
    fn show_json_paths_are_the_documented_ones() {
        let ws = scratch("show-json");
        let store = ws.join("store");
        let root = ws.join("wt/t");
        let copies = ws.join("src-wt/b");
        let json = || paths_json(&root, &ws, "t", Some(&copies), Some(&store)).expect("json");
        let text = |p: &Path| p.to_str().expect("utf-8").to_owned();
        let pool_run = ws.join("out/pool/run/t");
        let ram_run = store.join(".run/t");

        let v = json();
        assert_eq!(v["checkout"], text(&root));
        assert_eq!(v["build_dir"], text(&ws.join("out/pool/ws/t")));
        assert_eq!(v["boot_dir"], text(&ws.join("out/pool/boot/t")));
        assert_eq!(v["store_dir"], text(&store.join("t")));
        assert_eq!(v["task_copies"], text(&copies));
        assert_eq!(
            v["run_dirs"],
            serde_json::json!([text(&pool_run), text(&ram_run)])
        );
        assert!(v["run_dir"].is_null() && v["run_tier"].is_null() && v["build_tier"].is_null());
        assert!(!ws.join("out").exists() && !store.exists());

        std::fs::create_dir_all(ws.join("out/pool/ws/t")).expect("build dir");
        std::fs::create_dir_all(&ram_run).expect("ram run dir");
        std::fs::write(
            ram_run.join(".run"),
            format!("tier=ram\nworkspace={}\n", ws.display()),
        )
        .expect("record");
        let v = json();
        assert_eq!(v["build_tier"], "pool");
        assert_eq!(v["run_dir"], text(&ram_run));
        assert_eq!(v["run_tier"], "ram");

        // a ram build dir's record wins over the configured store
        std::fs::write(
            ws.join("out/pool/ws/t").join(crate::delta::RECORD),
            "base=abc\nstore=/other\n",
        )
        .expect("delta record");
        let v = json();
        assert_eq!(v["build_tier"], "ram");
        assert_eq!(v["store_dir"], "/other/t");

        let v = paths_json(&root, &ws, "t", None, None).expect("json");
        assert!(v["task_copies"].is_null() && v["run_dir"].is_null());
        assert_eq!(v["run_dirs"], serde_json::json!([text(&pool_run)]));
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    #[test]
    fn an_own_real_target_is_removed_when_the_build_dir_has_one() {
        let d = scratch("link-remove");
        let root = d.join("wt/this");
        let want = d.join("pool/ws/this/target");
        put(&want.join("kept.txt"));
        put(&root.join(TARGET).join("own.txt"));
        let steps = link_steps(&root.join(TARGET), &want).expect("steps");
        assert_eq!(steps[0], Step::Remove(root.join(TARGET)));
        apply_steps(&steps).expect("apply");
        assert!(want.join("kept.txt").is_file());
        assert_eq!(entry(&root.join(TARGET)).expect("entry"), Entry::Link(want));
        std::fs::remove_dir_all(&d).expect("cleanup");
    }
}
