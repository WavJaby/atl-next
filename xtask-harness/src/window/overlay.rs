// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `overlay`: the debug overlay's chord (Right Shift + F12, composer input/mod.rs publish()). The first chord paints the window's overlay (`diag: first painted overlay`), the second clears it (`diag: first cleared overlay`); the app never gets the chord's F12 (`key 142` in its log).
//! The composer runs in the app's process, so its diag lines are in the app log (composer.rs reads them there), not atld's. Keys go in through the proxy into the window's keyboard, so the chord is judged where the desktop sees it. Right Shift must reach the app first: without that, an absent F12 proves nothing about the chord.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::{ACK_WAIT, DRAW_LINE, INPUT_SETTLE, Liveness, Sub};
use crate::atld_run::ApkTools;
use crate::wait::{Miss, Wait, until};
use crate::wayland_proxy::Proxy;

/// evdev codes the chord reads (atl-composer overlay.rs `CHORD_MODIFIER`, `CHORD_KEY`): Right Shift, F12.
const SHIFT_RIGHT: u32 = 54;
const F12: u32 = 88;
/// The fixture's log lines (Main.java onKeyDown/onKeyUp): Android keycodes KEYCODE_SHIFT_RIGHT, KEYCODE_F12.
const SHIFT_DOWN: &str = "key 60 down";
const F12_LINE: &str = "key 142 ";
/// The composer's first-count diag lines (atl-composer overlay.rs `OVERLAY_API`, `PAINTED`, `CLEARED`).
const PAINTED_LINE: &str = "diag: first painted overlay";
const CLEARED_LINE: &str = "diag: first cleared overlay";
/// The window's keyboard focus lines (atl-platform-ui).
const FOCUS_LOST: &str = "atl-platform-ui: focus false";
const FOCUS_GAINED: &str = "atl-platform-ui: focus true";
/// The composer's usage line (atl-composer overlay.rs `record_usage`): one per answered ask while the overlay is visible.
const USAGE_LINE: &str = "diag: overlay usage ";
/// The peer app: the fixture under this package, another uid. Its RAM is in the `background` scope and not in `app`.
pub(super) const PEER: &str = "com.example.atloverlay.peer";
/// The watch cap: the peer's start (install, launch: ~10 s on WSL), its readings, the clear chord.
pub(super) const WINDOW_MS: u64 = 60_000;

/// One scope of a usage line: cores in use (`cpu=`; None while the rate waits for a second sample), RAM in MiB (`ram=`), GPU (`gpu=`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Scope {
    cpu: Option<f64>,
    ram: i64,
    gpu: GpuUse,
}

/// The `gpu=` token (composer overlay.rs `scope_log`): the busiest engine's percent of its capacity, or why there is none.
#[derive(Debug, Clone, Copy, PartialEq)]
enum GpuUse {
    Percent(f64),
    Waiting,
    NoFd,
    NoEngines,
    Refused,
}

/// One usage line: the `app`, `atl` and `background` scopes.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reading {
    app: Scope,
    atl: Scope,
    background: Scope,
}

/// The usage lines of `log`, in order; None for a line whose numbers do not parse (a `-` CPU rate, a missing scope).
fn readings(log: &str) -> Vec<Option<Reading>> {
    log.lines()
        .filter_map(|l| l.split_once(USAGE_LINE))
        .map(|(_, rest)| reading(rest))
        .collect()
}

fn reading(line: &str) -> Option<Reading> {
    let mut parts = line.split(" | ");
    let (app, atl, background) = (parts.next()?, parts.next()?, parts.next()?);
    Some(Reading {
        app: scope(app)?,
        atl: scope(atl)?,
        background: scope(background)?,
    })
}

/// `<name> cpu=<cores|-> ram=<MiB> gpu=<percent|-|nofd|noengines|refused>`; `-` is a rate still waiting for its second sample, a malformed number is None.
fn scope(part: &str) -> Option<Scope> {
    let (mut cpu, mut ram, mut gpu) = (None, None, None);
    for token in part.split_whitespace() {
        if let Some(v) = token.strip_prefix("cpu=") {
            cpu = Some(match v {
                "-" => None,
                _ => Some(v.parse::<f64>().ok()?),
            });
        } else if let Some(v) = token.strip_prefix("ram=") {
            ram = v.parse::<i64>().ok();
        } else if let Some(v) = token.strip_prefix("gpu=") {
            gpu = Some(match v {
                "-" => GpuUse::Waiting,
                "nofd" => GpuUse::NoFd,
                "noengines" => GpuUse::NoEngines,
                "refused" => GpuUse::Refused,
                _ => GpuUse::Percent(v.parse::<f64>().ok()?),
            });
        }
    }
    Some(Scope {
        cpu: cpu?,
        ram: ram?,
        gpu: gpu?,
    })
}

