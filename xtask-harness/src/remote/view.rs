// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--view`: the viewing ladder of remote-install plan I6, and the VNC servers the run starts on the target.
//! The ladder prefers displays the run owns over the user's live desktop: tier 1 = wayvnc on the run's own headless labwc ([`Display::NestedHeadless`]), tier 2 = a run-owned Xvnc the labwc nests in through wlroots' x11 backend
//! ([`Display::NestedXvnc`], isolated, software rendering: Xvnc has no DRI3), tier 3 = x0vncserver on the X session's display ([`Display::NestedX11`]): it exports the whole X desktop, so it is the last resort.
//! The display probe ([`super::probe_display`]) says whether the target has an X11 session (tier 3 needs one); [`parse_view_probe`] takes the first tier whose server is on the target's PATH, else refuses by name.
//! Only what the target has decides, never its name. Every server binds loopback or a 0600 unix socket in the user's runtime dir, reached through an ssh tunnel.

use anyhow::{Result, bail};

use super::{Display, NESTED_WAIT_S, SESSION_DIR, labwc_on_x, sh_quote, wl_scan};

/// wayvnc's log in a run's scratch dir (`--view`).
pub(super) const VIEW_LOG: &str = "wayvnc.log";
/// x0vncserver's log in a run's scratch dir (`--view` on an X11 nest).
pub(super) const X0VNC_LOG: &str = "x0vncserver.log";
/// Xvnc's log in a run's scratch dir (`--view` on an Xvnc nest).
pub(super) const XVNC_LOG: &str = "xvnc.log";
/// The file Xvnc writes its display number to (`-displayfd`) in a run's scratch dir.
pub(super) const XVNC_DISPLAY: &str = "xvnc.display";

/// Xvnc's screen. 1280x720 is what RI0 measured on QiLai (labwc's x11 output follows the X screen); the app's window maps inside it.
const XVNC_GEOMETRY: &str = "1280x720";

/// wayvnc on the run's own labwc socket `WL` (absolute, set by [`super::nested_headless_script`]), bound to the target's loopback at `port`: never another address, so the port is reached only through the
/// ssh tunnel the run prints. `VN` = its pid; the EXIT trap ends it with the run's labwc, the normal end does too ([`super::Plan::script`]). Exit 5 when wayvnc is gone 2 s on (its log comes back: `logs`).
pub(super) fn view_script(port: u16, log: &str, logs: &str) -> String {
    format!(
        "VNC=$(command -v wayvnc) || {{ echo \"remote view: wayvnc is not on PATH on the target\" >&2; {logs}; exit 5; }}\nenv -i PATH=/usr/local/bin:/usr/bin:/bin HOME=\"$HOME\" XDG_RUNTIME_DIR=\"$NEST_DIR\" WAYLAND_DISPLAY=\"$WL\" \"$VNC\" 127.0.0.1 {port} < /dev/null > {log} 2>&1 &\nVN=$!\ntrap 'kill -TERM \"$VN\" 2>/dev/null; nest_end' EXIT\nsleep 2\nkill -0 \"$VN\" 2>/dev/null || {{ echo \"remote view: wayvnc exited at once (its log comes back with the run)\" >&2; {logs}; exit 5; }}\n"
    )
}

