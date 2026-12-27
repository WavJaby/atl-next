// SPDX-License-Identifier: AGPL-3.0-or-later
//! OpenMAX AL (`libOpenMAXAL.so`, AOSP wilhelm) for guests: the library loads, every `XA_IID_*` holds the host's value and the two engine-interface queries reach the host. An engine does not: an XA object is a host vtable a guest cannot call, and no proxy tables exist for `XA<X>Itf_` as sles.rs has for SL, so `xaCreateEngine` is refused by its own error code, counted by name (atl-diag `unimplemented maxal.xaCreateEngine`).

use super::thread::write_word;

/// OpenMAXAL.h result codes.
const XA_RESULT_PARAMETER_INVALID: u32 = 2;
const XA_RESULT_FEATURE_UNSUPPORTED: u32 = 0x0C;

/// `xaCreateEngine` (the binding shim of `libOpenMAXAL.so:xaCreateEngine`): AOSP's argument checks in its order (entry.cpp `liCreateEngine`: null `pEngine`, then `*pEngine = NULL`, then options without an array), then XA_RESULT_FEATURE_UNSUPPORTED, the code it answers for an interface it does not have.
///
/// # Safety
/// As OpenMAXAL.h `xaCreateEngine`: `out` is null or a writable guest word.
pub(super) unsafe extern "C" fn create_engine(
    out: usize,
    num_options: u32,
    options: usize,
    _num_interfaces: u32,
    _ids: usize,
    _required: usize,
) -> u32 {
    if out == 0 {
        return XA_RESULT_PARAMETER_INVALID;
    }
    // SAFETY: caller contract; the write is one guest word wide.
    unsafe { write_word(out as *mut u8, 0) };
    if num_options > 0 && options == 0 {
        return XA_RESULT_PARAMETER_INVALID;
    }
    atl_diag::unimplemented_api!("maxal.xaCreateEngine");
    XA_RESULT_FEATURE_UNSUPPORTED
}
