// SPDX-License-Identifier: AGPL-3.0-or-later
//! The graphics allocator HAL service (AIDL `android.hardware.graphics.allocator.IAllocator`, instance `default`) AOSP libui's Gralloc5 allocates through.
//!
//! - `policy`: the modifier set per usage, from atld's probe lists.
//! - `backend`: the one allocation entry, two backings: dma-bufs from the host's DRM device through GBM (LINEAR, or GBM's pick inside the set), on a thread of their own (GBM objects are not `Send`); and `udmabuf` for the CPU-read buffers or for all, by the tier atld asks for.
//! - `udmabuf`: memfd-backed dma-bufs through `/dev/udmabuf` (cached system memory, LINEAR).
//! - `prime`: the dma-buf export (DRM PRIME ioctl) and the GEM handle read out of GBM.
//! - `allocator`: one allocation -- the dma-buf, the shared metadata page, the handle parameters.
//! - `service` (feature `converter`): the `IAllocator` implementation on AOSP's Rust stub; served by the bin `atl-gralloc-allocator`.
//!
//! The mapper half is atl-gralloc-mapper (`mapper.atl.so`, loaded into each client process). Buffer layout, metadata and the VINTF names are atl-gralloc's.
//! Boundary crate (GPU / dmabuf interop): `unsafe` only in `prime` and `udmabuf` (one ioctl each).
#![deny(unsafe_code)]

pub mod allocator;
pub mod backend;
pub mod policy;
#[allow(unsafe_code)]
mod prime;
#[cfg(feature = "converter")]
pub mod service;
#[allow(unsafe_code)]
pub mod udmabuf;