/// x0vncserver on the X display the run's labwc nests in (`XD`, `XA` from [`super::nested_script`]): the whole X desktop, the session's own, for a human. RFB on the unix socket `sock` only (mode 0600 in the
/// user's 0700 runtime dir, TCP off: `-rfbport -1`), so only the ssh user reaches it, through `ssh -L PORT:sock`; no VNC password then. `XV` = its pid; the EXIT trap ends it and the nest on any exit,
/// the normal end does too ([`super::Plan::script`]). Exit 5 when x0vncserver is gone 2 s on (its log comes back: `logs`).
pub(super) fn x0vnc_script(sock: &str, log: &str, logs: &str) -> String {
    let sock = sh_quote(sock);
    format!(
        "XVNC=$(command -v x0vncserver) || {{ echo \"remote view: x0vncserver is not on PATH on the target\" >&2; {logs}; exit 5; }}\nrm -f {sock}\nenv -i PATH=/usr/local/bin:/usr/bin:/bin HOME=\"$HOME\" DISPLAY=\"$XD\" XAUTHORITY=\"$XA\" \"$XVNC\" -rfbport -1 -rfbunixpath {sock} -rfbunixmode 384 -SecurityTypes None < /dev/null > {log} 2>&1 &\nXV=$!\nview_end() {{\n  kill -TERM \"$XV\" 2>/dev/null\n  kill -TERM \"$LW\" 2>/dev/null\n  rm -f {sock}\n}}\ntrap view_end EXIT\ntrap 'exit 129' HUP\ntrap 'exit 130' INT\ntrap 'exit 141' PIPE\ntrap 'exit 143' TERM\nsleep 2\nkill -0 \"$XV\" 2>/dev/null || {{ echo \"remote view: x0vncserver exited at once (its log comes back with the run)\" >&2; {logs}; exit 5; }}\n"
    )
}

/// The files and words of [`xvnc_nest_script`], shell words except `sock` and `tag`.
pub(super) struct XvncNest<'a> {
    pub tag: &'a str,
    /// The unix socket Xvnc serves RFB on (unquoted).
    pub sock: &'a str,
    /// The nested labwc's config dir and log.
    pub cfg: &'a str,
    pub labwc_log: &'a str,
    pub xvnc_log: &'a str,
    /// Where `-displayfd` writes the display number.
    pub display_file: &'a str,
    /// [`super::tar_sh`] of the logs started so far, sent where the nest fails.
    pub logs: &'a str,
}

/// The run's own X server and the labwc on it, instead of the target's X11 session ([`super::nested_script`] with the X server the run starts): Xvnc on a display of its own (`-displayfd`, no TCP, RFB on `sock` at mode 0600, no VNC
/// password: only the ssh user reaches the socket), then labwc on wlroots' x11 backend in a private runtime dir `$WL_DIR/atl-nest-$$`, so a Wayland socket the target's session has is never shadowed. Sets `XV`, `LW` (pids), `WL` (labwc's socket, absolute),
/// `WL_DIR` (the private dir). The EXIT trap ends labwc, then Xvnc, and removes the socket and the dir on any exit; the normal end ends them in the same order ([`xvnc_end_sh`]). Exit 5 when Xvnc is missing or gives no display, or labwc gives no
/// socket, each within [`NESTED_WAIT_S`]; the logs come back then.
pub(super) fn xvnc_nest_script(n: &XvncNest) -> String {
    let XvncNest {
        tag,
        sock,
        cfg,
        labwc_log,
        xvnc_log,
        display_file,
        logs,
    } = n;
    let sock = sh_quote(sock);
    let wl = wl_scan(SESSION_DIR);
    let labwc = labwc_on_x(tag, cfg, labwc_log, logs);
    format!(
        "{wl}NEST_DIR=\"$WL_DIR/atl-nest-$$\"\nXV=\"\"\nLW=\"\"\nxvnc_down() {{\n  [ -z \"$LW\" ] || kill -TERM \"$LW\" 2>/dev/null\n  [ -z \"$XV\" ] || kill -TERM \"$XV\" 2>/dev/null\n  rm -f {sock}\n  rm -rf \"$NEST_DIR\"\n}}\ntrap xvnc_down EXIT\ntrap 'exit 129' HUP\ntrap 'exit 130' INT\ntrap 'exit 141' PIPE\ntrap 'exit 143' TERM\nmkdir -m 700 \"$NEST_DIR\" || exit 5\nXVNC=$(command -v Xvnc) || {{ echo \"remote run {tag}: Xvnc is not on PATH on the target\" >&2; exit 5; }}\nrm -f {sock}\n: > {display_file}\nenv -i PATH=/usr/local/bin:/usr/bin:/bin HOME=\"$HOME\" \"$XVNC\" -displayfd 9 -geometry {XVNC_GEOMETRY} -depth 24 -SecurityTypes None -rfbport -1 -rfbunixpath {sock} -rfbunixmode 0600 -nolisten tcp < /dev/null > {xvnc_log} 2>&1 9> {display_file} &\nXV=$!\ni=0\nwhile [ ! -s {display_file} ] && [ \"$i\" -lt {NESTED_WAIT_S} ]; do\n  kill -0 \"$XV\" 2>/dev/null || break\n  sleep 1\n  i=$((i + 1))\ndone\n[ -s {display_file} ] || {{ echo \"remote run {tag}: Xvnc gave no display within {NESTED_WAIT_S} s (its log comes back with the run)\" >&2; {logs}; exit 5; }}\nXD=\":$(tr -d '\\n' < {display_file})\"\nXA=\"\"\nWL_DIR=\"$NEST_DIR\"\n{labwc}WL=\"$NEST_DIR/$WL\"\n"
    )
}

