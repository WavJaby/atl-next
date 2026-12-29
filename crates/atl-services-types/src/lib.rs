// SPDX-License-Identifier: AGPL-3.0-or-later
//! The system services' plain types and policy: platform permission definitions and shared libraries, display model, the compositor registry names, input devices, the installer's output frames, the dexopt helper's protocol, the logcat record and logd's write socket, SystemConfig's system features, app-op modes and their AppOpInfo table, uid identity and permission rules. No binder, no build script, no workspace runtime crate: shared by atl-services, atld and xtask.
#![forbid(unsafe_code)]

pub mod app_ops;
pub mod compat_config;
pub mod compositor_registry;
pub mod default_permissions;
pub mod dexopt;
pub mod display_model;
pub mod hw_timeouts;
pub mod input_devices;
pub mod installer_output;
pub mod logcat;
pub mod native_libs;
pub mod packages;
pub mod partitions_fingerprint;
pub mod permission;
pub mod screen_layout;
pub mod size_buckets;
pub mod system_config;
pub mod system_packages;
pub mod usage;
