// SPDX-License-Identifier: AGPL-3.0-or-later
//! The splash's decisions on plain values: who gets one, colours, icon form and size. Behaviour of ActivityRecord#validateStartingWindowTheme, Shell's SplashscreenContentDrawer and iconloaderlib's BaseIconFactory (android-16.0.0_r1); neither library is in the app-side framework, so only their framework parts (quantizers, AdaptiveIconDrawable) are called.

/// android.graphics.Color.BLACK: the dominant colour of a drawable with no pixel left.
const BLACK: i32 = 0xFF00_0000_u32 as i32;

/// Whether the activity theme gets a starting window. windowNoDisplay is no rule of its own: Theme.NoDisplay is translucent. windowDisablePreview depends on who starts the activity: the services' decision.
pub(super) fn eligible(theme: i32, translucent: bool, floating: bool) -> bool {
    theme != 0 && !translucent && !floating
}

/// The fully opaque pixels of `pixels` and their share. Pixel 0 is never counted, as in AlphaFilterQuantizer's loop.
pub(super) fn opaque(pixels: &[i32]) -> (Vec<i32>, f32) {
    let kept: Vec<i32> = pixels
        .iter()
        .skip(1)
        .copied()
        .filter(|p| alpha(*p) == 255)
        .collect();
    let share = kept.len() as f32 / pixels.len().max(1) as f32;
    (kept, share)
}

/// A drawable's colours: DrawableColorTester's answers.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Colors {
    /// quantized (colour int, population)
    pub swatches: Vec<(i32, i32)>,
    /// share of opaque pixels; a plain colour's alpha
    pub ratio: f32,
}

impl Colors {
    pub(super) fn plain(argb: i32) -> Self {
        Self {
            swatches: vec![(argb, 1)],
            ratio: f32::from(alpha(argb)) / 255.0,
        }
    }

    /// The most populous swatch, the first of equals (Palette.findDominantSwatch).
    fn dominant(&self) -> i32 {
        let first_max = |best: (i32, i32), s: &(i32, i32)| if s.1 > best.1 { *s } else { best };
        self.swatches.iter().fold((BLACK, i32::MIN), first_max).0
    }

    fn grayscale(&self) -> bool {
        self.swatches.iter().all(|(c, _)| {
            let [_, r, g, b] = c.to_be_bytes();
            r == g && g == b
        })
    }
}

/// The window's background: `drawable`'s dominant colour, `system` when under half of it is opaque.
pub(super) fn background(drawable: &Colors, system: i32) -> i32 {
    if drawable.ratio < 0.5 {
        system
    } else {
        drawable.dominant()
    }
}

/// Whether an adaptive app icon is drawn as its foreground alone: no icon background asked for, a plain icon background, and that one close to the window's or grey under a foreground that stands out.
pub(super) fn foreground_alone(
    window: i32,
    icon_background: i32,
    fg: &Colors,
    bg: &Colors,
) -> bool {
    bg.swatches.len() <= 1
        && icon_background == 0
        && (similar(window, bg.dominant()) || (bg.grayscale() && !similar(window, fg.dominant())))
}

/// starting_surface_icon_size, and it times splash_icon_no_background_scale_factor (1.2).
pub(super) const ICON_DP: i32 = 160;
pub(super) const LARGE_ICON_DP: i32 = 192;

/// The size of a foreground drawn alone: enlarged when it covers under splash_icon_enlarge_foreground_threshold of its layer.
pub(super) fn foreground_dp(fg: &Colors) -> i32 {
    if fg.ratio < 0.44 {
        LARGE_ICON_DP
    } else {
        ICON_DP
    }
}

fn alpha(argb: i32) -> u8 {
    argb.to_be_bytes()[0]
}

/// SplashscreenContentDrawer.isRgbSimilarInHsv.
fn similar(a: i32, b: i32) -> bool {
    if a == b {
        return true;
    }
    let (la, lb) = (luminance(a) + 0.05, luminance(b) + 0.05);
    if la.max(lb) / la.min(lb) < 2.0 {
        return true;
    }
    let (x, y) = (hsv(a), hsv(b));
    // AOSP's expression: a hue distance over 180 wraps negative; it is squared below
    let angle = ((x[0] - y[0]).abs() as i32 + 180) % 360 - 180;
    let square = (angle as f32 / 180.0).powi(2) + (x[1] - y[1]).powi(2) + (x[2] - y[2]).powi(2);
    (square / 3.0).sqrt() < 0.1
}

