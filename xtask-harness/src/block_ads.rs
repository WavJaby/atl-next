// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test block-ads`: an app's lookups with atld `--block-ads` off, then on. The list is the gate's own, put where atld keeps the downloaded one, so it is new and nothing is fetched;
//! atld runs in a namespace with a dummy link and no route ([`Runtime::set_routed`]): a name server is unreachable at once, and nothing leaves the machine. Not loopback only: the engine's resolver asks with AI_ADDRCONFIG, which there drops 0.0.0.0.
//! The app (testdata/block-ads) resolves each of [`NAMES`] from ART, from guest native code and by a WebView load to a port nobody has: a listed domain, its subdomain, a name that only ends in its letters,
//! a kept name under a listed parent, a name of the user's own `/etc/hosts` under a listed parent, and `localhost`.
//! Off: an unknown name fails (ERROR_HOST_LOOKUP). On: the listed domain and its subdomain are 0.0.0.0 everywhere and the WebView is refused at once (ERROR_CONNECT); the others read as when off.
//! `--break-off`: the second run keeps the switch off under the same expectations; it must be red.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use atl::BlockAds;

use crate::atld_run::{NativeLibs, Package, Run, Runtime};
use crate::ndk::{NdkTarget, default_ndk};
use crate::wait::{LOOP_POLL, Miss, Wait, until_child};
use crate::{host_art, jni_fixture};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out, and the app's guest ISA.
    #[arg(long)]
    host: String,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    java_out: Option<PathBuf>,
    #[arg(long)]
    ndk: Option<PathBuf>,
    /// Keep the switch off in the `on` run: it must be red.
    #[arg(long)]
    break_off: bool,
}

const FIXTURE: &str = "xtask-harness/testdata/block-ads";
const PACKAGE: &str = "com.example.atlblockads";
const LIB: &str = "libatlresolve.so";
const API: u32 = 29;
/// The gate's list. `justwatch.com` is the parent of a name in atl-nss-block's KEEP.
const LIST: &str = "ad.atl-gate.test\njustwatch.com\n";
/// The user's own entry, under a listed domain: a loopback address, so the WebView's connection is refused there.
const OWN: (&str, &str) = ("mine.ad.atl-gate.test", "127.0.0.2");
/// Each name (Main.java `NAMES`) and whether the switch blocks it.
const NAMES: [(&str, bool); 6] = [
    ("ad.atl-gate.test", true),
    ("x.ad.atl-gate.test", true),
    ("notad.atl-gate.test", false),
    ("sentry.justwatch.com", false),
    (OWN.0, false),
    ("localhost", false),
];
/// A cold start (ART without a boot image), as `xtask test app`'s limit.
const START: Duration = Duration::from_secs(225);
/// WebViewClient ERROR_HOST_LOOKUP and ERROR_CONNECT.
const UNKNOWN: &str = "-2";
const REFUSED: &str = "-6";

/// The lines Main.java must log with the switch `on`.
fn expected(on: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, blocked) in NAMES {
        let (address, web) = match name {
            _ if blocked && on => ("0.0.0.0", REFUSED),
            "localhost" => ("127.0.0.1", REFUSED),
            _ if name == OWN.0 => (OWN.1, REFUSED),
            _ => ("failed", UNKNOWN),
        };
        lines.push(format!("java {name} {address}"));
        lines.push(format!("native {name} {address}"));
        lines.push(format!("web {name} {web}"));
    }
    lines
}

