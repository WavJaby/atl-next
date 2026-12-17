// SPDX-License-Identifier: AGPL-3.0-or-later
//! The command line: subcommands, their dispatch and verdict names.

use std::collections::BTreeSet;
use std::process::ExitCode;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};

use crate::*;

/// Single build/check driver of the ATL-next repo. Read-only or dry-run by default.
#[derive(Parser)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Definition of done: every step must pass before a change is handed back or merged.
    ///
    /// Runs every step in order and keeps going after a failure, so one run reports every problem.
    /// Read-only: nothing is reformatted or fixed (`cargo fmt` itself does that).
    Check(check::Args),
    /// Host dependencies from deps.toml.
    ///
    /// Distro rows: package installed (dpkg-query / pacman), `min` met (pkg-config for libraries,
    /// package version otherwise). Cargo rows: exact version in `cargo install --list`. Read-only.
    /// Sysroot rows (`sysroot_debs`): `--fetch NAME` downloads and unpacks them without root; dry run without `--execute`.
    Deps(deps::Args),
    /// Runs cargo for another arch of arches.toml (riscv64 today): target, ISA flags, link driver and sysroot from its rows.
    ///
    /// Dry run by default: prints the environment and the cargo command. `--execute` runs it. The sysroot must be fetched first (`deps --fetch`).
    Cross(cross::Args),
    /// Static gate over a cross host's ELF outputs: each riscv64 ELF's Tag_RISCV_arch within the row's isa and its GLIBC needs within glibc_floor; each product ELF RISC-V and each build ELF the build machine's; each product DT_NEEDED resolved (isa_gate.rs).
    IsaGate(isa_gate::Args),
    /// Upstream checkouts under <workspace>/src at the pins in sources.toml. `--test-apks` fetches the test APKs of test-apks.toml instead.
    ///
    /// Dry run by default (offline): shows what each checkout needs. The AOSP manifest (pinned in
    /// sources.toml) is fetched first: it maps tree paths to repositories and holds the tree's link/copy
    /// files; the other checkouts then run in parallel. Checkouts are shallow (the pinned tag only);
    /// `git fetch --unshallow` inside one before bisecting.
    /// An upstream with patches/<upstream>/ ends on branch atl-patches = pin + those patches; commits on atl-patches that patches/ lacks are never dropped (fetch refuses and names the command to run), nor is a checkout with uncommitted changes moved.
    /// src/ holds origin/main's pins and patches: a shared checkout is changed only where this repo checkout's pin and patches/<upstream>/ equal origin/main's; elsewhere fetch refuses, and a task's own go to its task copy (`xtask patch --edit`), which fetch settles instead.
    Fetch(fetch::Args),
    /// Which AOSP project defines a module, from an index of every manifest project's `Android.bp`.
    ///
    /// `--index` fetches only the `Android.bp` files of every project in the pinned manifest (shallow,
    /// blobless, sparse; under <workspace>/cache/aosp-bp/<tag>, kept between runs) and rebuilds the
    /// index; `--which` reads it. Names come from each module's literal `name:` only: a name built
    /// from variables is not indexed.
    Aosp(aosp::Args),
    /// The `[aosp.sparse]` keep-sets derived from the build graphs: each project's reads, the minimal dir cover, and rows checked against them (`--check`) or written (`--write --project`).
    ///
    /// Reads come from every out dir's build.ninja, deps log and graph.json, the Android.bp of the modules they name, `cts.toml` rows and `arches.toml` host rows. Read-only unless `--write`; a checkout changes only through `xtask fetch --recreate`.
    Keepset(keepset::Args),
    /// AOSP native modules built for this Linux host by our Blueprint converter (tools/bp2ninja).
    ///
    /// Runtime libraries come from each module's android source set compiled for glibc, build tools
    /// (aidl) from their host source set; bionic itself is replaced by the system C library. Output in
    /// this checkout's build dir (`xtask out`); failures are summarised per module (`ninja -k 0`) against the goals: which failed modules each goal reaches, those with no failed dependency first (most modules waiting on them first), each with its cause (compiler `error:` lines, a link's undefined symbols).
    /// Gates over what was built, each failing the run: the provided gate (provided libraries win symbol lookup) and the licence gate (every source and header linked into a device artifact has a licence licenses.toml allows in the runtime).
    /// Preflight: every AOSP checkout and every upstream built for providers.toml must be its pin + patches/ (the drift test), since the build compiles checkouts as they are and never writes patches/.
    /// Task copies (`xtask patch --edit`) replace their src/ checkout. With AOSP ones, `native` and `check` re-execute inside a mount namespace (util-linux `unshare`, tree.rs `Stage`) where each is bind-mounted over src/aosp/<project>, so the tree path is always src/aosp; the build dir's `built-from` record names each bound copy and its state.
    /// Risk: `ninja` run by hand outside the namespace reads the unpatched src/aosp; `native --shell <goal> --host <h>` opens $SHELL inside it.
    Native(native::Args),
    /// The key set product APKs are signed with (keys.rs): per Soong certificate role (`platform`, `testkey`) `<role>.x509.pem` + `<role>.pk8`.
    ///
    /// Default dir: the workspace's dev set <workspace>/keys, shared by every build dir; `native` signs with it unless given `--keys`. Never AOSP's published keys, never committed.
    /// Dry run by default: lists the roles present and missing. `--execute` makes the missing ones with openssl as AOSP's make_key does.
    Keys(keys::Args),
    /// Gate waits' `need` inputs: per row and wait, over its newest quiet passes (one per check run) in the resource ledger (`<workspace>/out/pool/resource-ledger.tsv`, gate_need.rs): samples, passes, the largest took, the need the harness derives (that took once 20 passes hold it) or `unset`, and the largest took / bound (bounds from the checkout's `gate-waits.tsv`). Then each row's reruns in the newest check runs (`gate-ledger.tsv`).
    ///
    /// Read-only.
    GateNeed,
    /// The pinned QEMU's user-mode executable for a guest arch (`qemu-<target>`), built with no patch.
    ///
    /// Dry run unless `--execute`: then QEMU's own `configure` and ninja build `qemu-<target>` into `<out>/qemu/<target>-linux-user`, and its `--version` must name the sources.toml pin.
    Qemu(qemu::Args),
    /// Build dirs: the out dir each checkout builds into by default (`show`, `prune`).
    ///
    /// One per checkout, <workspace>/out/pool/ws/<id> (`repo` = the main checkout, else the worktree name), made by the first build command from main's newest published build (`base/<commit>`, a reflink copy where the filesystem has them, else a full copy). `native`, `check` and `test` build into it without `--out` / `--java-out`, seen at <workspace>/out/build. The checkout's `target/` links to the dir's `target/`, so its cargo builds go there too.
    Out {
        #[command(subcommand)]
        out: out::Out,
    },
    /// Our commits on upstream checkouts: patch branch -> patches/<upstream>/*.patch.
    ///
    /// Without flags: per upstream, whether checkout, branch and patches/ are in step (read-only; `xtask check` step `drift` and `xtask native` run the same test). Untracked files count, except those xtask puts there (manifest link/copy files, prune markers).
    /// `xtask fetch --execute` applies patches/. Develop on a task branch: `--edit <upstream>` makes the task copy src-wt/<task>/<upstream> on atl-patches-<task>; commit there, every commit with `Upstream-Status:` and `Patch-Reason:` trailers, then `--export`; `--done` removes the copy (`--task <branch>` from main).
    /// After a pin bump `xtask fetch --execute` re-applies patches/ on the new pin; where they no longer apply: `--rebase`, resolve, `--export`.
    Patch(patch::Args),
    /// Lands a task branch on origin/main, after the branch's own patches pass the full check.
    ///
    /// Dry run by default: prints the steps after a read-only preflight (the branch is a fast-forward of origin/main; the main checkout is on origin/main, clean and in step; the branch's worktree is clean; every commit carries a Signed-off-by matching its author).
    /// `--execute` runs them: task copies for the upstreams whose patches/ or pin differ from origin/main's, `cargo xtask check` in the branch's worktree, push, `fetch --execute` in the main checkout, `cargo xtask check` there, then removal of the copies, the checkout's target, worktree and branch.
    /// Nothing is pushed unless the branch's check passes. `--execute` fetches origin first; a dry run judges origin/main as last fetched.
    Land(land::Args),
    /// Licence of every source file in a fetched upstream checkout (read-only).
    ///
    /// Per file: a `paths` entry of the upstream in licenses.toml (longest prefix), else its SPDX tag,
    /// else its notice read by fixed phrase rules, else the upstream's `unlabelled` licence when the
    /// file has no notice at all. An unrecognised notice is reported, never guessed. The licence
    /// gate applies the same resolution to what a build links.
    Licence(notice::Args),
    /// The licence gate as build.ninja's edge over the device link outputs (licence_gate.rs): ninja runs it, `native` reads its report.
    #[command(hide = true)]
    LicenceGate(licence_gate::EdgeArgs),
    /// Churn of the AOSP code the Rust system services mirror (services.toml) between two AOSP revisions: what a tag bump must be reviewed against.
    ///
    /// Per service, most churn first; per entry lines added + deleted, of the whole file or of the named declaration's body (overloads together), GONE when it vanished. Read-only.
    /// The src/aosp checkouts are shallow (pinned tag only): fetch the other tag there blobless, or pass `--repo <project>=<git dir>` holding both; a missing revision fails with the command it needs.
    UpgradeDiff(service_mirrors::Args),
    /// Cargo's target runner while check step `test` lists the test binaries (test_run.rs).
    #[command(hide = true)]
    RecordTest(test_run::RecordArgs),
    /// Writes the install tree `<out>/dist/<host>/` and its `install.manifest` (xtask-harness; `dist --help` for its options).
    #[command(disable_help_flag = true)]
    Dist(Passthrough),
    /// Runs a test APK row (test-apks.toml), or an APK file given by path, under atld the way an app is (xtask-harness; `run-apk --help` for its options).
    #[command(disable_help_flag = true)]
    RunApk(Passthrough),
    /// Runs WSL-built outputs on a Linux desktop over ssh (xtask-harness; `remote --help` for its commands).
    #[command(disable_help_flag = true)]
    Remote(Passthrough),
    /// Runtime tests over build outputs (xtask-harness; `test --help` lists them). Not `cargo test`: they need built AOSP artifacts and ART.
    #[command(disable_help_flag = true)]
    Test(Passthrough),
    /// Sends one command to an interactive run-apk session (`run-apk --interactive DIR`, local or remote) and prints its answer (`session --help`: the grammar and the coordinate unit).
    #[command(long_about = crate::session::GRAMMAR)]
    Session {
        /// The session's dir, as given to `--interactive`.
        dir: std::path::PathBuf,
        /// The command's words, e.g. `tap 120 300`, `swipe 500 1500 500 500 400`, `key back`, `shot`, `quit`.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

/// A harness command's arguments, passed through unparsed: the harness owns their syntax, help and verdict line.
#[derive(clap::Args)]
struct Passthrough {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<std::ffi::OsString>,
}

/// Where a command runs, from what it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    /// The build namespace (tree.rs; a ram dir's overlay mounted first, delta.rs): it reads or writes the build dir at `out/build` or the AOSP tree as the build sees it. `shell` = `native --shell`'s $SHELL inside.
    Build { shell: bool },
    /// The host's view: it reads neither, or it changes what the namespace binds (a bind would redirect its writes), or it orchestrates checkouts that enter their own.
    Outside,
    /// cargo's test runner: a test binary's cwd and environment, nothing of this command line.
    Runner,
}

