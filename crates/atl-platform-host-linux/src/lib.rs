// SPDX-License-Identifier: AGPL-3.0-or-later
//! Linux, the host side's implementation of atl-platform-host-api: the desktop's monitors through gtk4-rs (GDK), the accelerometers through IIO (iio/: the kernel buffer or sysfs), the fonts through fontconfig (fonts.rs),
//! the colour-scheme preference through the settings portal on the session bus (color_scheme.rs, zbus), the memory through /proc/meminfo (memory.rs), the network through the kernel's route tables, resolv.conf and GIO's network monitor, its change events through rtnetlink (network.rs), the UI language from the locale variables (locale.rs), the time zone from `TZ` and `/etc/localtime` (timezone.rs), launcher entries (.desktop + icon, launcher_entries.rs), notifications through the session bus's freedesktop notification service (notifications.rs, zbus), per-app Wayland security contexts (wayland_context.rs), per-app PipeWire security contexts + atld as their permission manager (pipewire_context.rs).
//! GDK reports logical geometry, the refresh rate in milli-Hz and the panel's size in mm (0: unknown); `Monitor::from_desktop` (atl-platform-types) converts them.
//! The alarm service's timers through timerfd (alarm_timer.rs): a boot-clock and a wall-clock timer. The clocks are read by [`now`]; the sensor event channel is a socket pair (bit_tube.rs).
// `unsafe` only in pipewire_context.rs `security_context_create` (the SecurityContext extension has no pipewire-rs / pipewire-sys binding, so its bind + create go through the raw method tables)
// and fontconfig_cache.rs `cache_dirs` (FcConfigGetCacheDirs: no accessor in the safe fontconfig crate)
#![deny(unsafe_code)]

mod alarm_timer;
pub mod app_access;
mod bit_tube;
pub mod cgroup_scope;
mod color_scheme;
mod data_dir;
mod device_name;
pub mod download;
mod fontconfig_cache;
mod fonts;
mod iio;
mod launcher_entries;
mod locale;
mod memory;
mod network;
mod notifications;
pub mod pipewire_context;
mod power;
mod proxy;
mod timezone;
pub mod wayland_context;
pub use alarm_timer::HostAlarmTimers;
pub use bit_tube::HostBitTube;
pub use color_scheme::PortalColorScheme;
pub use data_dir::{user_cache_root, user_config_dir, user_data_home, user_data_root};
pub use device_name::device_name;
pub use fonts::FcFonts;
pub use iio::IioSensors;
pub use launcher_entries::{FdoLauncherEntries, posix_locale};
pub use locale::ui_locale;
pub use memory::HostMemoryInfo;
pub use network::HostNetwork;
pub use notifications::FdoNotifications;
pub use power::on_mains;
pub use timezone::time_zone;

use std::marker::PhantomData;

use atl_platform_host_api::{Desktop, HostClocks, HostError, Monitor};
use gtk4::gdk;
use gtk4::prelude::*;

/// GTK connected by [`Desktop::connect`] on its thread. Not `Send`: GTK stays on that thread.
pub struct GdkDesktop {
    _not_send: PhantomData<*const ()>,
}

impl Desktop for GdkDesktop {
    fn connect() -> Result<Self, HostError> {
        gtk4::init().map_err(|e| HostError(e.to_string()))?;
        Ok(GdkDesktop {
            _not_send: PhantomData,
        })
    }

    /// The first monitor of the default display: Wayland has no primary monitor. GDK's geometry is logical pixels; the mode is that times the monitor's (fractional) scale.
    fn monitor(&self) -> Option<Monitor> {
        let display = gdk::Display::default()?;
        let monitor = display
            .monitors()
            .item(0)?
            .downcast::<gdk::Monitor>()
            .ok()?;
        let geometry = monitor.geometry();
        Monitor::from_desktop(
            geometry.width(),
            geometry.height(),
            monitor.refresh_rate(),
            monitor.scale(),
            monitor.width_mm(),
            monitor.height_mm(),
        )
    }
}

/// Both clocks, read back to back (one instant for the caller), in ns: atld's reader, shared by the alarm and sensor services. Each call reads afresh. The app process reads its boot clock through its own platform crate (`atl_platform_ui::boottime_ns`): each process group reads the clock through its own platform crate, so the two are not duplicates.
pub fn now() -> HostClocks {
    let realtime = rustix::time::clock_gettime(rustix::time::ClockId::Realtime);
    let boottime = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    HostClocks {
        realtime_ns: ns(realtime),
        boottime_ns: ns(boottime),
    }
}

/// A `timespec` as ns since its clock's zero.
fn ns(t: rustix::time::Timespec) -> i64 {
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}
