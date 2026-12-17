<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
# Contributing to ATL-next

Pull requests are welcome. This page says what a contribution must carry and how it lands. Building and testing: [docs/development.md](docs/development.md). Design rules, coding conventions and the definition of done: [AGENTS.md](AGENTS.md).

## Before you start

- One topic per pull request. For a larger change (a new system service, a new seam between layers, a new upstream patch), open an issue first with the design; it is judged against [AGENTS.md](AGENTS.md) sections Design and "AOSP's own code first".
- A report about a specific app: open an issue with the host (distribution, desktop, GPU), the exact command, the app's name and version, and the log lines around the failure.
- Machine setup and the first build: [docs/install.md](docs/install.md). There is no binary package; everything here assumes a build from source.

## Clean-room rule

ATL-next is a clean-room rewrite; the full rule is [AGENTS.md](AGENTS.md), section Clean-room.

- Code from ATL (Android Translation Layer), bionic_translation and art_standalone is never copied, and is never open while you write the component it covers. Reading it to learn how a behaviour works is allowed: write your own design note from it, then implement only from that note (the note is not committed).
- A behaviour counts as settled only once confirmed against AOSP source, Android documentation, CTS, or a measurement on a real Android device. ATL's behaviour is a hypothesis, never ground truth.
- The pull request description names the source that settled each behaviour it implements: AOSP file and function, documentation page, CTS test, or the device and Android version you measured on.

## Licence of contributions

Your sign-off (next section) certifies that you may submit the change under the licence named in each file it touches.

- New files are AGPL-3.0-or-later and carry an SPDX header in the file's comment syntax, e.g. `// SPDX-License-Identifier: AGPL-3.0-or-later` or `<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->`.
- A file translated from AOSP source stays Apache-2.0 (`SPDX-License-Identifier: Apache-2.0`) and names the AOSP file it comes from; its crate's `license` is `AGPL-3.0-or-later AND Apache-2.0`.
- Changes to AOSP, QEMU or another upstream are patch files under `patches/<upstream>/`, made with `cargo xtask patch --edit` and `--export` ([docs/development.md](docs/development.md#changing-upstream-code)). A patch carries the licence of the file it patches and the trailers `Upstream-Status:` and `Patch-Reason:`. Upstream sources, imported AOSP Java and generated code are never committed.
- New dependencies must pass the licence rules in [AGENTS.md](AGENTS.md), section Licence (`licenses.toml`, cargo-deny).

## Sign-off (DCO)

Every commit carries a `Signed-off-by:` line whose name and email match the commit's author. It certifies the [Developer Certificate of Origin 1.1](https://developercertificate.org/) for that commit.

```sh
git commit -s                              # adds the line
git commit --amend -s --no-edit            # last commit, forgotten
git rebase --signoff origin/main           # every commit of the branch
```

A pull request with an unsigned commit is not landed.

## Commits

- Conventional Commits: `type(scope): subject`, e.g. `fix(atld): keep the window size after rotation`. The pull request title is written the same way: it becomes the commit on `main`.
- Rebase onto the current `main`; no merge commits.
- Formatting and lints: [AGENTS.md](AGENTS.md), sections Format, Lints and Tests (expected test values come from the spec or an independent calculation, never from the code under test).

## Checks

Set up and fetch the sources as in [docs/install.md](docs/install.md), then before every push:

```sh
cargo xtask check --only fmt --only clippy --only test
```

`cargo xtask check` without `--only` is the definition of done; steps that read a build say `skipped` until `cargo xtask native` has built one. A change to native code, the converter, a table or a patch should pass the full `check` after a build. The pull request lists the steps you ran with their verdict lines; the maintainer runs the full `check` before landing either way.

## Do not send

- APKs or other app binaries. Test apps are pinned download rows in `test-apks.toml`.
- Logs, screenshots or traces that show your home path, user name, accounts or other people's data: trim them first.
- Anything taken from a device or account that is not yours, and any credential.

## How a pull request lands

There is no CI. The maintainer:

1. Reads the full diff, including `build.rs` files, `xtask`, tests, and the tables that name download URLs (`sources.toml`, `test-apks.toml`, `deps.toml`).
2. Builds and runs it first in a disposable virtual machine, never first on the maintainer's own machine.
3. Squashes it into one commit authored by you: the pull request title as subject, every author's `Signed-off-by:` kept, then the maintainer's own added (DCO clause (c): the maintainer passes your change on).
4. Lands it with `cargo xtask land`, which rebases onto `main`, runs the full `check` in its own worktree and pushes.
5. Closes the pull request with a comment naming the commit on `main`: the landed commit is new, so GitHub does not mark the pull request merged.

Review changes go on your branch as new commits or a force-push; both are fine, since the result is squashed.
