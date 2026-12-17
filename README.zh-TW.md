<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
# ATL-next

[English](README.md) | 繁體中文

讓 Android 應用程式以原生 Linux 桌面程式執行：ART 16 與 AOSP 框架讓每個應用程式在各自的行程中執行，hwui 透過 GPU 繪製到 GTK4 視窗，其他架構的原生程式碼則經由行程內的 QEMU 引擎執行。每個應用程式行程都在自己的 namespaces 中，以 Landlock 與 seccomp 進行沙箱隔離（`atl-sandbox`）。

<img src="https://github.com/WavJaby/atl-next/releases/download/readme-media/demo.webp" alt="在 ATL 上執行 Fossify Calculator">

在 ATL 上執行 Fossify Calculator。

## 狀態

仍在早期階段，僅供開發者使用：目前還沒有可安裝的套件。尚未提供：安裝目錄樹、`atl` 啟動器、桌面項目（desktop entry）、相容性表。

目前應用程式透過開發者流程（`cargo xtask run-apk`）執行。已有固定測試項目的開放原始碼應用程式：Fossify Math 與 Fossify Notes（F-Droid 建置版本，[`test-apks.toml`](test-apks.toml)）。

主機：Wayland 上的 x86_64 Linux 可建置並執行。arm64 與 arm 客體引擎已建置；尚無任何 arm32 應用程式執行過（尚未）。riscv64 僅做交叉建置（尚未成為支援的執行主機）。

## 運作方式

```mermaid
flowchart TB
  user["cargo xtask run-apk（目前的啟動器）"] --> atld
  subgraph session["Linux 桌面工作階段"]
    atld["atld<br/>工作階段主機，擁有 broker"]
    atld -->|"Broker::start<br/>atl-sandbox: namespaces + Landlock + seccomp"| binderd["atl-binderd<br/>以 socket 實作的 binder 驅動程式"]
    atld -->|"broker spawn"| sm["AOSP servicemanager"]
    atld -->|"broker spawn（選用）"| hal["health HAL, KeyMint, keystore2"]
    atld -->|"broker spawn"| gralloc["atl-gralloc-allocator<br/>經由 GBM 或 udmabuf 配置 dmabuf"]
    atld -->|"broker spawn"| zygote["zygote<br/>atl-app-launcher + ART 16"]
    atld -->|"broker spawn"| services["atl-system-services<br/>Rust，擔任 system_server 角色"]
    services -->|"啟動應用程式（ProcessList）<br/>控制連線"| atld
    atld -->|"沙箱計畫 + 參數<br/>zygote socket"| zygote
    zygote -->|"fork + atl-specialize<br/>namespaces、Landlock、seccomp"| app
    subgraph app["應用程式行程（每個應用程式一個）"]
      fw["ART + AOSP 框架"] --> hwui["hwui：在 GL / Vulkan 上的 Skia"]
      hwui --> composer["atl-composer<br/>行程內的 SurfaceFlinger"]
      composer -->|"由 dmabuf 組成的場景"| ui["atl-platform-ui-linux<br/>GTK4 視窗、GSK 紋理"]
      fw -->|"glibc 無法載入的應用程式 .so"| nb["libatl_native_bridge<br/>QEMU 引擎：arm64 / arm 客體"]
    end
  end
  ui --> wl["Wayland 合成器"]
  app <-->|binder| binderd
  services <-->|binder| binderd
  app -->|"配置緩衝區（binder）"| gralloc
```

- Binder 在使用者空間執行：`atl-binderd` 透過 socket 提供 binder 協定；不使用核心的 binder 驅動程式。
- 系統服務以 Rust 撰寫：`atl-system-services` 擔任 system_server 的角色，並對照 AOSP 的服務程式碼進行檢查。
- Zygote 為每個應用程式 fork 行程；`atl-specialize` 在應用程式的程式碼執行前設定 namespaces、Landlock 與 seccomp。
- 在每個應用程式行程內，`atl-composer` 以 dmabuf 形式接收 hwui 的緩衝區，並以 GSK 紋理交給 GTK4 視窗。
- 桌面存取（Wayland、GTK、PipeWire、portals）僅限於 `atl-platform-*` crates 之內。
- 其他架構的應用程式程式碼：`libatl_native_bridge` 在行程內載入 QEMU 引擎，支援 arm64 與 arm 客體。

## 試用

```sh
cargo xtask deps --check
cargo xtask fetch --execute
cargo xtask native --host x86_64 --for run-apk
cargo xtask run-apk <test row or path/to/app.apk> --host x86_64 --hold 600
```

每次執行都從空的資料根目錄開始：除非指定 `--user-data`，否則應用程式的進度會遺失。
完整指南：[docs/install.md](docs/install.md)（英文）。尚未提供：套件或啟動器；第一次建置需要約 23 GB 的原始碼。

## 開發

建置流程、測試與修補檔：[docs/development.md](docs/development.md)（英文）。慣例、設計規則與完成的定義：[AGENTS.md](AGENTS.md)（英文）。

貢獻的授權、簽署與合併方式：[CONTRIBUTING.md](CONTRIBUTING.md)（英文）。

## 授權

Copyright (c) 2026 WavJaby。我們的程式碼採用 AGPL-3.0-or-later 授權（[LICENSE](LICENSE)），但 SPDX 標頭另有標示的檔案除外：

- 由 AOSP 原始碼翻譯而來的檔案維持 Apache-2.0，於其 SPDX 標頭中標示，並註明其來源；
- `patches/<upstream>/` 採用其所修補檔案的授權，並在旁附上該上游專案的授權條款全文；
- 建置結果會結合第三方程式碼，各自適用其本身的授權（[licenses.toml](licenses.toml)）。

### 商業授權

若需以其他條款使用（例如閉源或商業產品），請聯絡著作權人 WavJaby 取得商業授權。改採 AGPL-3.0-or-later 之前以 MIT 授權發布的版本仍維持 MIT。

## 關係與商標

ATL-next 是對 Android Translation Layer 概念的獨立、無塵室（clean-room）重寫。撰寫任何元件時，不複製、也不開啟 ATL、bionic_translation 或 art_standalone 的任何程式碼（[AGENTS.md](AGENTS.md)，Clean-room 一節）。

Android 是 Google LLC 的商標。

QEMU 是 Fabrice Bellard 的商標。

本文件為英文版 [README.md](README.md) 的翻譯；授權與商標相關內容若有歧異，以英文版為準。
