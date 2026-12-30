// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]
//! The product launcher's library (plan remote-install RI1): [`Input`] is the install table (every host path atld reads, its place in an install root, its [`Component`]), [`Tree`] holds the resolved paths, [`atld_argv`] composes atld's command from a tree and a [`Session`], and [`run`] is `atl run`.
//! The harness (`xtask-harness` atld_run.rs) calls [`atld_argv`] on a tree of the build dir and appends only its test knobs; `cargo xtask dist` writes an install root from the same table. No second closure of atld's inputs exists.

pub mod argv;
pub mod attach;
pub mod manifest;
pub mod run;
pub mod table;
pub mod tree;

pub use argv::{AD_LIST_FILE, BlockAds, InAppPurchases, Session, atld_argv, keyboard_rows};
pub use manifest::{Entry, Manifest};
pub use table::{
    ABSOLUTE_LINKS, BOOT_DIR, Component, FILES_DIR, Input, KEYBOARD_FILES, Kind, MANIFEST,
    PRODUCT_BINS, client_beside, keyboard_path,
};
pub use tree::{Abi, Error, Tree};

/// `atl --version`: the release (README "Versioning": `0.x` until the first version ships) and the AOSP level in build metadata.
pub const VERSION: &str = "0.1.0+android16";

#[cfg(test)]
mod tests;
