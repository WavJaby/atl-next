// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test signing-lineage`: account access between packages whose keys rotated (PackageManagerInternal.hasSignatureCapability with CertCapabilities.AUTH, PackageManagerService.java:6843-6850).
//! One fixture (xtask-harness/testdata/signing-lineage) built as four packages, each the authenticator of its own account type and a client of the others:
//! `old` signed by key A; `rotated` by key B with the lineage A -> B; `noauth` the same with `apksigner rotate --set-auth false` on A; `other` by an unrelated key C.
//! Every client logs, per type, how many accounts it sees and what getUserData answers. Controls that must stay refused: `old` on `noauth` (the capability is withdrawn), `other` on everything.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Result;
use atl_layout::Layout;

use crate::atld_run::{Package, Run, Runtime};
use crate::wait::{LOOP_POLL, Miss, Wait, stopped_at, until_child};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory holding ART, servicemanager and the services (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Print the four apps' whole logs.
    #[arg(long, short)]
    verbose: bool,
}

const FIXTURE: &str = "xtask-harness/testdata/signing-lineage";
const BASE: &str = "com.example.atllineage";
/// Four cold starts (ART without a boot image interprets framework.jar's class init), as `xtask test app`'s limit.
const LIMIT: Duration = Duration::from_secs(180);
const TAIL: usize = 30;
const DONE: &str = "AtlLineage: done";
/// The last package of the chain (Step.java PACKAGES): it logs [`DONE`].
const LAST: &str = "other";

/// What each client logs, from the rule `server.checkCapability(client, AUTH) || client.hasAncestorOrSelf(server)` (server = the type's authenticator), not from our code.
/// `old` on `rotated`: A is in the lineage with AUTH. `old` on `noauth`: A is there without it, and `old` has no lineage of its own. `rotated` and `noauth` on `old`: A is their ancestor, no flag is asked.
/// `rotated` and `noauth` on each other: the same current signer.
const SEES: [(&str, &str); 4] = [
    (
        "old",
        "AtlLineage: sees old=1/v rotated=1/v noauth=0/SecurityException other=0/SecurityException",
    ),
    (
        "rotated",
        "AtlLineage: sees old=1/v rotated=1/v noauth=1/v other=0/SecurityException",
    ),
    (
        "noauth",
        "AtlLineage: sees old=1/v rotated=1/v noauth=1/v other=0/SecurityException",
    ),
    (
        LAST,
        "AtlLineage: sees old=0/SecurityException rotated=0/SecurityException noauth=0/SecurityException other=1/v",
    ),
];

/// The services' line of `old` asking for `rotated`'s type: who asked, how many it sees and why.
const LOGGED: &str = "package com.example.atllineage.old types [\"com.example.atllineage.rotated\"]: 1 of 1 visible {\"signer\"}";

fn package(name: &str) -> String {
    format!("{BASE}.{name}")
}

