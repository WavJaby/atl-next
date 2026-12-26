<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
# ATL-next

English | [繁體中文](README.zh-TW.md)

Run Android apps as native Linux desktop programs: ART 16 and the AOSP framework run each app in its own process, hwui draws on the GPU into a GTK4 window, and foreign-arch native code runs through an in-process QEMU engine. Each app process is sandboxed in its own namespaces with Landlock and seccomp (`atl-sandbox`).

<img src="https://github.com/WavJaby/atl-next/releases/download/readme-media/demo.webp" alt="Fossify Calculator running on ATL">

Fossify Calculator running on ATL.

## Status

Early and developer-only: there is no installable package yet, but an install tree built from source has an `atl` command and writes desktop entries ([docs/install.md](docs/install.md)). Not yet: a compatibility table.

Apps run today through the developer path (`cargo xtask run-apk`). Open-source apps with pinned test rows: Fossify Math and Fossify Notes (F-Droid builds, [`test-apks.toml`](test-apks.toml)).

Hosts: x86_64 Linux on Wayland builds and runs. arm64 and arm guest engines are built; no arm32 app has run yet (Not yet). riscv64 is cross-built only (Not yet a supported run host).

## How it works

```mermaid
flowchart TB
  user["cargo xtask run-apk (today's launcher)"] --> atld
  subgraph session["Linux desktop session"]
    atld["atld<br/>session host, owns the broker"]
    atld -->|"Broker::start<br/>atl-sandbox: namespaces + Landlock + seccomp"| binderd["atl-binderd<br/>binder driver over sockets"]
    atld -->|"broker spawn"| sm["AOSP servicemanager"]
    atld -->|"broker spawn (optional)"| hal["health HAL, KeyMint, keystore2"]
    atld -->|"broker spawn"| gralloc["atl-gralloc-allocator<br/>dmabuf via GBM or udmabuf"]
    atld -->|"broker spawn"| zygote["zygote<br/>atl-app-launcher + ART 16"]
    atld -->|"broker spawn"| services["atl-system-services<br/>Rust, system_server role"]
    services -->|"start app (ProcessList)<br/>control connection"| atld
    atld -->|"sandbox plan + args<br/>zygote socket"| zygote
    zygote -->|"fork + atl-specialize<br/>namespaces, Landlock, seccomp"| app
    subgraph app["app process (one per app)"]
      fw["ART + AOSP framework"] --> hwui["hwui: Skia on GL / Vulkan"]
      hwui --> composer["atl-composer<br/>in-process SurfaceFlinger"]
      composer -->|"scene of dmabufs"| ui["atl-platform-ui-linux<br/>GTK4 window, GSK textures"]
      fw -->|"app .so glibc cannot load"| nb["libatl_native_bridge<br/>QEMU engine: arm64 / arm guests"]
    end
  end
  ui --> wl["Wayland compositor"]
  app <-->|binder| binderd
  services <-->|binder| binderd
  app -->|"allocate buffers (binder)"| gralloc
```

- Binder runs in user space: `atl-binderd` serves the binder protocol over sockets; there is no kernel binder driver.
- System services are Rust: `atl-system-services` plays the system_server role, checked against AOSP's service code.
- Zygote forks each app; `atl-specialize` sets up namespaces, Landlock and seccomp before the app's code runs.
- Inside each app process, `atl-composer` takes hwui's buffers as dmabufs and hands them to the GTK4 window as GSK textures.
- Desktop access (Wayland, GTK, PipeWire, portals) stays inside the `atl-platform-*` crates.
- Foreign-arch app code: `libatl_native_bridge` loads the QEMU engine in process for arm64 and arm guests.

## Try it

```sh
cargo xtask deps --check
cargo xtask fetch --execute
cargo xtask native --host x86_64 --for run-apk
cargo xtask run-apk <test row or path/to/app.apk> --host x86_64 --hold 600
```

Each run starts with an empty data root: app progress is lost unless `--user-data` is given.
Full guide: [docs/install.md](docs/install.md). Not yet: a package or launcher; the first build needs about 23 GB of sources.

## Develop

Build flow, tests and patches: [docs/development.md](docs/development.md). Conventions, design rules and the definition of done: [AGENTS.md](AGENTS.md).

How contributions are licensed, signed off and landed: [CONTRIBUTING.md](CONTRIBUTING.md).

## Licence

Copyright (c) 2026 WavJaby. Our code is AGPL-3.0-or-later ([LICENSE](LICENSE)), except files whose SPDX header says otherwise:

- files translated from AOSP sources stay Apache-2.0, are marked in their SPDX header and name their source;
- `patches/<upstream>/` carry the licence of the files they patch, with that upstream's licence text beside them;
- a build combines third-party code under its own licences ([licenses.toml](licenses.toml)).

### Commercial licence

For use under other terms (for example closed-source or commercial products), contact the copyright holder, WavJaby, for a commercial licence. Releases published under the MIT licence before the move to AGPL-3.0-or-later stay MIT.

## Relationship and trademarks

ATL-next is an independent, clean-room rewrite of the Android Translation Layer idea. No code from ATL, bionic_translation or art_standalone is copied or open while a component is written ([AGENTS.md](AGENTS.md), Clean-room).

Android is a trademark of Google LLC.

QEMU is a trademark of Fabrice Bellard.
