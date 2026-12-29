// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which of a host's ISA strings (arches.toml `isa`, and its variants') this build is compiled for.
//! Shared by build.rs (which emits the value) and the unit test.

/// The extensions an ISA string adds to its base (`rv64gc_zba_zbb` -> zba, zbb).
fn extensions(isa: &str) -> Vec<&str> {
    let mut ext: Vec<&str> = isa.split('_').skip(1).collect();
    ext.sort_unstable();
    ext
}

/// The row of `candidates` whose extensions are exactly those of `enabled` (cargo's `CARGO_CFG_TARGET_FEATURE`, comma separated) among all the rows' extensions.
/// Variants share the host's Rust triple, so the target features rustc got (xtask cross.rs, from the same row) are what tells them apart.
/// None: no row, or more than one, matches.
pub fn select<'a>(candidates: &[&'a str], enabled: &str) -> Option<&'a str> {
    let known: Vec<&str> = candidates.iter().flat_map(|c| extensions(c)).collect();
    let mut have: Vec<&str> = enabled.split(',').filter(|f| known.contains(f)).collect();
    have.sort_unstable();
    let mut matching = candidates.iter().filter(|c| extensions(c) == have);
    let first = matching.next()?;
    matching.next().is_none().then_some(*first)
}