/// The per-command table: where each subcommand runs and why (what it reads). Exhaustive: a new subcommand does not compile without its row; the harness's commands (`test`, `run-apk`, `remote`) are one row each, every gate reading its build dir.
fn namespace(command: &Command) -> (Namespace, &'static str) {
    use Namespace::*;
    const B: Namespace = Build { shell: false };
    match command {
        Command::Check(_) => (B, "builds into and gates the build dir"),
        Command::Native(a) => (
            Build { shell: a.shell },
            "builds the bound AOSP tree into the build dir",
        ),
        Command::Cross(_) => (
            B,
            "cargo into the build dir's target, libc++ from the build dir (out::libcxx_dir)",
        ),
        Command::Qemu(_) => (B, "builds into the build dir (native::host_out)"),
        Command::IsaGate(_) => (B, "reads the build dir's ELF outputs (out::out_dir)"),
        Command::Keepset(_) => (B, "reads the build dirs' build.ninja and deps logs"),
        Command::Deps(_) => (B, "reads src/aosp as the build sees it (deps.rs tree rows)"),
        Command::LicenceGate(_) => (
            B,
            "a ninja edge of the build: runs inside, judges the build dir's link outputs",
        ),
        Command::Test(_) | Command::Dist(_) | Command::RunApk(_) | Command::Remote(_) => (
            B,
            "harness gates read their build dir (build_state::gate_out)",
        ),
        Command::Session { .. } => (
            Outside,
            "a client of the session's socket in the dir it names; a running session's namespace holds the checkout's mount lock",
        ),
        Command::Keys(_) => (Outside, "the workspace's key dir only"),
        Command::GateNeed => (
            Outside,
            "the pool's resource ledger and the checkout's tables only",
        ),
        Command::Licence(_) => (
            Outside,
            "upstream checkouts at their real dirs (Layout::locate)",
        ),
        Command::UpgradeDiff(_) => (
            Outside,
            "git objects of src/aosp checkouts at named revisions",
        ),
        Command::Aosp(_) => (Outside, "the manifest index cache and the git store"),
        Command::Fetch(_) => (
            Outside,
            "writes src/: a bind would redirect the write into a task copy",
        ),
        Command::Patch(_) => (
            Outside,
            "writes src/ and src-wt/: a bind would redirect the write",
        ),
        Command::Out { .. } => (
            Outside,
            "copies and deletes build dirs; a ram dir's prune enters delta's namespace itself",
        ),
        Command::Land(_) => (
            Outside,
            "orchestrates other checkouts; its children enter their own",
        ),
        Command::RecordTest(_) => (Runner, "runs before any namespace decision"),
    }
}

