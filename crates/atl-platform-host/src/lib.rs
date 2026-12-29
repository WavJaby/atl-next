// SPDX-License-Identifier: AGPL-3.0-or-later
//! The platform layer's host-side facade (atld, xtask, the system services): the `atl-platform-host-api` trait plus the implementation the target OS selects at compile time, under neutral names.
//! Core crates depend on this crate only, so the choice of OS is made here and nowhere else (plan S1); `deny.toml` keeps GTK out of every other crate.
#![forbid(unsafe_code)]

pub use atl_platform_host_api::*;

#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::FcFonts as PlatformFonts;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::FdoLauncherEntries as PlatformLauncherEntries;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::FdoNotifications as PlatformNotifications;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::GdkDesktop as PlatformDesktop;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::HostAlarmTimers as PlatformAlarmTimers;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::HostBitTube as PlatformBitTube;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::HostMemoryInfo as PlatformMemory;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::HostNetwork as PlatformNetwork;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::IioSensors as PlatformSensors;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::PortalColorScheme as PlatformColorScheme;
/// What an app process's UI side reads from the desktop, as host paths the broker shows read-only at their own place: `wayland_socket()` (the compositor's) and `fontconfig_paths()` (config file + font dirs).
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::app_access;
/// A cgroup subtree of atld's own for its app processes' leaves: kept when atld's unit is delegated, else a transient delegated scope from the user's service manager (`ensure_delegated`).
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::cgroup_scope;
/// The name this machine gives itself, as a native program reads it: `/etc/machine-info` `PRETTY_HOSTNAME`, else the static hostname in `/etc/hostname`; `None` where neither names it.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::device_name;
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::download;
/// Both clocks read together, in ns, for atld: the alarm and sensor services' read. The app process reads its boot clock through `atl_platform_ui::boottime_ns`: each process group reads the clock through its own platform crate, so the two are not duplicates.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::now;
/// False only where a battery powers the machine now (`/sys/class/power_supply`), read on demand.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::on_mains;
/// Per-app-process PipeWire security contexts + atld as their permission manager; probed into tiers (enforced / write-restricted), `Probe::Unavailable` without SecurityContext or when the probe proves no restriction.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::pipewire_context;
/// A BCP-47 language tag as the POSIX locale name a desktop matches `Name[...]` keys against; `None` where POSIX has no name.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::posix_locale;
/// The desktop's time zone id as a native program resolves it: `TZ`, else the zone `/etc/localtime` links to; `None` where it names none.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::time_zone;
/// The desktop's UI language as one BCP-47 tag, from the process's locale variables (`LC_ALL`, `LC_MESSAGES`, `LANG`); `None` for C/POSIX, none set, or a malformed name.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::ui_locale;
/// ATL's per-user dir for what it can make again (Linux: `$XDG_CACHE_HOME/atl`, else `~/.cache/atl`); `None` where the OS names no such dir.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::user_cache_root;
/// ATL's per-user config dir (Linux: `$XDG_CONFIG_HOME/atl`, else `~/.config/atl`); `None` where the OS names no such dir.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::user_config_dir;
/// The desktop's per-user data dir (Linux: `$XDG_DATA_HOME`, else `~/.local/share`), where launcher entries and icons go; `None` where the OS names no such dir.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::user_data_home;
/// The user's persistent data root (atld `--data-root` default) in the desktop's per-user data dir (Linux: `$XDG_DATA_HOME/atl`, else `~/.local/share/atl`); `None` where the OS names no such dir.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::user_data_root;
/// Per-app-process Wayland security contexts (`wp_security_context_v1`): a listening socket the compositor serves with privileged globals withheld; probed, so a compositor without the protocol gives `Probe::Unavailable`.
#[cfg(target_os = "linux")]
pub use atl_platform_host_linux::wayland_context;

#[cfg(not(target_os = "linux"))]
compile_error!("atl-platform-host has no implementation for this target OS");

/// Every implementation item satisfies its api trait, checked at compile time.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
fn implements_the_api() {
    fn desktop<T: Desktop>() {}
    desktop::<PlatformDesktop>();
    fn sensors<T: Sensors + Default>() {}
    sensors::<PlatformSensors>();
    fn fonts<T: FontSource>() {}
    fonts::<PlatformFonts>();
    fn network<T: NetworkSource + Default>() {}
    network::<PlatformNetwork>();
    fn memory<T: MemorySource + Default>() {}
    memory::<PlatformMemory>();
    fn notifications<T: Notifications>() {}
    notifications::<PlatformNotifications>();
    fn alarm_timers<T: AlarmTimers>() {}
    alarm_timers::<PlatformAlarmTimers>();
    fn launcher_entries<T: LauncherEntries>() {}
    launcher_entries::<PlatformLauncherEntries>();
    fn bit_tubes<T: BitTube>() {}
    bit_tubes::<PlatformBitTube>();
    fn color_scheme<T: ColorSchemeSource>() {}
    color_scheme::<PlatformColorScheme>();
}

/// The first monitor, from a connection let go at once; `None` where the desktop lists none. `Err`: no desktop answers.
pub fn first_monitor() -> Result<Option<Monitor>, HostError> {
    Ok(PlatformDesktop::connect()?.monitor())
}
