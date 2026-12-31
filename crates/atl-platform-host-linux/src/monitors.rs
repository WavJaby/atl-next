// SPDX-License-Identifier: AGPL-3.0-or-later
//! The desktop's monitors through `wl_output` + `xdg_output` on a connection of its own (GDK exposes no transform), followed for the run. No toolkit: nothing here touches GTK or the environment.
//! Size = the current mode, turned by the transform; scale = mode width / xdg logical width, in the 120ths of `wp_fractional_scale_v1`, which is what an app's window reports for the same monitor.
//! A compositor without `zxdg_output_manager_v1` is refused: `wl_output`'s own scale is an integer, so it cannot name a fractional monitor.

use std::collections::BTreeMap;
use std::sync::mpsc::Sender;

use atl_platform_host_api::{HostError, MmSize, Monitor, MonitorSource, PhysSize, Rotation, Scale};
use wayland_client::protocol::wl_output::{self, Mode, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};

/// `wl_output` 2 adds `done`, which ends each output's set of events (xdg-output 3 ends its own with it too).
const OUTPUT_VERSION: u32 = 4;
const OUTPUT_DONE_SINCE: u32 = 2;
/// `wl_output.release` exists from version 3.
const OUTPUT_RELEASE_SINCE: u32 = 3;
const XDG_OUTPUT_VERSION: u32 = 3;
/// wp_fractional_scale_v1: a preferred scale is a numerator over 120.
const SCALE_STEPS: f64 = 120.0;

/// What the events of one output say.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Head {
    /// the current mode, panel pixels in the panel's natural orientation
    mode: Option<(i32, i32)>,
    millihz: i32,
    /// `wl_output.transform`'s value
    transform: u32,
    size_mm: (i32, i32),
    /// xdg-output's logical size: turned and scaled
    logical: Option<(i32, i32)>,
}

/// The monitor `head` describes; None until it has a mode and a logical size.
fn monitor(head: &Head) -> Option<Monitor> {
    let (width, height) = head.mode?;
    let (logical_width, _) = head.logical?;
    let rotation = Rotation::from_wl_transform(head.transform);
    let (width, height) = if rotation.quarter_turns() % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    };
    let side = |v: i32| u32::try_from(v).ok().filter(|&v| v > 0);
    let (width, height) = (side(width)?, side(height)?);
    let scale = f64::from(width) / f64::from(side(logical_width)?);
    Some(Monitor {
        size: PhysSize { width, height },
        refresh_hz: (head.millihz > 0).then(|| head.millihz as f32 / 1000.0),
        scale: Scale::new((scale * SCALE_STEPS).round() / SCALE_STEPS)?,
        rotation,
        physical_mm: match (side(head.size_mm.0), side(head.size_mm.1)) {
            (Some(width), Some(height)) => Some(MmSize { width, height }),
            _ => None,
        },
    })
}

struct Output {
    output: WlOutput,
    xdg: Option<ZxdgOutputV1>,
    pending: Head,
    /// as of the last `done`
    current: Head,
}

#[derive(Default)]
struct State {
    /// By registry global name, which the compositor hands out in announce order.
    outputs: BTreeMap<u32, Output>,
    manager: Option<ZxdgOutputManagerV1>,
}

impl State {
    fn monitors(&self) -> Vec<Monitor> {
        self.outputs
            .values()
            .filter_map(|o| monitor(&o.current))
            .collect()
    }