/// Every reading parses; `atl` holds atld's own process, so its RAM is above 0 in every reading; at least one reading has an `atl` CPU rate (the cgroup `cpu` is on: without it every scope's CPU is n/a).
/// The three scopes partition the run, so none is nested in another; the partition itself is judged by the atl-services-types `usage` unit tests, the log holds three numbers per scope.
/// The app's GPU: at least one rate, unless every reading says `nofd` (a host without DRM fdinfo, WSL's /dev/dxg).
fn scopes_hold(rs: &[Option<Reading>]) -> Result<String, String> {
    if rs.is_empty() {
        return Err("no `overlay usage` line in the app log".to_owned());
    }
    for (i, r) in rs.iter().enumerate() {
        let Some(r) = r else {
            return Err(format!("usage line {i} has a malformed number"));
        };
        if r.atl.ram <= 0 {
            return Err(format!(
                "usage line {i}: atl RAM is 0 (atld's own process is in it): {r:?}"
            ));
        }
    }
    if !rs.iter().flatten().any(|r| r.atl.cpu.is_some()) {
        return Err("no usage line has an atl CPU rate yet".to_owned());
    }
    let app_gpu: Vec<GpuUse> = rs.iter().flatten().map(|r| r.app.gpu).collect();
    let no_fd = app_gpu.iter().all(|g| *g == GpuUse::NoFd);
    let rated = app_gpu
        .iter()
        .filter(|g| matches!(g, GpuUse::Percent(_)))
        .count();
    if !no_fd && rated == 0 {
        return Err("no usage line has an app GPU rate yet (the host reads DRM fdinfo)".to_owned());
    }
    let gpu = if no_fd {
        "no DRM fdinfo on this host".to_owned()
    } else {
        format!("rate in {rated} readings")
    };
    Ok(format!(
        "{} readings: atl RAM above 0 and an atl CPU rate; app GPU {gpu}",
        rs.len()
    ))
}

/// From the first reading (before the peer) to the last (overlay still up): the RAM in `background` rises by at least half the app's own. The peer is the same app, so its footprint is comparable;
/// the run's own drift is far below that, so a peer that never started fails, and so does one counted into `app`.
fn peer_scope(rs: &[Option<Reading>]) -> Result<String, String> {
    let (Some(Some(first)), Some(Some(last))) = (rs.first(), rs.last()) else {
        return Err("no readings around the peer's start".to_owned());
    };
    let rise = last.background.ram - first.background.ram;
    let floor = first.app.ram / 2;
    if rise < floor {
        return Err(format!(
            "background RAM rose {rise} MiB after the peer started, under {floor} MiB (half the app's)"
        ));
    }
    Ok(format!(
        "background RAM +{rise} MiB after the peer started (floor {floor} MiB)"
    ))
}

/// The peer app: the fixture built again under [`PEER`], so a second uid holds RAM in the run (the fixture's package renamed in its manifest).
pub(super) fn peer_apk(
    apk: &ApkTools,
    fixture: &Path,
    fixture_package: &str,
    work: &Path,
) -> Result<PathBuf> {
    let src = work.join("peer-src");
    let _ = std::fs::remove_dir_all(&src);
    crate::broadcast::copy_tree(fixture, &src)?;
    let manifest = src.join("AndroidManifest.xml");
    let text = std::fs::read_to_string(&manifest)?;
    // relative class names (`.Main`) would resolve under PEER, where no class is: they keep the fixture's package, where the classes are
    let renamed = text
        .replace(
            &format!("package=\"{fixture_package}\""),
            &format!("package=\"{PEER}\""),
        )
        .replace(
            "android:name=\".",
            &format!("android:name=\"{fixture_package}."),
        );
    anyhow::ensure!(
        renamed != text,
        "{}: package not renamed",
        manifest.display()
    );
    std::fs::write(&manifest, renamed)?;
    apk.build(&src, &work.join("peer-apk"), &[], None, None)
}