/// Color.luminance: WCAG relative luminance of an sRGB colour.
fn luminance(argb: i32) -> f32 {
    let [_, r, g, b] = argb.to_be_bytes().map(|c| {
        let c = f32::from(c) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Color.colorToHSV: hue in degrees, saturation and value in [0, 1].
fn hsv(argb: i32) -> [f32; 3] {
    let [_, r, g, b] = argb.to_be_bytes().map(|c| f32::from(c) / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let d = max - min;
    if d == 0.0 {
        return [0.0, 0.0, max];
    }
    let sector = if max == r {
        (g - b) / d
    } else if max == g {
        2.0 + (b - r) / d
    } else {
        4.0 + (r - g) / d
    };
    [(sector * 60.0).rem_euclid(360.0), d / max, max]
}

/// Fractions of the 576-unit icon area a visible square and circle may cover (iconloaderlib IconNormalizer).
const SQUARE_AREA: f32 = 375.0 / 576.0;
const CIRCLE_AREA: f32 = 380.0 / 576.0;
/// A pixel is part of the icon above this alpha.
const VISIBLE_ALPHA: u8 = 40;
/// BaseIconFactory.LEGACY_ICON_SCALE: 0.7 of the visible part (2/3) of an adaptive layer.
const LEGACY_SCALE: f32 = 0.7 * 2.0 / 3.0;
/// IconNormalizer.ICON_VISIBLE_AREA_FACTOR: how much of the icon's box the wrapped legacy icon takes.
const VISIBLE_BOX: f32 = 0.92;

/// The insets (x, y; fractions of the layer) that place a legacy icon of `width` pixels per row in the adaptive icon wrapped around it: normalized by its visible area, its aspect kept.
pub(super) fn legacy_insets(pixels: &[i32], width: usize, intrinsic: (i32, i32)) -> (f32, f32) {
    let scale = normalized(pixels, width) * LEGACY_SCALE;
    let (w, h) = (intrinsic.0 as f32, intrinsic.1 as f32);
    let (x, y) = if h > w && w > 0.0 {
        (scale * w / h, scale)
    } else if w > h && h > 0.0 {
        (scale, scale * h / w)
    } else {
        (scale, scale)
    };
    ((1.0 - x) / 2.0, (1.0 - y) / 2.0)
}

/// The margin around the wrapped legacy icon in a box of `px`.
pub(super) fn legacy_margin(px: i32) -> i32 {
    (px as f32 * (1.0 - VISIBLE_BOX) / 2.0).round() as i32
}

/// How far an icon shrinks so that the convex hull of its visible pixels covers a launcher icon's share: nearer a square, less of it.
fn normalized(pixels: &[i32], width: usize) -> f32 {
    let rows: Vec<(f32, f32, f32)> = pixels
        .chunks_exact(width.max(1))
        .enumerate()
        .filter_map(|(y, row)| {
            let seen = |p: &i32| alpha(*p) > VISIBLE_ALPHA;
            Some((
                y as f32,
                row.iter().position(seen)? as f32,
                row.iter().rposition(seen)? as f32,
            ))
        })
        .collect();
    let (Some(top), Some(bottom)) = (rows.first(), rows.last()) else {
        return 1.0;
    };
    let left = hull(rows.iter().map(|r| (r.0, r.1)));
    let right = hull(rows.iter().map(|r| (r.0, -r.2)));
    // per row, both borders' pixels included
    let height = bottom.0 - top.0 + 1.0;
    let hull_area = height - border_sum(&right) - border_sum(&left);
    let min_x = rows.iter().fold(f32::MAX, |m, r| m.min(r.1));
    let max_x = rows.iter().fold(f32::MIN, |m, r| m.max(r.2));
    let by_rect = hull_area / (height * (max_x - min_x + 1.0));
    let circle = std::f32::consts::FRAC_PI_4;
    let allowed = if by_rect < circle {
        CIRCLE_AREA
    } else {
        SQUARE_AREA + (CIRCLE_AREA - SQUARE_AREA) / (1.0 - circle) * (1.0 - by_rect)
    };
    let covered = hull_area / pixels.len() as f32;
    if covered > allowed {
        (allowed / covered).sqrt()
    } else {
        1.0
    }
}

/// The convex border below the (row, x) points, rows ascending.
fn hull(points: impl Iterator<Item = (f32, f32)>) -> Vec<(f32, f32)> {
    let mut chain: Vec<(f32, f32)> = Vec::new();
    for p in points {
        while let [.., a, b] = chain[..] {
            if (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0) > 0.0 {
                break;
            }
            chain.pop();
        }
        chain.push(p);
    }
    chain
}

/// The sum of the border's x over its integer rows.
fn border_sum(chain: &[(f32, f32)]) -> f32 {
    let first = chain.first().map_or(0.0, |p| p.1);
    // rows a+1..=b of one segment: an arithmetic series
    first
        + chain
            .windows(2)
            .map(|s| {
                let (rows, dx) = (s[1].0 - s[0].0, s[1].1 - s[0].1);
                rows * s[0].1 + dx * (rows + 1.0) / 2.0
            })
            .sum::<f32>()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use atl_bridgegen::buildscript::{self, Upstreams};

    use super::*;

    const WHITE: i32 = -1;
    const RED: i32 = 0xFFFF_0000_u32 as i32;
    const BLUE: i32 = 0xFF00_00FF_u32 as i32;

    fn colors(swatches: &[(i32, i32)], ratio: f32) -> Colors {
        Colors {
            swatches: swatches.to_vec(),
            ratio,
        }
    }

    #[test]
    fn a_theme_is_needed_and_must_cover_what_is_behind() {
        assert!(eligible(0x7f01_0001, false, false));
        assert!(!eligible(0, false, false));
        assert!(!eligible(0x7f01_0001, true, false));
        assert!(!eligible(0x7f01_0001, false, true));
    }

    /// What lets [`eligible`] leave windowNoDisplay out: every framework style that sets it is translucent as well.
    #[test]
    fn a_no_display_theme_is_translucent() {
        let checkout = buildscript::checkout(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let values = Upstreams::of(&checkout)
            .unwrap()
            .aosp("frameworks/base/core/res/res/values");
        let on =
            |style: &str, attr: &str| style.contains(&format!("<item name=\"{attr}\">true</item>"));
        let mut found = Vec::new();
        for file in std::fs::read_dir(values).unwrap() {
            let path = file.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.starts_with("themes") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for style in text.split("<style name=\"").skip(1) {
                let style = style.split("</style>").next().unwrap();
                if on(style, "windowNoDisplay") {
                    let name = style.split('"').next().unwrap().to_owned();
                    assert!(on(style, "windowIsTranslucent"), "{name}");
                    found.push(name);
                }
            }
        }
        assert!(found.iter().any(|n| n == "Theme.NoDisplay"), "{found:?}");
    }

    /// A drawable gives its most frequent colour; one opaque pixel short of half gives the system's.
    #[test]
    fn background_is_the_dominant_colour_of_a_mostly_opaque_drawable() {
        assert_eq!(background(&colors(&[(BLUE, 3), (RED, 9)], 0.5), WHITE), RED);
        assert_eq!(background(&colors(&[(RED, 9)], 0.499), WHITE), WHITE);
        assert_eq!(background(&Colors::plain(0x7F00_00FF), WHITE), WHITE);
        assert_eq!(
            background(&Colors::plain(0x8000_00FF_u32 as i32), WHITE),
            0x8000_00FF_u32 as i32
        );
        assert_eq!(background(&colors(&[], 1.0), WHITE), BLACK);
    }

    #[test]
    fn only_fully_opaque_pixels_count_and_never_the_first() {
        assert_eq!(
            opaque(&[RED, RED, 0x7F00_00FF, BLUE]),
            (vec![RED, BLUE], 0.5)
        );
    }

    /// White on white: the icon's own background vanishes into the window's, so only the foreground is drawn.
    #[test]
    fn an_adaptive_icon_loses_a_background_like_the_windows() {
        let (red, white) = (Colors::plain(RED), Colors::plain(WHITE));
        assert!(foreground_alone(WHITE, 0, &red, &white));
        // a grey background under a foreground that stands out from the window
        assert!(foreground_alone(BLUE, 0, &red, &white));
        assert!(!foreground_alone(RED, 0, &red, &white));
        // a coloured one unlike the window, a picture, an icon background of the app's
        assert!(!foreground_alone(WHITE, 0, &red, &Colors::plain(BLUE)));
        assert!(!foreground_alone(
            WHITE,
            0,
            &red,
            &colors(&[(WHITE, 5), (RED, 1)], 1.0)
        ));
        assert!(!foreground_alone(WHITE, RED, &red, &white));
    }

    #[test]
    fn a_sparse_foreground_is_enlarged() {
        assert_eq!(foreground_dp(&colors(&[], 0.439)), 192);
        assert_eq!(foreground_dp(&colors(&[], 0.44)), 160);
    }

    /// A full square may cover 375/576 of the area: sqrt = 0.80687; x 0.7 x 2/3 = 0.37654 of the layer, so (1 - 0.37654) / 2 on each side.
    #[test]
    fn a_square_legacy_icon_is_normalized() {
        let (x, y) = legacy_insets(&[RED; 100], 10, (10, 10));
        assert!((x - 0.311_73).abs() < 1e-4 && x == y, "{x} {y}");
        // half as wide as high: covers all its own box, half the width
        let (x, y) = legacy_insets(&[RED; 50], 5, (5, 10));
        assert!(
            (x - 0.405_86).abs() < 1e-4 && (y - 0.311_73).abs() < 1e-4,
            "{x} {y}"
        );
        assert_eq!(legacy_margin(320), 13);
    }

    /// The hull fills a notch: an L of 7 pixels in 4 x 4 (left column, bottom row) has the hull rows 1, 2, 3, 4 = 10 of 16 pixels, under a circle's share of its box and its area under 380/576: not shrunk.
    #[test]
    fn a_hull_fills_the_gaps() {
        let mut l = [0; 16];
        for i in [0, 4, 8, 12, 13, 14, 15] {
            l[i] = RED;
        }
        assert_eq!(normalized(&l, 4), 1.0);
        // its corners alone, all four: the hull is the full square
        let mut corners = [0; 16];
        for i in [0, 3, 12, 15] {
            corners[i] = RED;
        }
        assert!((normalized(&corners, 4) - 0.806_87).abs() < 1e-4);
    }
}