/// Parses the command line and runs the subcommand; the binary's whole `main`.
pub fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    // check's CPU is its scope's (timing.rs CpuMeter): the outermost process enters the scope before any re-exec, so the namespaced run is in it too
    if std::env::var_os(tree::ENV).is_none() && matches!(cli.command, Command::Check(_)) {
        crate::timing::enter_check_scope();
    }
    // as cargo's runner: cwd and environment are a test binary's, nothing else of this command line applies
    if let Command::RecordTest(args) = &cli.command {
        return test_run::record(args).map(|()| ExitCode::SUCCESS);
    }
    let root = checkout_root()?;
    // every command: the next `git worktree add` then links target/ into the pool before cargo's first build there
    if std::env::var_os(tree::ENV).is_none()
        && let Some(line) = crate::out::install_hook(&root)?
    {
        println!("{line}");
    }
    let name = verdict_name(&cli.command);
    if let Namespace::Build { shell } = namespace(&cli.command).0 {
        // before the bind: the refresh replaces the dir the namespace would bind; inside the namespace (the re-exec) the dir is bound and stays
        if matches!(cli.command, Command::Native(_))
            && tree::bound(crate::out::CANONICAL).is_none()
            && crate::delta::stage().is_none()
            && let Some(line) = crate::out::refresh(&root)?
        {
            println!("{line}");
        }
        // the dir's delta tier (delta.rs): a ram dir runs the rest of the command inside its mounted namespace; the outer process only settles `target/`
        let outer = std::env::var_os(tree::ENV).is_none() && crate::delta::stage().is_none();
        // a native --host build of a cross host grows its dir `upper/<host>` (delta::own_bytes), whatever its class (Native over a part, Cross from zero); `cross` writes target/<triple> instead: no host dir
        let (class, cross_host) = match &cli.command {
            _ if !outer => (crate::delta::Class::Small, None),
            Command::Check(_) => (crate::delta::Class::Check, None),
            Command::Native(a) => {
                let (class, cross) = crate::delta::class_for_native(&root, &a.host)?;
                (class, cross.then_some(a.host.as_str()))
            }
            Command::Cross(_) => (crate::delta::Class::Cross, None),
            _ => (crate::delta::Class::Small, None),
        };
        // until settle_target links `target/` (at the end), cargo builds go to the build dir's target, never the checkout's real one
        let mut env = Vec::new();
        if outer && let Some(target) = crate::out::pending_target(&root)? {
            env.push(("CARGO_TARGET_DIR", target.into_os_string()));
        }
        // ram tier: one stage mounts the overlay, then the binds (delta.rs); pool tier: the binds only (tree::enter). The outer process settles `target/`: the re-exec inside skips it (tree::ENV); without this a checkout that only builds never gets its link
        let entered = match crate::delta::enter(&root, Some(class), cross_host, Some(&env))? {
            Some(code) => Some(code),
            None => tree::enter(&root, &env)?,
        };
        if let Some(code) = entered {
            if let Err(e) = crate::out::settle_target(&root) {
                eprintln!("out: target: {e:#}");
            }
            return Ok(code);
        }
        // inside, binds verified
        let overlays = tree::binds_of(&root)?;
        // what the build scripts' resolution reads (atl-layout resolution_input), written into the bound dir before any build in it
        if let Some(build) = overlays.iter().find(|o| o.project == crate::out::CANONICAL) {
            atl_layout::Layout::of(&root)?.write_resolution_stamp(&build.copy)?;
        }
        // `native --shell`: $SHELL inside, with the compiler-cache variables of its own source view, as each ninja run gets
        if let Command::Native(a) = &cli.command
            && shell
        {
            let env = native::shell_env(a, &root, &tree::describe(&tree::overlays_of(&root)?))?;
            let status = std::process::Command::new(
                std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()),
            )
            .envs(env)
            .status()?;
            return Ok(tree::exit_code(status));
        }
    }
    // commands whose cargo builds write the checkout's target dir: their stale incremental sessions go when they end (out::after_build)
    let builds_trees = matches!(
        cli.command,
        Command::Native(_)
            | Command::Check(_)
            | Command::Cross(_)
            | Command::Test(_)
            | Command::Dist(_)
            | Command::RunApk(_)
            | Command::Remote(_)
    );
    let result = match cli.command {
        Command::Check(args) => check::run(&root, &args),
        Command::Deps(args) => deps::run(&root, &args),
        Command::Cross(args) => cross::run(&root, &args),
        Command::IsaGate(args) => isa_gate::run(&root, &args),
        Command::Fetch(args) => fetch::run(&root, &args),
        Command::Aosp(args) => aosp::run(&root, &args),
        Command::Keepset(args) => keepset::run(&root, &args),
        Command::Native(args) => native::run(&root, &args),
        Command::Keys(args) => keys::run(&root, &args),
        Command::GateNeed => gate_need::run(&root),
        Command::Qemu(args) => qemu::run(&root, &args),
        Command::Out { out } => out::run(&root, &out),
        Command::Patch(args) => patch::run(&root, &args),
        Command::Land(args) => land::run(&root, &args),
        Command::Licence(args) => notice::run(&root, &args),
        Command::LicenceGate(args) => licence_gate::run_edge(&root, &args),
        Command::UpgradeDiff(args) => {
            let layout = atl_layout::Layout::of(&root)?;
            service_mirrors::upgrade_diff(&root, &args, &|project| {
                layout
                    .locate(&std::path::Path::new("aosp").join(project))
                    .dir
            })?;
            Ok(ExitCode::SUCCESS)
        }
        Command::RecordTest(_) => unreachable!("main handles record-test first"),
        Command::Dist(p) => harness::pass_through(&root, "dist", &p.args),
        Command::RunApk(p) => harness::pass_through(&root, "run-apk", &p.args),
        Command::Remote(p) => harness::pass_through(&root, "remote", &p.args),
        Command::Test(p) => harness::pass_through(&root, "test", &p.args),
        Command::Session { dir, command } => crate::session::send(&dir, &command),
    };
    let result = if builds_trees {
        out::after_build(&root, result)
    } else {
        result
    };
    // after the command, never before: the binary may run from the real `target/` this replaces (out::settle_target)
    let result = match (result, out::settle_target(&root)) {
        (result, Ok(())) => result,
        (Ok(_), Err(e)) => Err(e),
        (Err(e), Err(settle)) => {
            eprintln!("out: target: {settle:#}");
            Err(e)
        }
    };
    // a run that ends in an error (`?`, bail!) still ends with its verdict line; main prints the error after it
    if let (Err(e), Some(name)) = (&result, name) {
        println!("{}", verdict::error(name, e));
    }
    result
}

