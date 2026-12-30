// SPDX-License-Identifier: AGPL-3.0-or-later
//! The platform layer's app-process facade: the `atl-platform-ui-api` traits and types, plus the implementation for the target OS as [`PlatformUi`], [`PlatformWindow`], [`PlatformTextInput`], [`PlatformAudioHost`] and [`PlatformPcmOutput`].
//! Core crates depend on this crate only, so the choice of OS is made here and nowhere else (plan S1); `deny.toml` keeps GTK out of every other crate.
//! On Linux the implementation is the platform module `libatl_platform_ui_linux.so` (launcher-ui-module plan S2/S3): `module` loads it `RTLD_NOW | RTLD_LOCAL` by file name from the runtime library path on first use, and the `Platform*` types are proxies over its `abi` vtable, so GTK, GLib and PipeWire never join the process's global symbol scope. A missing module or one of another build is `UiError::Unavailable` naming the file: the process runs without UI, as with no display.
//! The web engine is a second module, `libatl_webview_linux.so` ([`PlatformWebEngine`], webview plan S2.3), loaded the same way on the first WebView call only.
#![deny(unsafe_code)]

pub use atl_platform_ui_api::*;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod module;
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod proxy;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod web_engine;

#[cfg(target_os = "linux")]
pub use module::preload as preload_module;
#[cfg(target_os = "linux")]
pub use web_engine::{PlatformWebEngine, PlatformWebView, probe_web_engine};

#[cfg(target_os = "linux")]
pub use proxy::{
    PlatformAudioHost, PlatformFrameRequester, PlatformInvoker, PlatformPcmOutput,
    PlatformTextInput, PlatformUi, PlatformWindow,
};

/// The boot clock now, in ns (`CLOCK_BOOTTIME`, the base of Android's `elapsedRealtimeNanos`), read by the app process through its own group's platform crate. atld reads both clocks through `atl_platform_host::now()`; each process group reads the clock through its own platform crate, so this is not a duplicate of that read.
#[cfg(target_os = "linux")]
pub fn boottime_ns() -> i64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}

#[cfg(not(target_os = "linux"))]
compile_error!("atl-platform-ui has no implementation for this target OS");

/// Every implementation item satisfies its api trait, checked at compile time.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
fn implements_the_api() {
    fn ui<T: Ui<Invoker = PlatformInvoker>>() {}
    fn invoker<T: DisplayInvoker>() {}
    fn window<
        T: Window<Ui = PlatformUi, TextInput = PlatformTextInput> + FrameClock + InputSource,
    >() {
    }
    fn text_input<T: TextInput>() {}
    fn audio_host<T: audio::AudioHost<Output = PlatformPcmOutput>>() {}
    fn pcm_output<T: audio::PcmOutput>() {}
    ui::<PlatformUi>();
    invoker::<PlatformInvoker>();
    window::<PlatformWindow>();
    text_input::<PlatformTextInput>();
    audio_host::<PlatformAudioHost>();
    pcm_output::<PlatformPcmOutput>();
    fn web_engine<T: webview::WebEngine>() {}
    web_engine::<PlatformWebEngine>();
}
