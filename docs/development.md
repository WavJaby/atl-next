<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
# Developing ATL-next

How to build, test and change the code. Design rules, coding conventions and the definition of done live in [`AGENTS.md`](../AGENTS.md); licences, clean-room rules and how changes land live in [`CONTRIBUTING.md`](../CONTRIBUTING.md). Setting up a machine and running apps: [`install.md`](install.md).

`cargo xtask` is the only build and test driver. Every command is read-only or a dry run unless given `--execute` (or `--apply` for `remote`), and every command documents itself: `cargo xtask <command> --help`.

## Workspace layout

All checkouts, upstream sources and build output sit under one workspace directory on a Linux filesystem (not NTFS), written `<workspace>` here:

| Path | What |
|---|---|
| `<workspace>/repo/` | the main checkout of this repository |
| `<workspace>/wt/<task>/` | one git worktree per task branch |
| `<workspace>/src/<upstream>/` | AOSP and other upstreams at the pins in `sources.toml`, plus the patches in `patches/<upstream>/`; made by `cargo xtask fetch --execute` and shared by every checkout |
| `<workspace>/src-wt/<task>/<upstream>/` | task copies of upstreams a task branch patches (`cargo xtask patch --edit`) |
| `<workspace>/out/pool/ws/<id>/` | each checkout's build dir (`<id>` = `repo` or the worktree name), seen by every build at `<workspace>/out/build`; `cargo xtask out show` prints the real path. The checkout itself is seen at `<workspace>/out/checkout`: a path below it in a build log is the same file in your checkout |
| `<workspace>/out/pool/run/<id>/` | the checkout's run dir: each app run's fresh data root |
| `<workspace>/cache/` | compiler cache, downloads, test APKs |

A new build dir starts as a copy of the newest build published from `main` (`out/pool/base/<commit>`; a reflink copy on a copy-on-write filesystem), so a new worktree rebuilds only what its branch changed. The repository holds only our code, the tables (`*.toml`) and `patches/<upstream>/`; upstream sources and generated code are never committed.

## Build flow

```mermaid
flowchart LR
  deps["xtask deps --check<br/>deps.toml"] --> fetch["xtask fetch --execute<br/>AOSP + upstreams at sources.toml pins"]
  fetch --> src[("src/&lt;upstream&gt;<br/>pin + patches/ (git am)")]
  edit["xtask patch --edit<br/>task copy"] -->|"--export"| patches[("patches/&lt;upstream&gt;/")]
  patches --> fetch
  src --> native
  subgraph native["xtask native --host &lt;arch&gt;"]
    drift["drift test"] --> conv["bp2ninja (Go)<br/>Android.bp -> build.ninja"]
    prov["providers.toml<br/>crate / upstream / system"] --> ninja
    conv --> ninja["ninja -k 0<br/>native + Java (d8)"]
    ninja --> gates["provided gate, licence gate,<br/>table checks"]
    gates --> pkgs["workspace crates linking<br/>converter modules"]
  end
  native --> out[("build dir<br/>seen at out/build")]
  out --> check["xtask check<br/>fmt ... gates, cross-bionic<br/>= definition of done"]
  check --> land["xtask land --execute<br/>check branch, push, fetch + check main,<br/>publish base build"]
  out --> run["xtask run-apk / test"]
```

- `deps --check`: every host dependency row of `deps.toml` is installed at its required version. Read-only; it names each missing row.
- `fetch --execute`: shallow checkouts of AOSP and the other upstreams at the pins in `sources.toml`; an upstream with `patches/<upstream>/` ends on branch `atl-patches` = pin + those patches.
- `patch`: upstream code changes only in a task copy and reach the repository only as exported patch files (below).
- `native --host <arch>`: first the drift test (every checkout it builds from is exactly its pin + `patches/`), then our Blueprint converter (`tools/bp2ninja`, Go) turns AOSP's `Android.bp` files into `build.ninja`; `providers.toml` says which modules come from our crates, an upstream or the system. `ninja -k 0` builds native code and Java; failures are summarised per module. Gates over the result fail the run: the provided gate (provided libraries win symbol lookup) and the licence gate (every source linked into a device artifact has a licence `licenses.toml` allows).
- `check`: the definition of done, every step in order (next section).
- `land --execute`: checks the branch in its own worktree, pushes, moves `src/` to the new `main` and checks `main`, then publishes that build dir as the base new build dirs start from.
- `run-apk` / `test`: run apps and runtime gates on the build dir.