/// The fixture's sources as package `name`: its manifest's package and its authenticator's account type.
fn copy_as(root: &Path, work: &Path, name: &str) -> Result<PathBuf> {
    let src = work.join(format!("{name}-src"));
    let _ = std::fs::remove_dir_all(&src);
    crate::broadcast::copy_tree(&root.join(FIXTURE), &src)?;
    for (file, key) in [
        ("AndroidManifest.xml", "package"),
        ("res/xml/authenticator.xml", "android:accountType"),
    ] {
        let path = src.join(file);
        let text = std::fs::read_to_string(&path)?;
        let from = format!("{key}=\"{BASE}\"");
        anyhow::ensure!(text.contains(&from), "{}: no {from}", path.display());
        std::fs::write(
            &path,
            text.replace(&from, &format!("{key}=\"{}\"", package(name))),
        )?;
    }
    Ok(src)
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    let rt = Runtime::new(
        root,
        "signing-lineage",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "signing-lineage",
        args.verbose,
    )?;
    let work = rt.out.join("signing-lineage");
    std::fs::create_dir_all(&work)?;
    let old = &rt.apk.signer;
    let key = |name: &str| {
        old.with_keystore(
            &rt.apk.jdk,
            &work.join(format!("{name}.keystore")),
            &format!("CN=ATL lineage {name}"),
        )
    };
    let new = key("new")?;
    let signers = [
        ("old", old.clone()),
        (
            "rotated",
            old.rotated_to(&new, &work.join("auth.lineage"), true)?,
        ),
        (
            "noauth",
            old.rotated_to(&new, &work.join("noauth.lineage"), false)?,
        ),
        (LAST, key("other")?),
    ];
    let mut packages = Vec::new();
    for (name, signer) in &signers {
        packages.push(Package::base(rt.apk.build_signed(
            signer,
            &copy_as(root, &work, name)?,
            &work.join(name),
            &[],
            None,
            None,
            &[],
        )?));
    }
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(package("old")),
        packages,
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    let read = atl_diag::logfiles::read;
    let last = run.log(&package(LAST));
    let start = Instant::now();
    let done_line = |t: &str| t.contains(DONE);
    let done = Wait::log(
        "signing-lineage-done",
        format!("no {DONE:?} line within {LIMIT:?}"),
        LIMIT,
        &last,
        &done_line,
    )
    .every(LOOP_POLL);
    let outcome = until_child(&done, &mut atld);
    let ended = match &outcome {
        Err(Miss::Exited { status, .. }) => Some(status.clone()),
        _ => None,
    };
    if ended.is_none() {
        let _ = atld.kill();
        atld.wait()?;
    }
    let logs = SEES.map(|(name, _)| read(&run.log(&package(name))));
    let (services, atld_text) = (read(&run.log("services")), read(&run.atld_log()));
    if args.verbose {
        println!("---- app logs\n{}", logs.join("\n"));
    }
    let rows = SEES
        .into_iter()
        .zip(&logs)
        .chain([(("services", LOGGED), &services)]);
    let checks: Vec<(&str, bool)> = rows
        .clone()
        .map(|((_, want), log)| (want, log.contains(want)))
        .collect();
    let mut whys = match &outcome {
        Err(late @ Miss::Late { .. }) => stopped_at("signing-lineage", &checks, late),
        _ => checks
            .iter()
            .zip(rows.clone())
            .filter(|((_, ok), _)| !ok)
            .map(|((want, _), ((name, _), _))| format!("{name}: no line {want:?}"))
            .collect(),
    };
    for ((want, ok), ((name, _), log)) in checks.iter().zip(rows) {
        println!(
            "signing-lineage: {} {name}: want {want}",
            if *ok { "pass" } else { "FAIL" }
        );
        if !ok {
            let got = log.lines().find(|l| l.contains("AtlLineage: sees"));
            println!("signing-lineage:      {name}: got  {}", got.unwrap_or("-"));
        }
    }
    if let Some(status) = &ended {
        whys.insert(0, format!("atld exited {status}"));
    }
    if whys.is_empty() {
        println!(
            "signing-lineage: pass ({} checks in {:.1?})",
            checks.len(),
            start.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    // the starvation rule (starvation.rs): a late done line the host starved; a run whose atld exited is never excused
    if ended.is_none() {
        let faults: Vec<Miss> = match &outcome {
            Err(late @ Miss::Late { .. }) => vec![late.clone()],
            _ => whys.iter().cloned().map(Miss::Wrong).collect(),
        };
        if let Some(code) =
            crate::starvation::judge_row("signing-lineage", &faults, &services, &atld_text)
        {
            return Ok(code);
        }
    }
    for (what, text) in [("atld", &atld_text), ("services", &services)] {
        let lines: Vec<&str> = text.lines().collect();
        println!(
            "---- {what} log (last {TAIL})\n{}",
            lines[lines.len().saturating_sub(TAIL)..].join("\n")
        );
    }
    println!("{}", crate::verdict::gate("signing-lineage", &whys));
    Ok(ExitCode::FAILURE)
}