/// The probe: the window draws and is presented, Right Shift reaches the app, then the chord twice; the peer starts while the overlay is up. Each step waits for its own line.
pub(super) fn drive(
    proxy: Proxy,
    app_log: &Path,
    control: &dyn Fn(&str) -> Result<String>,
    fixture_package: &str,
) -> Result<Liveness, Miss> {
    until(&Wait::log(
        "draw",
        "the fixture never drew",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(DRAW_LINE),
    ))?;
    super::await_presented(app_log)?;
    std::thread::sleep(INPUT_SETTLE);
    proxy
        .inject_key(SHIFT_RIGHT, true)
        .map_err(|e| e.to_string())?;
    until(&Wait::log(
        "shift",
        "Right Shift never reached the app",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(SHIFT_DOWN),
    ))?;
    chord(&proxy)?;
    until(&Wait::log(
        "painted",
        "the chord never painted the overlay",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(PAINTED_LINE),
    ))?;
    until(&Wait::log(
        "usage",
        "no usage line after the chord painted",
        ACK_WAIT,
        app_log,
        &|t: &str| !readings(t).is_empty(),
    ))?;
    // the class keeps the fixture's package ([`peer_apk`])
    let started = control(&format!("start {PEER}/{fixture_package}.Main"))
        .map_err(|e| Miss::Wrong(e.to_string()))?;
    // `ok <am's last line>` (atld `am_start`)
    if !started.starts_with("ok") {
        return Err(Miss::Wrong(format!(
            "atld refused the peer's start: {started}"
        )));
    }
    // the peer's window takes the keyboard focus as it maps, which can be after its RAM shows: wait for both
    until(&Wait::log(
        "peer",
        "the peer's RAM never reached the all scope, or its window never took the focus",
        ACK_WAIT,
        app_log,
        &|t: &str| {
            let rs = readings(t);
            t.contains(FOCUS_LOST) && rs.len() >= 2 && peer_scope(&rs).is_ok()
        },
    ))?;
    proxy.inject_keyboard_enter().map_err(|e| e.to_string())?;
    until(&Wait::log(
        "refocus",
        "the window never took the keyboard focus back",
        ACK_WAIT,
        app_log,
        &|t: &str| {
            t.split_once(FOCUS_LOST)
                .is_some_and(|(_, after)| after.contains(FOCUS_GAINED))
        },
    ))?;
    // the leave released Right Shift: press it again
    for pressed in [false, true] {
        proxy
            .inject_key(SHIFT_RIGHT, pressed)
            .map_err(|e| e.to_string())?;
    }
    chord(&proxy)?;
    until(&Wait::log(
        "cleared",
        "the chord never cleared the overlay",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(CLEARED_LINE),
    ))?;
    proxy
        .inject_key(SHIFT_RIGHT, false)
        .map_err(|e| e.to_string())?;
    Ok(Liveness::default())
}

/// F12 pressed and released with Right Shift held: the press toggles, the release must not (a second toggle would show as painted, cleared, painted).
fn chord(proxy: &Proxy) -> Result<(), Miss> {
    proxy.inject_key(F12, true).map_err(|e| e.to_string())?;
    proxy.inject_key(F12, false).map_err(|e| e.to_string())?;
    Ok(())
}

