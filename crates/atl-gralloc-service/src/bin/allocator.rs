// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-gralloc-allocator: registers `android.hardware.graphics.allocator.IAllocator/default` with servicemanager and serves it on libbinder's thread pool until SIGTERM (exit totals, exit 0) or killed.
//! Runs as the system uid (servicemanager accepts addService from it) and needs the VINTF manifest to declare the instance (atl_gralloc::vintf::device_hals): servicemanager refuses to register an undeclared @VintfStability service.
//! Prints `gralloc: allocator tier <gbm|cpu-udmabuf|udmabuf> (<why>)` once its backend runs, `gralloc: ready (<DRM node>)` once registered; refusals and allocation failures print on stderr.
#![forbid(unsafe_code)]

// the converter's rlib, on the crate search path build.rs sets (no cargo dependency names it)
extern crate binder;
// the converter's one libatl_diag, which the allocator stub's reply hook counts into
extern crate atl_diag;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use atl_gralloc::format::DRM_FORMAT_MOD_LINEAR;
use atl_gralloc::node::AllocatorTier;
use atl_gralloc::{node, vintf};
use atl_gralloc_service::allocator::Allocator;
use atl_gralloc_service::backend::{Backend, DRM_DIR};
use atl_gralloc_service::{service, udmabuf};
use binder::ProcessState;
use clap::Parser;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

#[derive(Parser)]
struct Args {
    /// The DRM node to allocate from (default: the first of /dev/dri's render then card nodes that allocates a linear buffer).
    #[arg(long)]
    drm_node: Option<PathBuf>,
    /// The modifier set atld's display probe found for one fourcc, `<FOURCC>=<hex>,...` (atl_gralloc::node::modifier_arg), repeatable. GPU-only buffers of that fourcc allocate inside it (policy.rs `modifiers_for`); a fourcc without one stays LINEAR.
    #[arg(long, value_parser = parse_modifiers)]
    modifiers: Vec<(u32, Vec<u64>)>,
    /// The allocation tier (atl_gralloc::node::AllocatorTier): `gbm`, `cpu-udmabuf` (CPU-read buffers on udmabuf) or `udmabuf` (all; atld's import probe found no GPU of an app process importing). Both udmabuf tiers need the device bound; one that does not allocate falls back to `gbm`, and the `allocator tier` line says why.
    #[arg(long, default_value = "gbm", value_parser = parse_tier)]
    allocator_tier: AllocatorTier,
}

fn parse_tier(s: &str) -> Result<AllocatorTier, String> {
    AllocatorTier::parse(s).ok_or_else(|| format!("{s}: want gbm, cpu-udmabuf or udmabuf"))
}

fn parse_modifiers(s: &str) -> Result<(u32, Vec<u64>), String> {
    node::parse_modifier_arg(s).ok_or_else(|| format!("{s}: want <FOURCC>=0x<hex>,..."))
}

fn main() -> Result<()> {
    let a = Args::parse();
    // tier per fourcc: the probe's list, else the linear baseline (no display node: WSLg, headless)
    for fourcc in node::probed_fourccs() {
        let line = match a.modifiers.iter().find(|(f, _)| *f == fourcc) {
            Some((_, mods)) => format!("{} (probe)", node::modifier_arg(fourcc, mods)),
            None => format!(
                "{} (no probe list)",
                node::modifier_arg(fourcc, &[DRM_FORMAT_MOD_LINEAR])
            ),
        };
        writeln!(std::io::stderr(), "gralloc: modifiers {line}")?;
    }
    let backend = Backend::start_tier(
        DRM_DIR.as_ref(),
        a.drm_node.as_deref(),
        a.allocator_tier,
        udmabuf::DEVICE.as_ref(),
    )
    .context("gralloc backend")?;
    let (tier, why) = backend.tier();
    writeln!(std::io::stderr(), "gralloc: {}", node::tier_line(tier, why))?;
    let node = backend.node().to_owned();
    let allocator = Arc::new(Allocator::new(backend));
    ProcessState::start_thread_pool();
    binder::add_service(
        &vintf::allocator_service_name(),
        service::new_binder(Arc::clone(&allocator), a.modifiers),
    )
    .context("addService (is the instance declared in the VINTF manifest?)")?;
    // SIGTERM (atld's stop) or SIGINT: the exact total of every counter key, then an orderly exit 0
    let mut signals = Signals::new([SIGTERM, SIGINT]).context("SIGTERM/SIGINT handler")?;
    std::thread::Builder::new()
        .name("exit-totals".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                atl_diag::flush_totals();
                std::process::exit(0);
            }
        })?;
    writeln!(std::io::stderr(), "{}", allocator.counters_line())?;
    writeln!(std::io::stderr(), "gralloc: ready ({})", node.display())?;
    ProcessState::join_thread_pool();
    Ok(())
}