    /// Asks for `name`'s xdg-output once the manager and the output are both bound (either global comes first).
    fn watch_logical(&mut self, qh: &QueueHandle<Self>) {
        let Some(manager) = &self.manager else {
            return;
        };
        for (name, o) in &mut self.outputs {
            if o.xdg.is_none() {
                o.xdg = Some(manager.get_xdg_output(&o.output, qh, *name));
            }
        }
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == WlOutput::interface().name {
                    let output = registry.bind::<WlOutput, _, _>(
                        name,
                        version.min(OUTPUT_VERSION),
                        qh,
                        name,
                    );
                    state.outputs.insert(
                        name,
                        Output {
                            output,
                            xdg: None,
                            pending: Head::default(),
                            current: Head::default(),
                        },
                    );
                } else if interface == ZxdgOutputManagerV1::interface().name {
                    state.manager =
                        Some(registry.bind(name, version.min(XDG_OUTPUT_VERSION), qh, ()));
                }
                state.watch_logical(qh);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = state.outputs.remove(&name) {
                    if let Some(xdg) = o.xdg {
                        xdg.destroy();
                    }
                    if o.output.version() >= OUTPUT_RELEASE_SINCE {
                        o.output.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.get_mut(name) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                physical_width,
                physical_height,
                transform,
                ..
            } => {
                o.pending.size_mm = (physical_width, physical_height);
                if let WEnum::Value(t) = transform {
                    o.pending.transform = t.into();
                }
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(Mode::Current) => {
                o.pending.mode = Some((width, height));
                o.pending.millihz = refresh;
            }
            wl_output::Event::Done => o.current = o.pending,
            _ => {}
        }
        if output.version() < OUTPUT_DONE_SINCE {
            o.current = o.pending;
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        xdg: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.get_mut(name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                o.pending.logical = Some((width, height));
                // from version 3 `wl_output.done` applies it, before that xdg-output's own `done`
            }
            zxdg_output_v1::Event::Done if xdg.version() < XDG_OUTPUT_VERSION => {
                o.current = o.pending;
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ZxdgOutputManagerV1);

fn connect() -> Result<(EventQueue<State>, State), HostError> {
    let error = |e: &dyn std::fmt::Display| HostError(e.to_string());
    let conn = Connection::connect_to_env().map_err(|e| error(&e))?;
    let mut queue = conn.new_event_queue();
    conn.display().get_registry(&queue.handle(), ());
    let mut state = State::default();
    // the globals, then the outputs' first events (the xdg-outputs are asked for while the globals arrive)
    for _ in 0..2 {
        queue.roundtrip(&mut state).map_err(|e| error(&e))?;
    }
    if state.manager.is_none() {
        return Err(HostError(format!(
            "the compositor offers no {}",
            ZxdgOutputManagerV1::interface().name
        )));
    }
    Ok((queue, state))
}

/// The desktop's monitors over Wayland.
#[derive(Debug, Default)]
pub struct WaylandMonitors;

impl MonitorSource for WaylandMonitors {
    fn follow(&self, changes: Sender<Vec<Monitor>>) -> Result<Vec<Monitor>, HostError> {
        let (mut queue, mut state) = connect()?;
        let first = state.monitors();
        let mut seen = first.clone();
        std::thread::Builder::new()
            .name("host-monitors".into())
            .spawn(move || {
                loop {
                    // the desktop gone ends the watch; the run's Wayland clients end with it
                    if let Err(e) = queue.blocking_dispatch(&mut state) {
                        tracing::warn!(
                            "atl-platform-host: monitors are not followed any more: {e}"
                        );
                        break;
                    }
                    let now = state.monitors();
                    // a new output counts once it has described itself
                    if now != seen {
                        seen.clone_from(&now);
                        if changes.send(now).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| HostError(format!("monitor thread: {e}")))?;
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(mode: (i32, i32), logical: (i32, i32), transform: u32) -> Head {
        Head {
            mode: Some(mode),
            millihz: 59_940,
            transform,
            size_mm: (302, 189),
            logical: Some(logical),
        }
    }

    /// Hand values. 2880x1800 at 1.6 is logical 1800x1125. 2560x1440 at 1.75 is logical 1463x823: 2560 / 1463 = 1.7498, which is 210/120. 1920x1080 at 1.25 is logical 1536x864, at 2 960x540.
    #[test]
    fn scale_is_the_mode_over_the_logical_size_in_120ths() {
        let scale = |h| monitor(&h).map(|m| m.scale.get());
        assert_eq!(scale(head((2880, 1800), (1800, 1125), 0)), Some(1.6));
        assert_eq!(scale(head((2560, 1440), (1463, 823), 0)), Some(1.75));
        assert_eq!(scale(head((1920, 1080), (1536, 864), 0)), Some(1.25));
        assert_eq!(scale(head((1920, 1080), (960, 540), 0)), Some(2.0));
        assert_eq!(scale(head((1920, 1080), (1920, 1080), 0)), Some(1.0));
    }

    /// A quarter turn (transform 90, value 1) swaps the shown sides; the logical size is already turned; the panel size stays natural.
    #[test]
    fn a_quarter_turn_swaps_the_sides() {
        let m = monitor(&head((2560, 1600), (1000, 1600), 1)).expect("monitor");
        assert_eq!((m.size.width, m.size.height), (1600, 2560));
        assert_eq!((m.scale.get(), m.rotation), (1.6, Rotation::Deg270));
        assert_eq!(
            m.physical_mm,
            Some(MmSize {
                width: 302,
                height: 189
            })
        );
        assert_eq!(m.refresh_hz, Some(59.94));
    }

    #[test]
    fn an_output_without_mode_or_logical_size_is_no_monitor() {
        let full = head((1920, 1080), (1920, 1080), 0);
        assert_eq!(monitor(&Head { mode: None, ..full }), None);
        assert_eq!(
            monitor(&Head {
                logical: None,
                ..full
            }),
            None
        );
    }
}
