// SPDX-License-Identifier: MIT
//! ATL's M2 system services in Rust (maintainer decision 2026-11-03: AOSP's Java system_server on ART would add resident memory, startup time and a large build closure; not measured; more services and methods later, per service).
//! Each implements a converter-built AIDL stub (atl-aidl) and only the methods M2 needs; the rest keep the stub's default body (aidl `--rust_reply_hook`): UNKNOWN_TRANSACTION, what Java's Binder.onTransact gives an unknown code, counted per (interface, method) by the reply hook (atl-diag).
//! `@EnforcePermission` methods ask [`atl_services_types::permission::Permissions::holds`] first (fail-closed). Policy modules are plain Rust; the binder modules need feature `converter`.
#![forbid(unsafe_code)]

// the converter's rlibs, on the crate search path build.rs sets (no cargo dependency names them)
#[cfg(feature = "converter")]
extern crate atl_diag;
#[cfg(feature = "converter")]
extern crate atl_parcelables;
// the VolumeShaper parcelables IPlayer takes: atl-aidl's stubs import them from av-types-aidl and keep them crate-private
#[cfg(feature = "converter")]
extern crate av_types_aidl;
#[cfg(feature = "converter")]
extern crate binder;
// AOSP's rusqlite (keystore2's own reader, device/librusqlite): package_settings::keystore_top
#[cfg(feature = "converter")]
extern crate rusqlite;
// One atl_diag per process: the converter's, which the AIDL crates' reply hook and atl_parcelables link (a cargo copy beside it would split the counts and the cause).
// Plain builds (policy modules and their tests, no binder) take cargo's under another dependency name, so it never shadows the converter's in a converter build.
#[cfg(not(feature = "converter"))]
extern crate atl_diag_plain as atl_diag;

pub mod activity_stack;
pub mod activity_start;
pub mod alarm_table;
pub mod am_handler;
pub mod app_errors;
pub mod app_id;
pub mod audio_focus;
pub mod broadcast;
pub mod broadcast_dispatch;
pub mod config_diff;
pub mod desktop_bounds;
pub mod display_rotation;
pub mod ducking;
pub mod focus;
pub mod ime_bind;
pub mod memory_levels;
pub mod observer_rules;
pub mod package_settings;
pub mod package_state;
pub mod pattern_matcher;
pub mod pending_intent_table;
pub mod players;
pub mod process_control;
pub mod running_processes;
pub mod sensor;
pub mod service_records;
pub mod shared_memory;
pub mod state_file;
pub mod tasks;
pub mod uid_state;
pub mod uri_grants;
pub mod volume;
pub mod window_layout;

#[cfg(feature = "converter")]
pub mod account;
#[cfg(feature = "converter")]
pub mod account_session;
#[cfg(feature = "converter")]
pub mod account_store;
#[cfg(feature = "converter")]
pub mod activity;
#[cfg(feature = "converter")]
pub mod activity_task;
#[cfg(feature = "converter")]
pub mod alarm;
#[cfg(feature = "converter")]
pub mod appops;
#[cfg(feature = "converter")]
pub mod audio;
#[cfg(feature = "converter")]
pub mod battery;
#[cfg(feature = "converter")]
mod broadcast_queue;
#[cfg(feature = "converter")]
pub mod clipboard;
#[cfg(feature = "converter")]
pub mod connectivity;
#[cfg(feature = "converter")]
pub mod content;
#[cfg(feature = "converter")]
pub mod credential;
#[cfg(feature = "converter")]
pub mod cross_profile_apps;
#[cfg(feature = "converter")]
pub mod device_identifiers;
#[cfg(feature = "converter")]
pub mod device_idle;
#[cfg(feature = "converter")]
pub mod device_policy;
#[cfg(feature = "converter")]
pub mod display;
#[cfg(feature = "converter")]
pub mod domain_verification;
#[cfg(feature = "converter")]
pub mod dropbox;
#[cfg(feature = "converter")]
pub mod grammatical_inflection;
#[cfg(feature = "converter")]
pub mod hint_manager;
#[cfg(feature = "converter")]
pub mod input;
#[cfg(feature = "converter")]
pub mod input_method;
#[cfg(feature = "converter")]
pub mod install;
#[cfg(feature = "converter")]
pub mod installed;
#[cfg(feature = "converter")]
pub mod job_scheduler;
#[cfg(feature = "converter")]
mod job_timing;
#[cfg(feature = "converter")]
pub mod key_attestation;
#[cfg(feature = "converter")]
pub mod legacy_permission;
#[cfg(feature = "converter")]
pub mod locale;
#[cfg(feature = "converter")]
pub mod location;
#[cfg(feature = "converter")]
pub mod netstats;
#[cfg(feature = "converter")]
pub mod notification;
#[cfg(feature = "converter")]
pub mod notification_channels;
#[cfg(feature = "converter")]
mod notification_display;
#[cfg(feature = "converter")]
pub mod package;
#[cfg(feature = "converter")]
mod package_installer;
#[cfg(feature = "converter")]
pub mod package_monitor;
#[cfg(feature = "converter")]
pub mod packages;
#[cfg(feature = "converter")]
pub mod pending_intent;
#[cfg(feature = "converter")]
pub mod permission_checker;
#[cfg(feature = "converter")]
pub mod permission_controller;
#[cfg(feature = "converter")]
pub mod permission_manager;
#[cfg(feature = "converter")]
pub mod permission_request;
#[cfg(feature = "converter")]
pub mod power;
#[cfg(feature = "converter")]
pub mod process_info;
#[cfg(feature = "converter")]
mod provider_connections;
#[cfg(feature = "converter")]
pub mod registry_service;
#[cfg(feature = "converter")]
pub mod restrictions;
#[cfg(feature = "converter")]
pub mod safety_center;
#[cfg(feature = "converter")]
pub mod sensor_wire;
#[cfg(feature = "converter")]
pub mod shell_command;
#[cfg(feature = "converter")]
pub mod shortcut;
#[cfg(feature = "converter")]
pub mod slice;
#[cfg(feature = "converter")]
pub mod statsmanager;
#[cfg(feature = "converter")]
pub mod status_bar;
#[cfg(feature = "converter")]
pub mod storage;
#[cfg(feature = "converter")]
pub mod system_config;
#[cfg(feature = "converter")]
pub mod telephony_registry;
#[cfg(feature = "converter")]
mod token;
#[cfg(feature = "converter")]
pub mod trust;
#[cfg(feature = "converter")]
pub mod ui_agents;
#[cfg(feature = "converter")]
pub mod uimode;
#[cfg(feature = "converter")]
pub mod usagestats;
#[cfg(feature = "converter")]
pub mod user;
#[cfg(feature = "converter")]
pub mod volume_listeners;
#[cfg(feature = "converter")]
pub mod webview_update;
#[cfg(feature = "converter")]
pub mod window;
