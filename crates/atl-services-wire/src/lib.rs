// SPDX-License-Identifier: AGPL-3.0-or-later
//! The wire of the hand-written binder interfaces the system services (atl-services) and their in-ATL clients share: both sides' protocol, no server state.
//! [`ui_agent`]: the app's UI agent the window service calls; [`sensor`] + [`sensor_wire`]: libsensor's event record and binder interfaces, with the data-injection client; [`audio_volume`]: AOSP's stream volume tables;
//! [`audio_listener`]: the volume-change seam from AudioService to the app's policy (A23 slice 5).
//! An app process (atl-composer, atl-audioflinger) depends on this crate, never on atl-services, so it does not link the services' platform-host closure.
#![forbid(unsafe_code)]

// the converter's rlibs, on the crate search path build.rs sets (no cargo dependency names them)
#[cfg(feature = "converter")]
extern crate atl_diag;
#[cfg(feature = "converter")]
extern crate atl_parcelables;
#[cfg(feature = "converter")]
extern crate binder;

#[cfg(feature = "converter")]
pub mod audio_listener;
pub mod audio_volume;
pub mod sensor;
#[cfg(feature = "converter")]
pub mod sensor_wire;
#[cfg(feature = "converter")]
pub mod ui_agent;
