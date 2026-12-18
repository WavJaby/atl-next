// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `rgb565` of `xtask test window` (egl-config-choose): the RGB565 fixture (xtask-harness/testdata/rgb565, Main.java), a Java-only ES 2 GLSurfaceView whose config request is exact 5/6/5/0 (cocos2d-x's `setEGLConfigChooser(5, 6, 5, 0, 16, 0)`), so the window's buffers are RGB_565.
//! Sub-gates ([`checks`]): `probe` (the window acked, the fixture read back, the picture settled), `config` (the chosen config is 5/6/5/0: a device lists RGB565 window configs, so the chooser finds one), `readback` (the app's glReadPixels at each probe is the expectation), `composed` (the picture at each probe: the 565 buffer reached the window, by the first of the presenter's tiers that takes RG16: GDK's dmabuf import, the GL import, the memory tier), `present` (no failed present).
//! The expectation is Main.java's PROBES, parsed from the fixture source: one copy. Every probe colour is exact in RGB565, so no tier's rounding shows.

use std::path::Path;
use std::sync::Mutex;

use atl_services_types::display_model::DisplayModel;

use super::capture;
use super::gles2::{composed_check, present_check, readback_check};
use super::{ACK_WAIT, Liveness, Sub, opening_size};
use crate::gles2_fixture::java_probes;
use crate::wait::{Miss, Wait, until};
use crate::wayland_proxy::{Event as ProxyEvent, Proxy};

pub const FIXTURE: &str = "xtask-harness/testdata/rgb565";
const MAIN_JAVA: &str = "java/com/example/atlrgb565/Main.java";
/// Main.java's log tag.
const TAG: &str = "AtlRgb565";
/// The marker: the fixture's surface line (Main.java onSurfaceChanged), logged once the GL surface exists.
pub const MARKER: &str = "AtlRgb565: surface ";
const READBACK_LINE: &str = "AtlRgb565: readback";
const CONFIG_LINE: &str = "AtlRgb565: config ";

/// The probe: the window is acked, the fixture has read back, and its picture has settled (after the app's last present).
pub fn drive(proxy: Proxy, app_log: &Path, probe: &capture::Probe) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    until(&Wait::log(
        "readback",
        "the fixture never read back",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(READBACK_LINE),
    ))?;
    probe.record_settled();
    Ok(Liveness::default())
}

/// The sub-gates; `display` gives the window's opening size, the size the picture must have.
pub fn checks(
    root: &Path,
    app: &str,
    display: DisplayModel,
    liveness: &Result<Liveness, String>,
    seen: &Mutex<capture::Seen>,
) -> Vec<Sub> {
    let (width, height) = opening_size(display);
    let probes = std::fs::read_to_string(root.join(FIXTURE).join(MAIN_JAVA))
        .map(|java| java_probes(&java))
        .unwrap_or_default();
    vec![
        (
            "probe",
            match liveness {
                Ok(_) => Ok("acked, read back, captured".to_owned()),
                Err(e) => Err(e.clone()),
            },
        ),
        ("config", config_check(app)),
        ("readback", readback_check(app, TAG, probes.len())),
        (
            "composed",
            if probes.is_empty() {
                Err(format!("no PROBES rows in {FIXTURE}/{MAIN_JAVA}"))
            } else {
                composed_check(seen, width, height, &probes)
            },
        ),
        ("present", present_check(app)),
    ]
}

/// The chosen config's sizes: exactly `r=5 g=6 b=5 a=0` (depth is the chooser's at-least).
fn config_check(app: &str) -> Result<String, String> {
    let sizes = app
        .lines()
        .find_map(|l| l.split_once(CONFIG_LINE).map(|(_, v)| v.trim()))
        .ok_or_else(|| format!("no `{CONFIG_LINE}` line: the chooser found no config"))?;
    if sizes.starts_with("r=5 g=6 b=5 a=0 ") {
        Ok(format!("`{sizes}`"))
    } else {
        Err(format!("`{sizes}`: not an RGB565 config"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_must_be_565() {
        assert!(config_check("I AtlRgb565: config r=5 g=6 b=5 a=0 depth=16\n").is_ok());
        assert!(config_check("I AtlRgb565: config r=8 g=8 b=8 a=8 depth=16\n").is_err());
        assert!(config_check("").is_err());
    }

    #[test]
    fn fixture_probes_parse() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let java = std::fs::read_to_string(root.join(FIXTURE).join(MAIN_JAVA)).expect("Main.java");
        assert_eq!(
            java_probes(&java),
            [
                (8, 8, 0xff00_00ff),
                (24, 8, 0x00ff_00ff),
                (8, 24, 0x0000_ffff),
                (24, 24, 0xffff_ffff),
                (56, 56, 0x4282_c6ff),
            ]
        );
    }

    /// Every probe colour survives pack -> unpack through RGB565 unchanged (the fixture's premise).
    #[test]
    fn probe_colours_are_565_exact() {
        let exact = |c: u32| {
            let r = ((c >> 24) & 0xff) as u8;
            let g = ((c >> 16) & 0xff) as u8;
            let b = ((c >> 8) & 0xff) as u8;
            let (r5, g6, b5) = (
                (u32::from(r) * 31 + 127) / 255,
                (u32::from(g) * 63 + 127) / 255,
                (u32::from(b) * 31 + 127) / 255,
            );
            ((r5 << 3) | (r5 >> 2)) as u8 == r
                && ((g6 << 2) | (g6 >> 4)) as u8 == g
                && ((b5 << 3) | (b5 >> 2)) as u8 == b
        };
        for want in [
            0xff00_00ff,
            0x00ff_00ff,
            0x0000_ffff,
            0xffff_ffff,
            0x4282_c6ff,
        ] {
            assert!(exact(want), "{want:08x}");
        }
    }
}
