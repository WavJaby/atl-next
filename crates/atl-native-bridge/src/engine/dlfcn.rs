// SPDX-License-Identifier: AGPL-3.0-or-later
//! bionic dlopen constants that depend on the guest's pointer width: the one definition loader.rs and the tests pass to the guest linker.
//! Source: src/aosp/bionic/libc/include/dlfcn.h, the header the guest linker is built from. LP64: `RTLD_NOW` 0x2 (line 191), `RTLD_DEFAULT` 0 (line 169). The `!__LP64__` block (lines 211-220): LP32 `RTLD_NOW` 0x0, `RTLD_DEFAULT` 0xffffffff, and `RTLD_GLOBAL` 0x2 (line 219), which is LP64's `RTLD_NOW` value.
//! An LP32 guest dlopen with 2 therefore loads its library RTLD_GLOBAL; AOSP's 32-bit ART passes `RTLD_NOW` = 0 (RTLD_LOCAL).

/// The values of one guest pointer width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dlfcn {
    /// `RTLD_NOW`: the flag of every guest dlopen the bridge makes (`RTLD_LOCAL` is 0).
    pub rtld_now: usize,
    /// `RTLD_DEFAULT`: the handle of a dlsym over the global scope.
    pub rtld_default: usize,
}

const LP64: Dlfcn = Dlfcn {
    rtld_now: 0x2,
    rtld_default: 0,
};
const LP32: Dlfcn = Dlfcn {
    rtld_now: 0x0,
    rtld_default: 0xffff_ffff,
};

impl Dlfcn {
    /// The values of a guest of `pointer_bits` (arches.toml: 32 or 64).
    pub const fn for_bits(pointer_bits: u32) -> Dlfcn {
        if pointer_bits == 32 { LP32 } else { LP64 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_per_width() {
        // literals from the pinned dlfcn.h (lines 169, 191, 211-220), not from `for_bits`
        assert_eq!(
            Dlfcn::for_bits(64),
            Dlfcn {
                rtld_now: 0x2,
                rtld_default: 0
            }
        );
        assert_eq!(
            Dlfcn::for_bits(32),
            Dlfcn {
                rtld_now: 0x0,
                rtld_default: 0xffff_ffff
            }
        );
    }
}
