<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
# Running apps (from source; no package yet)

ATL-next has no package yet. You build from source, then run apps with the developer harness, `cargo xtask run-apk`, or from an install tree with the `atl` command ([below](#the-atl-command)). This guide covers both and lists, at the end, what a normal install would need that does not exist yet.

> Not yet: a package (`.deb`, Arch, Flatpak) or any install without building from source.

## Supported hosts

- x86_64 Linux desktop on a Wayland session. X11-only sessions are not supported: the app window needs a Wayland compositor socket.
- Tested distributions: Debian 13 (build and run) and Arch Linux (run).
- WSL2 on Windows runs apps; some fast paths need extra setup (see [WSL2](#wsl2)).
- riscv64 and arm64 hosts: cross builds exist for development; this guide does not cover them.

## Requirements

- Rust through [rustup](https://rustup.rs) (the repo's `rust-toolchain` file picks the version).
- Build packages: run `cargo xtask deps --check` in the clone. It names every missing package from `deps.toml`, the one list of dependencies; there is no separate list here to go stale.
- Disk: about 25 GB for the upstream sources (AOSP and other pinned projects), about 10 GB of download cache, and 35 GB or more for the build directory. Plan for 80 GB free.
- Memory: the build peaked at about 7.3 GB.
- Time: a fresh build directory with a warm compiler cache took about 19 minutes on a desktop workstation. A first build on a new machine, with an empty cache, takes longer; it has not been timed.

## Build

```sh
git clone https://github.com/WavJaby/atl-next.git
cd atl-next
cargo xtask deps --check
cargo xtask fetch --execute
cargo xtask native --host x86_64 --for run-apk
```

- `deps --check`: lists missing build packages; install them with your package manager, then run it again until it passes.
- `fetch --execute`: downloads AOSP and the other upstream projects at their pinned versions and applies the patches in `patches/`. Without `--execute` it only prints what it would do.
- `native --host x86_64 --for run-apk`: builds what `run-apk` needs. `cargo xtask out show` prints where the build directory is.
- Apps that ship only arm64 native code (most Play games): add `--native-bridge arm64`. They run through an in-process QEMU engine.

## Run an app

```sh
cargo xtask run-apk path/to/app.apk --host x86_64 --hold 600
```

- The argument is an APK file path, or a row name of `test-apks.toml` (a pinned APK the harness downloads and checks).
- `--hold <seconds>`: how long the run may last. The run ends earlier when you close the app's window.

> **Your app data is deleted between runs by default.** Every run installs the app into a fresh, empty data root. To keep progress across launches, add `--user-data`: the run uses your own data root (`$XDG_DATA_HOME/atl`, else `~/.local/share/atl`), as an installed release would.
> GPU shaders the driver compiled for an app stay in `$XDG_CACHE_HOME/atl` (else `~/.cache/atl`) with that data root, and inside the data root with any other; deleting them only makes the next start slower.

> Not yet: split APKs given as files. A path names one APK; apps delivered as a base plus splits run only through a `test-apks.toml` row that lists every split.

Desktop adaptations (`--mouse-touch false` and the like give exact Android behaviour):

| Switch | Default | Effect |
|---|---|---|
| `--mouse-touch` | on | The left mouse button acts as one finger. |
| `--esc-back` | on | Esc that the app does not handle acts as Back. |
| `--billing-unavailable` | on | Apps that use Play Billing get "billing unavailable" instead of finding no service. |
| `--skip-setup-wizard` | on | A phone's setup wizard (from an imported GApps set) is not shown; the device counts as set up. |
| `--follow-desktop-theme` | on | Apps whose theme follows the system ("System default") use the desktop's dark or light appearance (the xdg-desktop-portal colour scheme), also when it changes while they run. Without a portal the apps get light. Off: Android's light default. |
| `--partial-multi-arch` | on | An app that ships native libraries for only some of the device's ABIs (an arm64 GApps set imported on an x86_64 host) installs with those; Android 15+ refuses it (`INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS`, -131). |
| `--tilt-keys auto\|on\|off` | auto | Held Left / Right (or A / D) tilt the device, for accelerometer games. `auto`: only on a machine without an accelerometer (with one, apps get the real sensor); `on`: always, apps then see only the emulated one; `off`: never. |
| `--block-ads off\|on` | off | `on` blocks ads in apps with network access: a domain of [HaGeZi's Multi LIGHT list](https://github.com/hagezi/dns-blocklists) (GPL-3.0; ads, tracking, telemetry) and every subdomain of it resolves to `0.0.0.0` and `::`, so requests are refused at once. Push messages, crash reports and purchase services are never blocked. The list is downloaded when ATL starts and it is missing or a week old; without a network the last copy is used. Ads served from the same domain as the content stay (YouTube), a "watch an ad for a reward" button gives nothing, and an app that resolves names by itself (DNS over HTTPS) or goes through your system proxy is not covered. A name you list in `/etc/hosts` is never blocked. Needs `/etc/nsswitch.conf` (under `/etc` or `/usr`); without it ATL says so and blocks nothing. |
| `--in-app-purchases on\|off` | on | `off` leaves apps no billing service of a store, as on a device without one that sells: a tap in a game cannot open a payment sheet, and the app says purchases are unavailable. Licence checks still work. |

Network: an app that declares the `INTERNET` permission uses the host's network; an app without it cannot open internet sockets.

`cargo xtask run-apk --help` lists every option.

## The `atl` command

`cargo xtask dist --host x86_64` writes an install tree with `bin/atl` (`cargo xtask dist --help` lists what to build first). Apps live in one data root, `$XDG_DATA_HOME/atl` by default (`--data-root DIR` picks another, for every command below).

| Command | Does |
|---|---|
| `atl run app.apk` / `atl run PACKAGE` | Installs or updates the APK and starts it; a package name starts an installed app, and joins ATL if it already runs. ATL ends as soon as nothing is in use (below). |
| `atl start` | ATL in the background, no window: apps started afterwards join it, and it stays after the last one closes, until nothing was in use for the idle time (2 hours by default). It stays in the foreground of the terminal it was started from. On a running ATL it only changes that one's idle time. |
| `atl status` | Whether ATL runs: its pid, its idle time (`idle-exit`), its app processes, and what keeps it in use or how long it has left. Exit status 3 when it does not. |
| `atl stop` | Ends ATL and waits until it is gone. |

ATL is in use while an app has a window, a foreground service runs, or a package is being installed or instrumented. Background app processes do not count. `atl start --idle-exit 30m` (or `90s`, `2h`, `never`) sets the idle time for that ATL; without it, `[background] idle_exit` in `apps.toml` (`$XDG_CONFIG_HOME/atl/`) does, `2h` when unset. Time the machine is suspended does not count.

A running ATL holds the data root: installing an APK, the start settings (`--landlock`, `--tilt-keys`, ...) and `atl-launch google-apps` need `atl stop` first. After logging out and in again, `atl stop` before the next start: ATL keeps the old desktop session's display.

With the installed apps' launcher entries, ATL adds "ATL (background)" (`atl start`) and "Stop ATL" (`atl stop`); the switch that turns the apps' entries off (`[desktop] entries = false` in `apps.toml`) removes them at the next start.

Per app, `apps.toml` holds `[apps."<package>"]` keys, each written by `atl-launch`: `gpu` (`set-gpu`), `desktop_entry` (`set-desktop-entry`), `gl_name` (`set-gl-name <package> auto|on|off`) and `relaxed_float` (`set-relaxed-float <package> auto|on|off`). Relaxed float (riscv64 hosts, arm64 apps; no effect elsewhere) is faster float whose NaN payloads, flags and estimates may differ from a device's: on for games, off for other apps, unless the key says otherwise. A change applies to app processes started afterwards.

A game's own code reads `ATL`, not the graphics card's name, from `glGetString(GL_RENDERER)` (arm64 and arm apps), so that it takes its general paths; a game that picks its quality by the card's name may choose differently, and `atl-launch set-gl-name <package> off` (or `atld --gl-name off` for every app) gives it the card's name again.

Games also get one clear of their translated code once their load has gone quiet, so that code only the load used does not sit beside the code of play; `atld --code-clear on|off` decides it for every app.

## Host setup by hand

Most desktops need nothing beyond the build packages. The rows below need action on some hosts. Each feature that can run at a lower level prints a `tier` line in the logs; the lower tier still works, at the cost named.

| Need | Who is affected | Without it | Fix |
|---|---|---|---|
| Unprivileged user namespaces for `atl-sandbox` | Ubuntu 24.04 and later (AppArmor) | Nothing starts; log `atl-sandbox: unshare: ...` | As root: an AppArmor profile allowing `userns` for the installed `atl-sandbox`, or sysctl `kernel.apparmor_restrict_unprivileged_userns=0` (system-wide; weaker) |
| Desktop libraries: GTK 4.14+, WebKitGTK 6.0 2.52+, PipeWire 0.3.49+, libgbm | All | The program does not load | Install from your distribution (`deps --check` names them) |
| `/dev/udmabuf` readable by you | Hosts where the GPU cannot import the app's buffers (WSL2) | `allocator tier gbm`: slower frame copies | Add your user to the `kvm` group (the device's group on systemd distributions) |
| udev rules for the accelerometer | Laptops and tablets with an accelerometer | `accelerometer tier: polled`: about 330 ms per sample | The six root commands in [`dist/udev/README.md`](../dist/udev/README.md) |
| Thread priority limit (`RLIMIT_NICE`) | All | Games stutter and sound drops out when other programs use the cores (log `thread tiers: ... sound=as-asked frame=as-asked`); apps' own priority requests have no effect; a WebView page that covers the app's window (a full-screen ad) keeps its web process in the background, as a small one does | A `limits.d` line `<user> - nice -10` (limit 30), then log in again; GameMode's package installs the same value for its group. At limit 30 a priority Android's libraries or `Process.setThreadPriority` ask below -10 (audio asks -16 and -19) becomes -10, which `Process.getThreadPriority` then returns |
| `cpu` (CPU weights: a background app process weighs a ninth of the front one) and `cpuset` (background app processes limited to the last quarter of the cores) controllers delegated to your user manager | Hosts whose `user@.service` does not delegate them (openSUSE clears the systemd default), or systemd older than 252 | `cpu`: background app processes keep the CPU weight of the front app (log `cgroup: cpu weights off: cpu is not delegated to ...`). `cpuset`: background app processes may run on any core, not on the last quarter of them (log `cgroup: background cores off: cpuset is not delegated to ...`). Apps run otherwise unchanged | As root, `/etc/systemd/system/user@.service.d/30-atl-cpu.conf` with `[Service]` and `Delegate=pids memory cpu cpuset` (a higher number than a vendor file that clears `Delegate=`), then log out fully and log in again |
| Fallback fonts (CJK, emoji) | Hosts without them | Missing glyphs | atld prints the `fonts:` line with the package to install |
| Notification daemon | Minimal compositors | `notification: tier none`: notifications are counted, not shown | Install a notification daemon (e.g. `dunst`, `mako`) |
| GStreamer plugins, `gstreamer1.0-pipewire` | Apps that play media in a WebView | WebView video black or silent | Install the distribution's GStreamer plugin packages |
| Subordinate ids (`/etc/subuid`, `/etc/subgid`) reaching id 3012, setuid `newuidmap` | Only for the adb feature | adb sandbox refused | As root: `usermod --add-subuids` / `--add-subgids` for your user |

Per-app restrictions that depend on the host:

- Audio: with PipeWire 1.1.81 or later and a session manager that denies unknown clients, each app sees only its own streams (`pipewire: security context ... tier=enforced`). Otherwise the tier is `write-restricted` (apps see the whole audio graph and can record the microphone) or `unavailable`.
- Wayland: when the compositor supports `wp_security_context_manager_v1`, apps get a restricted connection (`wayland: security context available`); otherwise they get the compositor socket as it is. Nothing to configure: it depends on the compositor.

## WSL2

Works without setup: the d3d12 GPU path (`/dev/dxg`) and the lower tiers of every row above. Needs environment setup inside the WSL distribution for full speed or sound:

- Sound: PipeWire and WirePlumber, plus a tunnel to WSLg's PulseAudio server (`/mnt/wslg/PulseServer`).
- Fast frame copies: WSL kernels lack `udmabuf`; it has to be built as a module for the running kernel and loaded at boot, and your user added to `kvm`.
- Thread priority: `wsl.exe` sessions bypass PAM, so a `limits.d` entry alone does not apply; it needs a start-up unit.

> Not yet: scripts for these steps in the repo.

## Troubleshooting

- Where the logs are: `cargo xtask out show --run` prints the run directory; each run writes per-process logs under its `log/` directory.
- Tier lines to look for: `allocator tier`, `pipewire: security context`, `wayland: security context`, `notification: tier`, `accelerometer tier`, `fonts:`, `gpu-render: path`. Each names the tier chosen and, when lower, why.
- No window and `--ui: no compositor socket`: the session is not Wayland, or `WAYLAND_DISPLAY` / `XDG_RUNTIME_DIR` are unset.

## Known gaps

- No package: every user builds from about 25 GB of sources.
- No systemd user unit: a background ATL started from its desktop entry has no terminal, and its log goes where the desktop sends it.
- At run time the C++ runtime libraries (libc++, libc++abi, libunwind 19) come from the build machine's packages.
- No glibc floor for x86_64 builds: binaries need at least the build machine's glibc (2.41 on Debian 13), so build on the machine that runs them.
- Ubuntu 24.04 and later: AppArmor blocks `atl-sandbox`'s user namespaces until set up as root (above); its PipeWire 1.0 has no security context, so the microphone is not isolated per app.
- WirePlumber 0.5.15 and later: the access rules that isolate apps' audio are not shipped; the audio tier stays `write-restricted`.
- WSL2 fast paths need setup the repo does not ship.
- Network isolation per app is not built: apps with `INTERNET` share the host's network.
