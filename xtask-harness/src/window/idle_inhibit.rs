// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `idle-inhibit` (brief idle-inhibit): a driven window holds a Wayland idle inhibitor on its own surface (wayland_proxy.rs `donate_frame`), so the compositor's idle notification does not fire while the window lives.
//! Judged on the nested labwc through a second connection outside any security context (labwc's `ext_idle_notifier_v1` is privileged inside one; screencopy.rs connects the same way).
//! Control, before atld starts: a notification with no inhibitor must get `idled`, or the observer or labwc cannot show idleness and the verdict proves nothing.
//! Then, once the window's inhibitor is forwarded: a fresh notification must get no `idled` for 3x [`IDLE_MS`] while the window lives.
//! [`IDLE_MS`] = 2 s, shortest that labwc's idle timer resolves in the control; the watch is 3x so one slipped timer cannot pass it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use atl_wayland_wire::{Arg, Client, op as wire_op};

use super::{Liveness, Sub};
use crate::nested_wayland::NestedCompositor;
use crate::wait::Miss;
use crate::wayland_proxy::{Inhibit, Proxy};

/// Notification timeout (ms); see the module doc.
pub const IDLE_MS: u32 = 2_000;
/// How long the probe waits for the window's inhibitor to be forwarded (its first frame, then the manager's bind).
const HELD_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
/// ext-idle-notify-v1.xml: `ext_idle_notifier_v1.get_idle_notification(id, timeout, seat)` is request 1; `ext_idle_notification_v1.idled` is event 0.
const GET_IDLE_NOTIFICATION: u16 = 1;
const IDLED: u16 = 0;

/// What the stage's probe and control leave for [`checks`].
#[derive(Default)]
pub(super) struct Seen {
    /// The control before the window: its `idled` came (None: not run).
    control: Option<bool>,
    /// The window's connection forwarded its inhibitor ([`Inhibit::held`]).
    held: bool,
    /// The fresh notification's `idled` came within 3x [`IDLE_MS`] while the window ran (None: not run).
    idled: Option<bool>,
}

/// A raw connection to labwc with its seat and `ext_idle_notifier_v1` bound: the notifications it makes are the observer's.
pub(super) struct Observer {
    c: Client,
    seat: u32,
    notifier: u32,
}

impl Observer {
    fn bind(nested: &NestedCompositor) -> Result<Self> {
        let (mut c, registry, globals) = nested.connect()?;
        let mut bind = |iface: &str| -> Result<u32> {
            let &(name, offered) = globals
                .get(iface)
                .with_context(|| format!("labwc has no {iface}"))?;
            let id = c.new_id();
            c.send(
                registry,
                wire_op::REGISTRY_BIND,
                &[
                    Arg::U(name),
                    Arg::S(iface),
                    Arg::U(offered.min(1)),
                    Arg::U(id),
                ],
            );
            Ok(id)
        };
        let seat = bind("wl_seat")?;
        let notifier = bind("ext_idle_notifier_v1")?;
        Ok(Self { c, seat, notifier })
    }

    /// Creates a notification of `timeout_ms` and reads events for up to `within`: true if its `idled` came.
    fn idles_within(&mut self, timeout_ms: u32, within: Duration) -> Result<bool> {
        let notification = self.c.new_id();
        self.c.send(
            self.notifier,
            GET_IDLE_NOTIFICATION,
            &[Arg::U(notification), Arg::U(timeout_ms), Arg::U(self.seat)],
        );
        let deadline = Instant::now() + within;
        loop {
            let idled = self
                .c
                .roundtrip()?
                .iter()
                .any(|(object, opcode, _)| *object == notification && *opcode == IDLED);
            if idled {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(POLL);
        }
    }
}

/// The control, run before atld starts (and before any window's inhibitor can exist): the observer as returned, its notification on the seat with no inhibitor.
pub(super) fn control(nested: &NestedCompositor, seen: &Mutex<Seen>) -> Result<Observer> {
    let mut observer = Observer::bind(nested)?;
    let idled = observer.idles_within(IDLE_MS, Duration::from_millis(3 * u64::from(IDLE_MS)))?;
    if let Ok(mut seen) = seen.lock() {
        seen.control = Some(idled);
    }
    Ok(observer)
}

/// The probe: the gtk probe (the window draws and answers), then the inhibitor is awaited and a fresh notification watched for 3x [`IDLE_MS`].
pub(super) fn drive(
    proxy: Proxy,
    app_log: &std::path::Path,
    mut observer: Observer,
    inhibit: &Inhibit,
    seen: &Mutex<Seen>,
) -> Result<Liveness, Miss> {
    let liveness = super::drive(proxy, app_log)?;
    let until = Instant::now() + HELD_WAIT;
    while !inhibit.held() && Instant::now() < until {
        std::thread::sleep(POLL);
    }
    let held = inhibit.held();
    let idled = observer
        .idles_within(IDLE_MS, Duration::from_millis(3 * u64::from(IDLE_MS)))
        .map_err(|e| Miss::Wrong(format!("the fresh idle notification: {e:#}")))?;
    if let Ok(mut seen) = seen.lock() {
        seen.held = held;
        seen.idled = Some(idled);
    }
    Ok(liveness)
}

/// The sub-gate `idle-inhibit`: the control idled (the probe can see idleness), the window's inhibitor was forwarded, and the fresh notification saw no `idled` while the window ran.
pub(super) fn checks(seen: &Mutex<Seen>) -> Vec<Sub> {
    let verdict = match seen.lock() {
        Ok(seen) => match (seen.control, seen.idled, seen.held) {
            (None, _, _) => Err("the control notification did not run".to_owned()),
            (Some(false), _, _) => Err(
                "the control notification got no idled: labwc does not idle the seat, so the probe proves nothing".to_owned(),
            ),
            (_, Some(true), _) => Err("compositor went idle while the driven window ran".to_owned()),
            (_, None, _) => Err("the fresh idle notification did not run".to_owned()),
            (_, _, false) => Err(
                "the window's connection never forwarded an idle inhibitor (no zwp_idle_inhibit_manager_v1 bound, or no first frame)".to_owned(),
            ),
            _ => Ok(format!(
                "control idled; inhibitor forwarded; no idled in {} ms",
                3 * IDLE_MS
            )),
        },
        Err(_) => Err("the idle probe's state is poisoned".to_owned()),
    };
    vec![("idle-inhibit", verdict)]
}