## Everyday commands

| Command | Does |
|---|---|
| `cargo xtask deps --check` | host dependencies present at their required versions |
| `cargo xtask fetch` | dry run (offline): what each upstream checkout needs; `--execute` clones and moves checkouts |
| `cargo xtask native --host x86_64 --for run-apk` | builds what `run-apk` needs; `--native-bridge arm64` adds the arm64 guest side for arm64-only apps; `--for all-gates` builds every gate's goals |
| `cargo xtask native --shell --host x86_64` | a shell inside the build namespace, e.g. to run `ninja` by hand (outside it ninja reads the unpatched tree) |
| `cargo xtask out show` | this checkout's build dir, run dir and the pool; `--run` prints only the run dir |
| `cargo xtask run-apk <row or path.apk> --host x86_64 --hold 600` | runs an app in a window for 600 s after it resumes (row = a `test-apks.toml` row) |
| `cargo xtask test <gate>` | one runtime gate; `cargo xtask test --help` lists them |
| `cargo xtask check --only fmt --only clippy --only test --only engine-packages` | the quick steps; run before every commit (`engine-packages` lints the QEMU engine's `qemu` / `engine-so` builds, which plain `clippy` never compiles, and runs QEMU's softfloat unit test) |
| `cargo xtask check` | every step: the definition of done |

`cargo fmt` reformats; `check` never changes files. `check` keeps going after a failure, so one run reports every problem, each step on its own verdict line. Its steps, in order (`cargo xtask check --help` describes each): `fmt`, `source-scan`, `tables`, `deps`, `keepset`, `launcher-closure`, `modules`, `bootstrap`, `drift`, `clippy`, `deny`, `test`, `converter`, `libcxx`, `runtimes`, `converter-packages`, `engine-packages`, `gates`, `cross-bionic`. Steps that read a build (`keepset`, `launcher-closure`, `converter-packages`, `engine-packages`, `gates`) say `skipped` without one.

## Tests

- Unit tests sit in their module under `#[cfg(test)]`, integration tests in `tests/`, golden files in `testdata/`. Expected values come from the spec or an independent calculation, never from calling the code under test (`AGENTS.md` Tests).
- `cargo xtask check --only test` runs the workspace's tests. Run them through `check` rather than plain `cargo test`: some crates read built artifacts, and `check` schedules test binaries by their measured memory demand.
- Runtime gates (`cargo xtask test <gate>`) need a build (`native --for <gate>`, or `--for all-gates`): they start real AOSP code, ART and `atld`. Gates with a window run on their own headless Wayland compositor (labwc), so they need no desktop and never touch yours. The `gates` step of `check` runs the quick, deterministic subset.
- Drive scripts: `run-apk --drive FILE` runs a script of input steps (taps, swipes, keys), waits and checkpoints against the app's window on the headless compositor; `cargo xtask run-apk --help` gives the grammar. Tracked scenarios, `xtask-harness/scenarios/<row>.drive`, each drive one `test-apks.toml` row; `cargo xtask test scenarios` runs them all, `run-apk <row> --scenario` one.

## Changing upstream code

Upstream sources in `src/` are never edited in place: `src/` holds only `main`'s pins and patches and is shared by every checkout. A change to AOSP, QEMU or another upstream is a patch file in `patches/<upstream>/`:

1. `cargo xtask patch --edit <upstream>` (e.g. `aosp/art`, `qemu`) makes a task copy `src-wt/<task>/<upstream>` on branch `atl-patches-<task>`. Every xtask command of this checkout then builds from the copy.
2. Commit in the copy. Every commit carries the trailers `Upstream-Status:` (Pending / Submitted / Backport / Denied / Inappropriate, with where or why) and `Patch-Reason:` (why the launcher, loader or environment cannot do it instead).
3. `cargo xtask patch --export <upstream>` writes the commits to `patches/<upstream>/` with the upstream's `LICENSE`; commit those in the repository. No build writes into the repository: export is always explicit.
4. `cargo xtask patch --done <upstream>` removes the copy once its work is exported; landing the branch does this too.

