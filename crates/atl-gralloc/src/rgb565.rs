// SPDX-License-Identifier: AGPL-3.0-or-later
//! `RGB_565` pixels (DRM_FORMAT_RGB565: one little-endian 16-bit word, R in bits 15..11, G in 10..5, B in 4..0) to and from 8-bit RGB, the one definition the CPU paths share: the driver's readback tier packs a frame into a 565 buffer, the scene reader unpacks one.
//! Both directions round to nearest, as GL's normalized-integer conversion does, so a GPU blit into a 565 image and these CPU paths agree.

/// The 565 word of 8-bit `r`, `g`, `b`: round(v * max / 255) per channel, in integers (255 is odd, so there is no tie to break).
pub fn pack(r: u8, g: u8, b: u8) -> u16 {
    let to = |v: u8, max: u32| ((u32::from(v) * max + 127) / 255) as u16;
    (to(r, 31) << 11) | (to(g, 63) << 5) | to(b, 31)
}

/// The 8-bit `[r, g, b]` of the 565 word `p`: round(v * 255 / max) per channel (31 and 63 are odd: no tie), so 0 and the maximum map to 0 and 255.
pub fn unpack(p: u16) -> [u8; 3] {
    let to = |v: u16, max: u32| ((u32::from(v) * 510 + max) / (2 * max)) as u8;
    [to(p >> 11, 31), to((p >> 5) & 0x3f, 63), to(p & 0x1f, 31)]
}

/// `rgba` (R, G, B, A bytes per pixel; alpha ignored) as little-endian 565 words appended to `out`.
pub fn pack_row(rgba: &[u8], out: &mut Vec<u8>) {
    for px in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&pack(px[0], px[1], px[2]).to_le_bytes());
    }
}

/// `words` (little-endian 565, two bytes per pixel) as R, G, B, 255 bytes appended to `out`.
pub fn unpack_row(words: &[u8], out: &mut Vec<u8>) {
    for w in words.as_chunks::<2>().0 {
        let [r, g, b] = unpack(u16::from_le_bytes(*w));
        out.extend_from_slice(&[r, g, b, 255]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// round(v * max / 255) computed in floating point, independent of the integer formula.
    fn nearest(v: u8, max: f64) -> u16 {
        (f64::from(v) * max / 255.0).round() as u16
    }

    #[test]
    fn pack_rounds_to_nearest_in_every_channel() {
        for v in 0..=255u8 {
            let w = pack(v, v, v);
            assert_eq!(w >> 11, nearest(v, 31.0), "r {v}");
            assert_eq!((w >> 5) & 0x3f, nearest(v, 63.0), "g {v}");
            assert_eq!(w & 0x1f, nearest(v, 31.0), "b {v}");
        }
    }

    /// The word layout of drm_fourcc.h "[15:0] R:G:B 5:6:5 little endian": pure red is 0xF800, green 0x07E0, blue 0x001F.
    #[test]
    fn primaries_land_in_their_fields() {
        assert_eq!(pack(255, 0, 0), 0xF800);
        assert_eq!(pack(0, 255, 0), 0x07E0);
        assert_eq!(pack(0, 0, 255), 0x001F);
        assert_eq!(pack(255, 255, 255), 0xFFFF);
    }

    #[test]
    fn unpack_is_the_nearest_8_bit_value() {
        for v in 0..32u16 {
            let want = (f64::from(v) * 255.0 / 31.0).round() as u8;
            assert_eq!(unpack(v << 11)[0], want, "r {v}");
            assert_eq!(unpack(v)[2], want, "b {v}");
        }
        for v in 0..64u16 {
            let want = (f64::from(v) * 255.0 / 63.0).round() as u8;
            assert_eq!(unpack(v << 5)[1], want, "g {v}");
        }
    }

    #[test]
    fn a_565_word_survives_unpack_then_pack() {
        for p in 0..=u16::MAX {
            let [r, g, b] = unpack(p);
            assert_eq!(pack(r, g, b), p, "{p:#06x}");
        }
    }

    #[test]
    fn rows_are_little_endian_words_and_opaque() {
        let mut words = Vec::new();
        pack_row(&[255, 0, 0, 7, 0, 0, 255, 9], &mut words);
        assert_eq!(words, [0x00, 0xF8, 0x1F, 0x00]);
        let mut px = Vec::new();
        unpack_row(&words, &mut px);
        assert_eq!(px, [255, 0, 0, 255, 0, 0, 255, 255]);
    }
}