/// The verdict-line name of a command whose failures end in a verdict line; None for the others.
fn verdict_name(command: &Command) -> Option<&'static str> {
    Some(match command {
        Command::Native(_) => "native",
        Command::Qemu(_) => "qemu",
        Command::Check(_) => "check",
        Command::Land(_) => "land",
        _ => return None,
    })
}

/// Subcommand names, the targets of `xtask:<name>` references in deps.toml.
pub fn subcommands() -> BTreeSet<String> {
    Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_owned())
        .collect()
}

/// The [`namespace`] row of the command line `argv` (program name first): the harness checks its own commands against the table.
pub fn namespace_of<I, T>(argv: I) -> Result<Namespace>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Ok(namespace(&Cli::try_parse_from(argv)?.command).0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every subcommand's row, written from what each reads (not from `namespace`): the build dir or the bound tree -> Build; neither, or writes a bind would redirect -> Outside.
    /// A subcommand missing here fails: its row needs a decision.
    #[test]
    fn every_subcommand_has_its_namespace() {
        let b = Namespace::Build { shell: false };
        let o = Namespace::Outside;
        let rows: &[(&[&str], Namespace)] = &[
            (&["check"], b),
            (&["deps", "--check"], b),
            (&["cross", "--arch", "a", "--", "build"], b),
            (&["isa-gate", "--arch", "a"], b),
            (&["fetch"], o),
            (&["aosp"], o),
            (&["keepset"], b),
            (&["native", "--host", "h", "g"], b),
            (
                &["native", "--host", "h", "--shell"],
                Namespace::Build { shell: true },
            ),
            (&["keys"], o),
            (&["gate-need"], o),
            (&["qemu"], b),
            (&["out", "show"], o),
            (&["patch"], o),
            (&["land", "b"], o),
            (&["licence", "u"], o),
            (
                &[
                    "licence-gate",
                    "--out",
                    "o",
                    "--artifacts",
                    "a",
                    "--report",
                    "r",
                    "--depfile",
                    "d",
                ],
                b,
            ),
            (&["upgrade-diff", "a", "b"], o),
            (&["record-test", "d", "x"], Namespace::Runner),
            (&["dist", "--host", "h"], b),
            (&["run-apk", "x"], b),
            (&["remote", "x"], b),
            (&["test", "x"], b),
            (&["session", "d", "shot"], o),
        ];
        let mut seen = BTreeSet::new();
        let mut wrong = Vec::new();
        for (args, want) in rows {
            let argv = std::iter::once("xtask").chain(args.iter().copied());
            match namespace_of(argv) {
                Ok(got) if got == *want => {}
                Ok(got) => wrong.push(format!("{args:?}: {got:?}, want {want:?}")),
                Err(e) => wrong.push(format!("{args:?}: {e}")),
            }
            seen.insert(args[0].to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert_eq!(seen, subcommands());
    }
}
