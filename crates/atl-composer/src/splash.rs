// SPDX-License-Identifier: AGPL-3.0-or-later
//! The starting window as a scene: the theme's background over the window's content, the app's icon centred on it (SplashScreenView).

use std::sync::Arc;

use atl_compositor::scene::{Content, Quad, Scene};
use atl_libgui_parcel::state::FloatRect;
use atl_platform_ui::PhysSize;
use atl_services_types::compositor_registry::Splash;

/// The splash quads' layer id: below every id the compositor hands out (its ids start at 1), so it names no app layer.
const LAYER: i32 = 0;

/// A Task's starting window, kept until the app's first present so that a resize or scale change repaints it.
pub(crate) struct StartingWindow {
    background: u32,
    /// the icon's PNG and its side in dp
    icon: Option<(Arc<[u8]>, i32)>,
}

impl From<Splash> for StartingWindow {
    fn from(splash: Splash) -> Self {
        Self {
            background: splash.background,
            icon: splash.icon.map(|png| (Arc::from(png), splash.icon_dp)),
        }
    }
}

impl StartingWindow {
    /// The scene for a content of `size` physical pixels at `scale` pixels per dp (1 dp = 1 logical pixel).
    pub(crate) fn scene(&self, size: PhysSize, scale: f64) -> Scene {
        let quad = |content, dst, alpha| Quad {
            layer_id: LAYER,
            name: "Splash Screen".to_owned(),
            content,
            dst,
            clip: None,
            alpha,
        };
        let [a, r, g, b] = self.background.to_be_bytes().map(|c| f32::from(c) / 255.0);
        let whole = FloatRect {
            left: 0.0,
            top: 0.0,
            right: size.width as f32,
            bottom: size.height as f32,
        };
        let mut quads = vec![quad(Content::Color([r, g, b]), whole, a)];
        if let Some((png, dp)) = &self.icon {
            let side = (f64::from(*dp) * scale).round() as f32;
            // whole pixels: the picture is not resampled at its own scale
            let left = ((size.width as f32 - side) / 2.0).floor();
            let top = ((size.height as f32 - side) / 2.0).floor();
            let dst = FloatRect {
                left,
                top,
                right: left + side,
                bottom: top + side,
            };
            quads.push(quad(Content::Image(Arc::clone(png)), dst, 1.0));
        }
        Scene {
            frame: 0,
            layer_stack: 0,
            quads,
        }
    }

    /// The `splash: shown` line's fields.
    pub(crate) fn describe(&self) -> String {
        let (bytes, dp) = self
            .icon
            .as_ref()
            .map_or((0, 0), |(png, dp)| (png.len(), *dp));
        format!(
            "background=#{:08X} icon-dp={dp} icon-bytes={bytes}",
            self.background
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 192 dp icon in the middle of the content: 192 px at scale 1, 384 at 2, and centred anew in a resized window.
    #[test]
    fn the_icon_is_centred_at_every_scale_and_size() {
        let window = StartingWindow::from(Splash {
            background: 0x8020_6090,
            icon_dp: 192,
            icon: Some(vec![1]),
        });
        for ((width, height), scale, want) in [
            ((1440, 900), 1.0, [624.0, 354.0, 816.0, 546.0]),
            ((2880, 1800), 2.0, [1248.0, 708.0, 1632.0, 1092.0]),
            ((801, 600), 1.0, [304.0, 204.0, 496.0, 396.0]),
        ] {
            let scene = window.scene(PhysSize { width, height }, scale);
            let d = &scene.quads[0].dst;
            assert_eq!(
                [d.left, d.top, d.right, d.bottom],
                [0.0, 0.0, width as f32, height as f32]
            );
            assert_eq!(scene.quads[0].alpha, 128.0 / 255.0);
            let d = &scene.quads[1].dst;
            assert_eq!([d.left, d.top, d.right, d.bottom], want);
        }
    }

    #[test]
    fn no_icon_leaves_the_background_alone() {
        let window = StartingWindow::from(Splash {
            background: 0xFF00_0000,
            icon_dp: 160,
            icon: None,
        });
        assert_eq!(
            window
                .scene(
                    PhysSize {
                        width: 10,
                        height: 10
                    },
                    1.0
                )
                .quads
                .len(),
            1
        );
    }
}