/// The sub-gates `overlay` (the first chord painted, the second cleared, in that order; the app saw Right Shift and no F12), `scopes` (atl holds atld's RAM and a CPU rate) and `peer` (the second app's RAM lands in `background`, not `app`).
pub(super) fn checks(app: &str) -> Vec<Sub> {
    let verdict = match (app.find(PAINTED_LINE), app.find(CLEARED_LINE)) {
        (None, _) => Err("no `first painted overlay` in the app log".to_owned()),
        (Some(_), None) => Err("no `first cleared overlay` in the app log".to_owned()),
        (Some(p), Some(c)) if c < p => Err("the overlay cleared before it painted".to_owned()),
        _ if !app.contains(SHIFT_DOWN) => {
            Err("Right Shift never reached the app: the probe proves nothing".to_owned())
        }
        _ if app.contains(F12_LINE) => Err("the app got the chord's F12 (`key 142`)".to_owned()),
        _ => Ok("painted, then cleared; the app saw Right Shift and no F12".to_owned()),
    };
    let rs = readings(app);
    vec![
        ("overlay", verdict),
        ("scopes", scopes_hold(&rs)),
        ("peer", peer_scope(&rs)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAINT_THEN_CLEAR: &str = "key 60 down\ndiag: first painted overlay 1 at=1.000\ndiag: first cleared overlay 1 at=2.000\n";

    #[test]
    fn paint_then_clear_without_f12_passes() {
        let v = checks(PAINT_THEN_CLEAR);
        assert!(v[0].1.is_ok(), "{:?}", v[0].1);
    }

    #[test]
    fn f12_in_the_app_fails() {
        let v = checks(&format!("{PAINT_THEN_CLEAR}key 142 down\n"));
        assert!(v[0].1.is_err(), "{:?}", v[0].1);
    }

    #[test]
    fn cleared_before_painted_fails() {
        let log = "key 60 down\ndiag: first cleared overlay 1 at=1.000\ndiag: first painted overlay 1 at=2.000\n";
        let v = checks(log);
        assert!(v[0].1.is_err(), "{:?}", v[0].1);
    }

    /// One usage line: app and atl fixed, `background` RAM as given; no DRM fdinfo (`nofd`) unless `app_gpu` says.
    fn usage_with(app_gpu: &str, app_ram: i64, background_ram: i64) -> String {
        format!(
            "diag: overlay usage app cpu=0.010 ram={app_ram} gpu={app_gpu} | atl cpu=0.020 ram=50 gpu=nofd | background cpu=0.500 ram={background_ram} gpu=nofd\n"
        )
    }

    fn usage(app_ram: i64, background_ram: i64) -> String {
        usage_with("nofd", app_ram, background_ram)
    }

    /// The app's GPU token decides: a rate passes; `noengines` on a host that reads DRM fdinfo fails; `nofd` everywhere passes (WSL).
    #[test]
    fn app_gpu_rate_is_required_where_fdinfo_is_read() {
        let v = checks(&format!(
            "{}{}",
            usage_with("12.500", 100, 200),
            usage(101, 310)
        ));
        assert!(v[1].1.is_ok(), "{:?}", v[1].1);
        let v = checks(&format!(
            "{}{}",
            usage_with("noengines", 100, 200),
            usage_with("-", 101, 310)
        ));
        assert!(v[1].1.is_err(), "{:?}", v[1].1);
        let v = checks(&format!(
            "{}{}",
            usage_with("-", 100, 200),
            usage_with("8.000", 101, 310)
        ));
        assert!(v[1].1.is_ok(), "{:?}", v[1].1);
    }

    #[test]
    fn a_malformed_gpu_token_fails_the_scopes_check() {
        let v = checks(&format!("{}{}", usage_with("x", 100, 200), usage(101, 310)));
        assert!(v[1].1.is_err(), "{:?}", v[1].1);
    }

    #[test]
    fn scopes_pass_with_atl_ram_and_cpu() {
        let v = checks(&format!("{}{}", usage(100, 200), usage(101, 310)));
        assert!(v[1].1.is_ok(), "{:?}", v[1].1);
    }

    /// atl holds atld's own process: a line with no atl RAM fails, whatever the other scopes say.
    #[test]
    fn an_empty_atl_fails_the_scopes_check() {
        let v = checks(&format!(
            "{}diag: overlay usage app cpu=0.010 ram=100 gpu=nofd | atl cpu=0.020 ram=0 gpu=nofd | background cpu=0.500 ram=200 gpu=nofd\n",
            usage(100, 200)
        ));
        assert!(v[1].1.is_err(), "{:?}", v[1].1);
    }

    /// Without any atl CPU rate the cgroup `cpu` is off on this host: the scopes check says so.
    #[test]
    fn no_atl_cpu_rate_fails_the_scopes_check() {
        let v = checks(
            "diag: overlay usage app cpu=- ram=100 gpu=nofd | atl cpu=- ram=50 gpu=nofd | background cpu=- ram=200 gpu=nofd\n",
        );
        assert!(v[1].1.is_err(), "{:?}", v[1].1);
    }

    #[test]
    fn unreadable_usage_line_fails_the_scopes_check() {
        let v = checks(&format!(
            "{}diag: overlay usage app cpu=x ram=100 gpu=nofd | atl cpu=0.020 ram=50 gpu=nofd | background cpu=0.500 ram=200 gpu=nofd\n",
            usage(100, 200)
        ));
        assert!(v[1].1.is_err(), "{:?}", v[1].1);
    }

    #[test]
    fn waiting_rate_is_not_a_failure() {
        let v = checks(&format!(
            "diag: overlay usage app cpu=- ram=100 gpu=- | atl cpu=- ram=50 gpu=nofd | background cpu=- ram=200 gpu=nofd\n{}",
            usage_with("3.000", 100, 310)
        ));
        assert!(v[1].1.is_ok(), "{:?}", v[1].1);
    }

    /// A refused peer start: only the run's own drift (the numbers of the run that passed on it).
    #[test]
    fn drift_without_the_peer_fails_the_peer_check() {
        let v = checks(&format!("{}{}", usage(271, 646), usage(281, 692)));
        assert!(v[2].1.is_err(), "{:?}", v[2].1);
    }

    #[test]
    fn peer_rise_in_background_passes() {
        let v = checks(&format!("{}{}", usage(100, 200), usage(101, 310)));
        assert!(v[2].1.is_ok(), "{:?}", v[2].1);
    }

    /// The peer's RAM counted into `app`: app rises by 190 MiB, background stays flat, so the peer check fails.
    #[test]
    fn peer_rise_in_app_fails() {
        let v = checks(&format!("{}{}", usage(100, 200), usage(290, 200)));
        assert!(v[2].1.is_err(), "{:?}", v[2].1);
    }

    #[test]
    fn no_shift_probe_fails() {
        let v = checks(
            "diag: first painted overlay 1 at=1.000\ndiag: first cleared overlay 1 at=2.000\n",
        );
        assert!(v[0].1.is_err(), "{:?}", v[0].1);
    }
}
