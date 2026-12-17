// SPDX-License-Identifier: AGPL-3.0-or-later
//! The pixel formats the allocator supports: a table keyed by `android.hardware.graphics.common.PixelFormat`.

/// `PixelFormat.BLOB` (PixelFormat.aidl `BLOB = 0x21`): untyped bytes, width = size in bytes, height 1. Codec2's linear blocks on the gralloc tier (C2AllocatorBlob).
pub const BLOB: i32 = 0x21;

/// DRM_FORMAT_R8, fourcc 'R8  ' (drm_fourcc.h `fourcc_code('R', '8', ' ', ' ')`): one byte per pixel, a BLOB's backing.
pub const DRM_FORMAT_R8: u32 = u32::from_le_bytes(*b"R8  ");

/// Bytes per row of a BLOB's backing R8 buffer: n bytes are allocated as ceil(n / row) rows, so a BLOB's size is not bounded by a driver's maximum 2D width. One page: LINEAR rows of that width need no padding, so the rows are contiguous (the backend checks the pitch it gets).
pub const BLOB_ROW_BYTES: u32 = 4096;

/// `PixelFormat.RGBA_8888` (hardware/interfaces/graphics/common/aidl PixelFormat.aidl `RGBA_8888 = 0x1`).
pub const RGBA_8888: i32 = 0x1;

/// `PixelFormat.RGBX_8888` (PixelFormat.aidl `RGBX_8888 = 0x2`): what BLASTBufferQueue::convertBufferFormat turns PIXEL_FORMAT_OPAQUE into, so every opaque window asks for it.
pub const RGBX_8888: i32 = 0x2;

/// `PixelFormat.RGB_565` (PixelFormat.aidl `RGB_565 = 0x4`): what a GLSurfaceView / SurfaceView asks with `setFormat(RGB_565)` or a 565 EGL config's visual id.
pub const RGB_565: i32 = 0x4;

/// DRM_FORMAT_RGB565, fourcc 'RG16' (drm_fourcc.h `fourcc_code('R','G','1','6')`, "[15:0] R:G:B 5:6:5 little endian"): one 16-bit little-endian word per pixel, R in bits 15..11, G in 10..5, B in 4..0.
pub const DRM_FORMAT_RGB565: u32 = u32::from_le_bytes(*b"RG16");

/// DRM_FORMAT_ABGR8888, fourcc 'AB24' (drm_fourcc.h `fourcc_code('A','B','2','4')`): little-endian word A,B,G,R = memory bytes R,G,B,A, which is RGBA_8888's byte order.
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");

/// DRM_FORMAT_XBGR8888, fourcc 'XB24' (drm_fourcc.h): ABGR8888 with the top byte, memory byte 3, unused.
pub const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

/// `DRM_FORMAT_MOD_LINEAR` (drm_fourcc.h `fourcc_mod_code(NONE, 0)`): rows at `pitch`, what the CPU path maps.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// `DRM_FORMAT_MOD_INVALID` (drm_fourcc.h `fourcc_mod_code(NONE, (1ULL << 56) - 1)`): "no modifier known".
pub const DRM_FORMAT_MOD_INVALID: u64 = (1 << 56) - 1;

/// What the allocator knows about a pixel format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatInfo {
    /// `PixelFormat` value.
    pub pixel_format: i32,
    /// DRM fourcc of the same memory layout.
    pub fourcc: u32,
    /// Bytes of one pixel (single plane, packed).
    pub bytes_per_pixel: u32,
    /// Bit offset and size of each component in a pixel, in memory order: (`PlaneLayoutComponentType` value, offset, size).
    pub components: &'static [(i64, i64, i64)],
}

/// `PlaneLayoutComponentType` values (PlaneLayoutComponentType.aidl): R = 1 << 10, G = 1 << 11, B = 1 << 12, A = 1 << 30.
pub const COMPONENT_R: i64 = 1 << 10;
pub const COMPONENT_G: i64 = 1 << 11;
pub const COMPONENT_B: i64 = 1 << 12;
pub const COMPONENT_A: i64 = 1 << 30;
/// `PlaneLayoutComponentType.RAW = 1 << 20`: bytes with no colour meaning (a BLOB's).
pub const COMPONENT_RAW: i64 = 1 << 20;