/// The normal end of [`xvnc_nest_script`]'s servers, after the labwc is gone (labwc is Xvnc's client): Xvnc ends and is waited for, so its log is whole before the tar, its socket removed.
pub(super) fn xvnc_end_sh(sock: &str) -> String {
    format!(
        "kill -TERM \"$XV\" 2>/dev/null || true\nwait \"$XV\" 2>/dev/null || true\nrm -f {}\n",
        sh_quote(sock)
    )
}

/// `--view`'s server, picked by the target ([`parse_view_probe`]): what serves the window and how the ssh user reaches it. One variant per tier of the ladder; [`View::display`] is the display it needs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum View {
    /// Tier 1: wayvnc on the run's own headless labwc ([`Display::NestedHeadless`], [`view_script`]), bound to the target's loopback `port`.
    Wayvnc { port: u16 },
    /// Tier 2: Xvnc, started by the run, with the labwc nested in it ([`Display::NestedXvnc`], [`xvnc_nest_script`]), on the unix socket `sock`; `port` = the local end of the tunnel. Isolated from the target's sessions.
    Xvnc { port: u16, sock: String },
    /// Tier 3, last resort: x0vncserver on the X display an X11 nest runs in ([`Display::NestedX11`], [`x0vnc_script`]), on the unix socket `sock`; `port` = the local end of the tunnel. It exports the whole X desktop, the user's live session.
    X0vnc { port: u16, sock: String },
}

impl View {
    /// The display the run needs for this server.
    pub fn display(&self) -> Display {
        match self {
            View::Wayvnc { .. } => Display::NestedHeadless,
            View::Xvnc { .. } => Display::NestedXvnc,
            View::X0vnc { .. } => Display::NestedX11,
        }
    }

    /// The lines command `cmd` prints: what serves, the tunnel to keep open (`host` = the ssh alias), how to connect.
    pub fn lines(&self, cmd: &str, host: &str) -> [String; 2] {
        match self {
            View::Wayvnc { port } => [
                format!(
                    "remote {cmd}: view: tier 1, wayvnc on the target's loopback 127.0.0.1:{port} for this run; the tunnel, in another shell and kept open: ssh -N -L {port}:127.0.0.1:{port} {host}"
                ),
                format!(
                    "remote {cmd}: view: connect a VNC client to localhost:{port} while the tunnel is up (no password: only the target's loopback serves it)"
                ),
            ],
            View::Xvnc { port, sock } => [
                format!(
                    "remote {cmd}: view: tier 2, Xvnc started by the run, the window in a labwc nested in it (software rendering), at unix socket {sock} for this run; the tunnel, in another shell and kept open: ssh -N -L {port}:{sock} {host}"
                ),
                format!(
                    "remote {cmd}: view: connect a VNC client to localhost:{port} while the tunnel is up (no password: the socket is 0600 in the ssh user's runtime dir)"
                ),
            ],
            View::X0vnc { port, sock } => [
                format!(
                    "remote {cmd}: view: tier 3 (last resort), x0vncserver on the target's X display: the WHOLE X desktop, the user's live session, not only the window, at unix socket {sock} for this run; the tunnel, in another shell and kept open: ssh -N -L {port}:{sock} {host}"
                ),
                format!(
                    "remote {cmd}: view: connect a VNC client to localhost:{port} while the tunnel is up (no password: the socket is 0600 in the ssh user's runtime dir)"
                ),
            ],
        }
    }
}