fn missing(log: &str, on: bool) -> Vec<String> {
    expected(on)
        .into_iter()
        .filter(|want| !log.lines().any(|l| l.ends_with(&format!(": {want}"))))
        .collect()
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let rt = Runtime::new(
        root,
        "block-ads",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "block-ads",
        false,
    )?
    .with_gralloc(root)?
    .with_gl_driver(root)?;
    let work = rt.out.join("block-ads");
    std::fs::create_dir_all(&work)?;
    let nested = crate::nested_wayland::NestedCompositor::start(&work.join("nested"))?;
    let hosts = work.join("hosts");
    std::fs::write(
        &hosts,
        format!("127.0.0.1 localhost\n{} {}\n", OWN.1, OWN.0),
    )?;
    let mut rt = rt
        .with_ui("gtk")
        .with_wayland(&nested.socket)
        .with_monitor(nested.display().to_arg())
        .with_hosts(hosts);
    rt.set_routed(true);
    rt.set_route_at_start(false);
    let ndk = match &args.ndk {
        Some(p) => p.clone(),
        None => default_ndk(root)?,
    };
    let t = NdkTarget::new(root, &ndk, &args.host, API)?;
    let lib = work.join(LIB);
    host_art::exec(
        t.cmd("clang")
            .arg("-shared")
            .args(jni_fixture::CFLAGS)
            .arg(root.join(FIXTURE).join("atl_resolve.c"))
            .arg(format!("-Wl,-soname,{LIB}"))
            .arg("-o")
            .arg(&lib),
        "NDK clang block-ads library",
    )?;
    let native = NativeLibs {
        abi: t.abi.clone(),
        libs: vec![lib],
        min_sdk: API,
    };
    let apk = rt.apk.build(
        &root.join(FIXTURE),
        &work.join("apk"),
        &[],
        Some(&native),
        None,
    )?;
    let mut red = Vec::new();
    for on in [false, true] {
        let name = if on { "on" } else { "off" };
        let data = work.join(format!("data-{name}"));
        // a run's installed code is read-only: remove_tree opens it
        if data.exists() {
            xtask::out::remove_tree(&data)?;
        }
        std::fs::create_dir_all(&data)?;
        let cache = atl_data_root::cache_root(&data);
        std::fs::create_dir_all(&cache)?;
        std::fs::write(cache.join(atl::AD_LIST_FILE), LIST)?;
        rt.set_data_root(Some(&data));
        rt = rt.with_block_ads(if on && !args.break_off {
            BlockAds::On
        } else {
            BlockAds::Off
        });
        let run = Run {
            root: work.join(format!("root-{name}")),
            scratch: work.join(format!("scratch-{name}")),
            launch: Some(PACKAGE.to_owned()),
            packages: vec![Package::base(apk.clone())],
            shell: None,
            log_tags: "*:i".into(),
        };
        let mut atld = rt.start_atld(&run)?;
        let log = run.log(PACKAGE);
        let done_line = |t: &str| t.contains("AtlBlockAds: done");
        let done =
            Wait::log("block-ads-done", "no done line", START, &log, &done_line).every(LOOP_POLL);
        let ended = until_child(&done, &mut atld);
        if !matches!(ended, Err(Miss::Exited { .. })) {
            let _ = atld.kill();
            atld.wait()?;
        }
        let text = atl_diag::logfiles::read(&log);
        let lost = missing(&text, on);
        for want in expected(on) {
            let verdict = if lost.contains(&want) { "FAIL" } else { "pass" };
            println!("block-ads {name}: {verdict} {want}");
        }
        if !lost.is_empty() {
            let said: Vec<&str> = text.lines().filter(|l| l.contains("AtlBlockAds")).collect();
            println!("{}", said.join("\n"));
            let atld_log = atl_diag::logfiles::read(&run.atld_log());
            let tail: Vec<&str> = atld_log.lines().rev().take(20).collect();
            println!(
                "---- atld log\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
        red.extend(lost.into_iter().map(|w| format!("{name}: {w}")));
    }
    if red.is_empty() {
        println!("block-ads: pass");
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", crate::verdict::gate("block-ads", &red));
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_of_the_other_setting_is_red() {
        let off: String = expected(false)
            .iter()
            .map(|l| format!("I AtlBlockAds: {l}\n"))
            .collect();
        assert!(missing(&off, false).is_empty());
        assert_eq!(missing(&off, true).len(), 6);
    }
}