After a pin bump, `fetch --execute` re-applies `patches/` on the new pin; where a patch no longer applies: `cargo xtask patch --rebase <upstream>`, resolve, `--export`. `cargo xtask patch` without flags shows whether each checkout, its patch branch and `patches/` are in step. Rules on when a patch is acceptable: `AGENTS.md` sections "Upstream patches" and "AOSP's own code first".

## Cross builds

Hosts other than the build machine's arch (riscv64 today) are cross-built from their `arches.toml` row:

| Command | Does |
|---|---|
| `cargo xtask deps --fetch <sysroot> --execute` | downloads and unpacks a cross host's sysroot packages, without root; `deps --check --host <arch>` checks them |
| `cargo xtask cross --arch riscv64 -- <cargo args>` | cargo for that arch (target, ISA flags, linker, sysroot); dry run without `--execute` |
| `cargo xtask native --host riscv64` | the AOSP build for that host |
| `cargo xtask isa-gate --arch riscv64` | static gate over the outputs: ISA extensions and GLIBC symbol versions within the row's limits, every `DT_NEEDED` resolved |
| `cargo xtask remote <push\|test\|run-apk\|prune\|install\|update\|uninstall\|status\|play> --host <alias>` | runs built outputs on a target machine over ssh (`<alias>` from your ssh config) or in `local:<dir>`; read-only or dry run unless `--apply` (`prune`, `uninstall`: `--execute`). One command at a time per host: a command that changes or loads it takes `<workspace>/out/<host>.lock` itself and names the holder it waits for. Do not wrap it in `flock`; a plain `ssh` to the host does take that file with `flock` |

## Google Play on a test host

`cargo xtask remote play` runs Play Store from the host's install slot on a data root of its own (`<project dir>/data/atl-gapps`), shown over VNC. Google's apps are licensed by Google, not by ATL; you download the package, accept the terms and sign in yourself. Each host has its own root: nothing is copied between machines. `cargo xtask remote status --host <alias>` prints the root's state and the next commands.

Once per host:

1. Build and install, with the arm64 engine (MindTheGapps has no Android 16 package for riscv64 or x86_64, so the arm64 one runs under the engine). `<row>` is `riscv64`, or `riscv64-gc` for a target without Zba/Zbb (the refusal names what is missing):
   `cargo xtask native --host <row> --for dist`, `cargo xtask native --host <row> --native-bridge arm64 --for dist`, then `cargo xtask remote install --host <alias> --with engine-arm64 --apply` (`update` when the slot already holds a tree).
2. Download an Android 16 arm64 GApps package (MindTheGapps, https://github.com/MindTheGapps) and copy it to the project dir: `scp <package.zip> <alias>:atl-next/`.
3. In a terminal: `cargo xtask remote play --host <alias> --apply`. The guided setup asks you to type the consent phrase, then the package path (`atl-next/<package.zip>`). Play Store starts after the import.
4. In a second terminal run the `ssh -N -L ...` line it printed, and connect a VNC client to the `localhost:<port>` it names.
5. Register the device: read the GSF android_id on the host with the `sqlite3` command the setup printed, enter it at https://g.co/AndroidDeviceRegistration, wait 10-20 minutes, close Play and start it again, then sign in.

Landlock: `remote play` passes `--landlock required|when-available` to `atl run` (default `required`). It asks the target's kernel (the `landlock_create_ruleset` syscall, else the LSM list in `/sys/kernel/security/lsm`), `remote status` prints the answer, and a target without Landlock refuses `required` with a hint naming `--landlock when-available` (the sandboxes then run without the file-access layer; namespaces and seccomp stay on).

Every later start: `cargo xtask remote play --host <alias> --apply`, then the tunnel and the VNC client. It ends when you close the Play window or press Ctrl-C; `--hold <seconds>` ends it after a time. The logs stay on the host (`atl-next/run/play/atl.log`): they can name your account, so nothing copies them back.
