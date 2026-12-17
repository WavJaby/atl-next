// SPDX-License-Identifier: AGPL-3.0-or-later
//! The toplevels a proxied client opened, each with its life as the proxy read it off the wire (wayland_proxy.rs `note_request`): created, first commit with a buffer, every commit, destroyed.
//! The window stage `tasks` judges a process with two Task windows by it. Popups are no toplevels and are not recorded.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// When the proxy read a request, on both clocks the gates compare with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// CLOCK_MONOTONIC ns: orders requests and times gaps.
    pub mono_ns: u64,
    /// Wall clock ms: the app log lines' clock.
    pub wall_ms: u64,
}

/// One toplevel's life.
#[derive(Clone, Debug)]
pub struct Toplevel {
    pub created: Stamp,
    /// Its first commit with a buffer (the window maps) and its window geometry then.
    pub shown: Option<(Stamp, (i32, i32))>,
    pub destroyed: Option<Stamp>,
    /// Every commit from `shown` on, CLOCK_MONOTONIC ns.
    pub commits_ns: Vec<u64>,
}

/// Every toplevel of every connection, in the order of creation.
#[derive(Debug, Default)]
pub struct Toplevels {
    all: Mutex<Vec<Toplevel>>,
}

impl Toplevels {
    pub fn all(&self) -> Vec<Toplevel> {
        self.all.lock().map(|a| a.clone()).unwrap_or_default()
    }

    fn edit<R>(&self, f: impl FnOnce(&mut Vec<Toplevel>) -> R) -> Option<R> {
        self.all.lock().ok().map(|mut a| f(&mut a))
    }
}

/// The ids of one live toplevel: the proxy's "window" is one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Roles {
    pub surface: u32,
    pub xdg_surface: u32,
    pub toplevel: u32,
}

#[derive(Debug)]
struct Live {
    roles: Roles,
    /// Its place in [`Toplevels`].
    index: usize,
    attached: bool,
    geometry: (i32, i32),
}

/// One connection's live toplevels, oldest first.
#[derive(Debug, Default)]
pub struct LiveToplevels {
    record: Arc<Toplevels>,
    /// xdg_surface -> its wl_surface, until a toplevel takes it.
    surfaces: HashMap<u32, u32>,
    live: Vec<Live>,
}

impl LiveToplevels {
    pub fn of(record: Arc<Toplevels>) -> Self {
        Self {
            record,
            ..Self::default()
        }
    }

    pub fn xdg_surface(&mut self, xdg: u32, surface: u32) {
        self.surfaces.insert(xdg, surface);
    }

    pub fn created(&mut self, xdg: u32, toplevel: u32, at: Stamp) {
        let Some(surface) = self.surfaces.remove(&xdg) else {
            return;
        };
        let index = self.record.edit(|all| {
            all.push(Toplevel {
                created: at,
                shown: None,
                destroyed: None,
                commits_ns: Vec::new(),
            });
            all.len() - 1
        });
        self.live.extend(index.map(|index| Live {
            roles: Roles {
                surface,
                xdg_surface: xdg,
                toplevel,
            },
            index,
            attached: false,
            geometry: (0, 0),
        }));
    }

    pub fn attached(&mut self, surface: u32, buffer: bool) {
        for l in self.live.iter_mut().filter(|l| l.roles.surface == surface) {
            l.attached = buffer;
        }
    }

    pub fn geometry(&mut self, xdg: u32, size: (i32, i32)) {
        for l in self.live.iter_mut().filter(|l| l.roles.xdg_surface == xdg) {
            l.geometry = size;
        }
    }

    pub fn committed(&mut self, surface: u32, at: Stamp) {
        let Some(l) = self.live.iter().find(|l| l.roles.surface == surface) else {
            return;
        };
        self.record.edit(|all| {
            let t = &mut all[l.index];
            if l.attached && t.shown.is_none() {
                t.shown = Some((at, l.geometry));
            }
            if t.shown.is_some() {
                t.commits_ns.push(at.mono_ns);
            }
        });
    }

    /// `toplevel` is destroyed: the oldest one left, None when it was the last.
    pub fn destroyed(&mut self, toplevel: u32, at: Stamp) -> Option<Roles> {
        if let Some(i) = self.live.iter().position(|l| l.roles.toplevel == toplevel) {
            let gone = self.live.remove(i);
            self.record.edit(|all| all[gone.index].destroyed = Some(at));
        }
        self.live.first().map(|l| l.roles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Stamp {
        Stamp {
            mono_ns: ms * 1_000_000,
            wall_ms: ms,
        }
    }

    /// Two windows: each shows at its own first buffer commit with its own size, and the oldest left is the second once the first is destroyed.
    #[test]
    fn two_toplevels_keep_their_own_lives() {
        let record = Arc::new(Toplevels::default());
        let mut live = LiveToplevels::of(Arc::clone(&record));
        live.xdg_surface(11, 10);
        live.created(11, 12, at(1));
        live.geometry(11, (80, 60));
        live.committed(10, at(2));
        live.attached(10, true);
        live.committed(10, at(3));
        live.xdg_surface(21, 20);
        live.created(21, 22, at(4));
        live.committed(20, at(5));
        assert_eq!(
            record.all()[1].shown,
            None,
            "the initial commit has no buffer"
        );
        let second = Roles {
            surface: 20,
            xdg_surface: 21,
            toplevel: 22,
        };
        assert_eq!(live.destroyed(12, at(6)), Some(second));
        let all = record.all();
        assert_eq!(all[0].shown, Some((at(3), (80, 60))));
        assert_eq!(all[0].commits_ns, vec![3_000_000]);
        assert_eq!(all[0].destroyed, Some(at(6)));
        assert_eq!(all[1].destroyed, None);
        assert_eq!(live.destroyed(22, at(7)), None);
    }
}