/// Supported formats. Add a row when a consumer first needs one (AGENTS.md "Rows are added when a consumer first needs them"): libui's software path (`Surface::lock`) allocates RGBA_8888, an opaque window's BLAST queue RGBX_8888, a 565 window RGB_565. RGBX has no alpha component: byte 3 is padding, its value undefined.
const FORMATS: &[FormatInfo] = &[
    FormatInfo {
        pixel_format: RGBA_8888,
        fourcc: DRM_FORMAT_ABGR8888,
        bytes_per_pixel: 4,
        components: &[
            (COMPONENT_R, 0, 8),
            (COMPONENT_G, 8, 8),
            (COMPONENT_B, 16, 8),
            (COMPONENT_A, 24, 8),
        ],
    },
    FormatInfo {
        pixel_format: RGBX_8888,
        fourcc: DRM_FORMAT_XBGR8888,
        bytes_per_pixel: 4,
        components: &[
            (COMPONENT_R, 0, 8),
            (COMPONENT_G, 8, 8),
            (COMPONENT_B, 16, 8),
        ],
    },
    // 565 windows: a GLSurfaceView's setEGLConfigChooser(5, 6, 5, ...) and a SurfaceView's setFormat(RGB_565) (cocos2d-x, Happy Jump); components by bit offset in the little-endian word
    FormatInfo {
        pixel_format: RGB_565,
        fourcc: DRM_FORMAT_RGB565,
        bytes_per_pixel: 2,
        components: &[
            (COMPONENT_B, 0, 5),
            (COMPONENT_G, 5, 6),
            (COMPONENT_R, 11, 5),
        ],
    },
    // Codec2's C2AllocatorBlob: atl-property-service sets the poolmask's BLOB bit on hosts without a DMABUF heap
    FormatInfo {
        pixel_format: BLOB,
        fourcc: DRM_FORMAT_R8,
        bytes_per_pixel: 1,
        components: &[(COMPONENT_RAW, 0, 8)],
    },
];

/// Every supported row.
pub fn all() -> &'static [FormatInfo] {
    FORMATS
}

/// The row of `pixel_format`, if supported.
pub fn lookup(pixel_format: i32) -> Option<&'static FormatInfo> {
    FORMATS.iter().find(|f| f.pixel_format == pixel_format)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 'X'=0x58 'B'=0x42 '2'=0x32 '4'=0x34, least significant byte first (drm_fourcc.h `fourcc_code('X', 'B', '2', '4')`).
    #[test]
    fn xbgr_fourcc_value() {
        assert_eq!(DRM_FORMAT_XBGR8888, 0x3432_4258);
    }

    /// 'A'=0x41 'B'=0x42 '2'=0x32 '4'=0x34, least significant byte first: 0x34324241 (the value gbm.h prints for GBM_FORMAT_ABGR8888, measured with libgbm on this host: stride 256 for 64 px, i.e. 4 bytes per pixel).
    #[test]
    fn fourcc_value() {
        assert_eq!(DRM_FORMAT_ABGR8888, 0x3432_4241);
    }

    #[test]
    fn lookup_known_and_unknown() {
        assert_eq!(lookup(RGBA_8888).map(|f| f.bytes_per_pixel), Some(4));
        assert_eq!(lookup(RGBX_8888).map(|f| f.bytes_per_pixel), Some(4));
        assert_eq!(lookup(RGB_565).map(|f| f.bytes_per_pixel), Some(2));
        // BGRA_8888 (5) has no row yet
        assert_eq!(lookup(BLOB).map(|f| f.fourcc), Some(DRM_FORMAT_R8));
        for f in [0, 5, -1] {
            assert!(lookup(f).is_none(), "{f}");
        }
    }

    /// 'R'=0x52 'G'=0x47 '1'=0x31 '6'=0x36, least significant byte first (drm_fourcc.h `fourcc_code('R', 'G', '1', '6')`).
    #[test]
    fn rgb565_fourcc_value() {
        assert_eq!(DRM_FORMAT_RGB565, 0x3631_4752);
    }

    #[test]
    fn components_cover_the_pixel() {
        for pixel_format in [RGBA_8888, RGB_565] {
            let f = lookup(pixel_format).expect("row");
            let bits: i64 = f.components.iter().map(|c| c.2).sum();
            assert_eq!(bits, i64::from(f.bytes_per_pixel) * 8, "{pixel_format}");
        }
    }

    /// 565: B 5 bits at 0, G 6 at 5, R 5 at 11 (drm_fourcc.h "[15:0] R:G:B 5:6:5 little endian"): adjacent, none overlapping.
    #[test]
    fn rgb565_components_tile_the_word() {
        let f = lookup(RGB_565).expect("row");
        let mut next = 0;
        for &(_, offset, size) in f.components {
            assert_eq!(offset, next);
            next += size;
        }
        assert_eq!(next, 16);
        assert_eq!(f.components[2], (COMPONENT_R, 11, 5));
    }

    /// Same memory layout as RGBA_8888 minus the alpha component (24 of the 32 bits are colour).
    #[test]
    fn rgbx_is_rgba_without_alpha() {
        let (a, x) = (
            lookup(RGBA_8888).expect("row"),
            lookup(RGBX_8888).expect("row"),
        );
        assert_eq!(x.components, &a.components[..3]);
    }
}