/// The servers of the ladder, by the binary the probe looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Server {
    Wayvnc,
    Xvnc,
    X0vnc,
}

impl Server {
    const ALL: [Server; 3] = [Server::Wayvnc, Server::Xvnc, Server::X0vnc];

    /// The word [`view_probe_script`] prints for it and the binary it names.
    fn binary(self) -> &'static str {
        match self {
            Server::Wayvnc => "wayvnc",
            Server::Xvnc => "Xvnc",
            Server::X0vnc => "x0vncserver",
        }
    }
}

/// The `--view` check ([`super::Host::check_view`]), read only: the user's runtime dir, then each server of the ladder that the target has, in ladder order. wayvnc and x0vncserver count when on PATH; Xvnc only when its `-help` lists
/// the `rfbunixpath` parameter (TigerVNC's: an Xvnc without it, such as TightVNC's, cannot serve the socket the run needs). TigerVNC 1.16 prints it as `  rfbunixpath    - ...`, older ones as `-rfbunixpath`: match the name, not the dash (the dash match sent QiLai, TigerVNC 1.16.1, to the whole-desktop tier). One line, `<dir> <binary>...`.
pub(super) fn view_probe_script() -> String {
    format!(
        "printf '%s' {SESSION_DIR}\ncommand -v wayvnc >/dev/null 2>&1 && printf ' %s' wayvnc\nif command -v Xvnc >/dev/null 2>&1 && Xvnc -help 2>&1 | grep -q rfbunixpath; then printf ' %s' Xvnc; fi\ncommand -v x0vncserver >/dev/null 2>&1 && printf ' %s' x0vncserver\necho\n"
    )
}

/// Reads [`view_probe_script`]'s line into the server of the ladder for `display` (the display probe's answer), on local `port`: the first tier the target has -- tier 1 wayvnc (the run's own headless labwc),
/// tier 2 Xvnc (a run-owned X server), tier 3 x0vncserver, only when `display` is an X11 session ([`Display::NestedX11`]) and last because it exports the whole live desktop. Every tier but 3 needs no X11 session; a chosen server's
/// [`View::display`] replaces `display`. The unix sockets are named by `run` (this run-apk's pid, so runs never share one).
/// Refuses by name when none is there (the run installs nothing), and a display no server serves (the session's own: the window is already on its screen).
pub(super) fn parse_view_probe(display: Display, out: &str, port: u16, run: u32) -> Result<View> {
    let tiers: &[Server] = match display {
        Display::NestedHeadless => &[Server::Wayvnc, Server::Xvnc],
        Display::NestedX11 => &[Server::Wayvnc, Server::Xvnc, Server::X0vnc],
        Display::NestedXvnc => &[Server::Xvnc],
        Display::Session | Display::Headless => bail!(
            "remote --view: the window is on the target's own session (or no display); --view serves the run's own headless labwc, a labwc nested in an Xvnc the run starts, or the X display an X11 nest runs in"
        ),
    };
    let line = out.lines().next().unwrap_or_default().trim();
    let mut words = line.split_whitespace();
    let dir = words.next().filter(|d| d.starts_with('/'));
    let have: Vec<&str> = words.collect();
    let known = |w: &str| Server::ALL.iter().any(|s| s.binary() == w);
    let Some(dir) = dir.filter(|_| have.iter().all(|w| known(w))) else {
        bail!("view probe: unexpected answer {line:?}")
    };
    let sock = format!("{dir}/atl-view-{run}.sock");
    match tiers.iter().find(|s| have.contains(&s.binary())) {
        Some(Server::Wayvnc) => Ok(View::Wayvnc { port }),
        Some(Server::X0vnc) => Ok(View::X0vnc { port, sock }),
        Some(Server::Xvnc) => Ok(View::Xvnc { port, sock }),
        None => {
            let names: Vec<&str> = tiers.iter().map(|s| s.binary()).collect();
            bail!(
                "remote --view: none of {} is on PATH on the target (Xvnc: with -rfbunixpath); the run installs nothing there",
                names.join(", ")
            )
        }
    }
}
