// SPDX-License-Identifier: AGPL-3.0-or-later
//! The bring-up and end of a run's own display on the target ([`Display`] with `--view`'s server), one for the gate runs (remote.rs `Plan::script`) and `remote play` (play.rs).
//! Scratch files are `$BASE/out/<scratch>/<name>`; what a failed start sends back is the caller's (`logs`).

use super::*;

pub(super) struct Nest<'a> {
    /// The run's name in the script's messages.
    pub tag: &'a str,
    pub scratch: &'a str,
    pub display: Display,
    pub view: Option<&'a View>,
    /// The labwc setup helper's path on the target, a shell word.
    pub setup: String,
    /// Ask the labwc for a client dmabuf import first ([`dmabuf_probe_sh`]).
    pub dmabuf_probe: bool,
    pub render_node: Option<&'a str>,
    /// The shell command run where a start fails, given the log names (relative to `$BASE/out`) of what started.
    pub logs: &'a dyn Fn(&[String]) -> String,
}

impl Nest<'_> {
    /// The script that starts the display and its view server (sets `WL` for a nested labwc), and the log names it writes.
    pub fn start(&self) -> (String, Vec<String>) {
        let mut s = String::new();
        let mut display_logs = Vec::new();
        if self.display.nested() {
            display_logs.push(format!("{}/{LABWC_LOG}", self.scratch));
        }
        let labwc_log = word(&out_path(&format!("{}/{LABWC_LOG}", self.scratch)));
        match self.display {
            // a session's own display: the run script's (remote.rs `session_script`), nothing to start
            Display::Headless | Display::Session => {}
            Display::NestedX11 => {
                s.push_str(&nested_script(
                    self.tag,
                    &word(&out_path(&labwc_dir(self.scratch))),
                    &labwc_log,
                    &(self.logs)(&display_logs),
                ));
                if let Some(View::X0vnc { sock, .. }) = self.view {
                    let log = format!("{}/{X0VNC_LOG}", self.scratch);
                    display_logs.push(log.clone());
                    s.push_str(&x0vnc_script(
                        sock,
                        &word(&out_path(&log)),
                        &(self.logs)(&display_logs),
                    ));
                }
            }
            Display::NestedXvnc => {
                let Some(View::Xvnc { sock, .. }) = self.view else {
                    unreachable!(
                        "Display::NestedXvnc without View::Xvnc: check_view makes the pair"
                    )
                };
                let xvnc_log = format!("{}/{XVNC_LOG}", self.scratch);
                let display_file = format!("{}/{XVNC_DISPLAY}", self.scratch);
                // Xvnc's files first in the list: the nest's own failure paths send the logs of what started before them
                display_logs.push(xvnc_log.clone());
                display_logs.push(display_file.clone());
                s.push_str(&xvnc_nest_script(&XvncNest {
                    tag: self.tag,
                    sock,
                    cfg: &word(&out_path(&labwc_dir(self.scratch))),
                    labwc_log: &labwc_log,
                    xvnc_log: &word(&out_path(&xvnc_log)),
                    display_file: &word(&out_path(&display_file)),
                    logs: &(self.logs)(&display_logs),
                }));
            }
            Display::NestedHeadless => {
                display_logs.push(format!("{}/{LABWC_SETUP_LOG}", self.scratch));
                let setup = self.setup.clone();
                let setup_log = word(&out_path(&format!("{}/{LABWC_SETUP_LOG}", self.scratch)));
                s.push_str(&nested_headless_script(
                    self.tag,
                    SESSION_DIR,
                    &word(&out_path(&labwc_dir(self.scratch))),
                    (&labwc_log, &setup_log),
                    &setup,
                    &(self.logs)(&display_logs),
                    self.render_node,
                ));
                if self.dmabuf_probe {
                    let limit = format!("{}/{HOST_LIMIT_FILE}", self.scratch);
                    let mut logs = display_logs.clone();
                    logs.push(limit.clone());
                    s.push_str(&dmabuf_probe_sh(
                        self.tag,
                        &setup,
                        &setup_log,
                        &word(&out_path(&limit)),
                        &(self.logs)(&logs),
                    ));
                }
                if let Some(&View::Wayvnc { port }) = self.view {
                    // tar --ignore-failed-read: the log may not exist yet on a failure before wayvnc starts
                    let log = format!("{}/{VIEW_LOG}", self.scratch);
                    display_logs.push(log.clone());
                    s.push_str(&view_script(
                        port,
                        &word(&out_path(&log)),
                        &(self.logs)(&display_logs),
                    ));
                }
            }
        }
        (s, display_logs)
    }

    /// The script that ends what [`Nest::start`] started, after the program that used the display.
    pub fn end(&self) -> String {
        let mut s = String::new();
        // the view ends with the run: wayvnc goes before the labwc whose socket it serves; x0vncserver with its socket
        match self.view {
            Some(View::Wayvnc { .. }) if self.display == Display::NestedHeadless => s.push_str(
                "kill -TERM \"$VN\" 2>/dev/null || true\nwait \"$VN\" 2>/dev/null || true\n",
            ),
            Some(View::X0vnc { sock, .. }) if self.display == Display::NestedX11 => {
                s.push_str(&format!(
                    "kill -TERM \"$XV\" 2>/dev/null || true\nwait \"$XV\" 2>/dev/null || true\nrm -f {}\n",
                    sh_quote(sock)
                ))
            }
            _ => {}
        }
        // the labwc setup helper ends first: its devices go with labwc's socket, and the run's labwc log keeps labwc's own end
        if self.display == Display::NestedHeadless {
            s.push_str(
                "kill -TERM \"$HS\" 2>/dev/null || true\nwait \"$HS\" 2>/dev/null || true\n",
            );
        }
        // the nested compositor lives for the run only: its window leaves the target's desktop with it
        if self.display.nested() {
            s.push_str(
                "kill -TERM \"$LW\" 2>/dev/null || true\nwait \"$LW\" 2>/dev/null || true\n",
            );
        }
        // Xvnc is labwc's X server: it goes after the client, so labwc's log keeps its own end
        if let Some(View::Xvnc { sock, .. }) = self.view
            && self.display == Display::NestedXvnc
        {
            s.push_str(&xvnc_end_sh(sock));
        }
        s
    }
}
