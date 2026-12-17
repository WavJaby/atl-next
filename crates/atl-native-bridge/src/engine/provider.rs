// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host sides of the guest libc stubs whose host is the bionic-only API glibc lacks: the process's bionic provider (`libatl_bionic`, loaded in every ART process) exports each with bionic's signature, so the guest shares the host's one property store and abort message and answers the allocator calls glibc's heap cannot (`mallopt`, malloc introspection).
//! Which stub binds which provider symbol is the `Host::Provider` group of the binding table (build.rs `HOST_SYMBOLS`); a symbol is the stub's bionic name unless the host namesake means something else (`native_bridge_mallopt` -> `atl_bionic_mallopt`). Guest view == provider view (atl-bionic checks each export against the same headers), so the stub passes straight through to the provider (`Generic(Host::Provider)` rows, no shell),
//! except where the guest hands the provider a guest function -- `__system_property_foreach` and `__system_property_read_callback` -- which get own host sides (`Shim` rows, here; their types are generated from the header, build.rs `PROVIDER_TYPED`): the provider calls a host trampoline that crosses to the guest callback (`call_guest`), as pthread_create's start routine does (intercepts.rs).
//! Resolved on the provider's own handle (bindings.rs `provider_symbol`), never the global scope.

use std::ffi::{c_char, c_void};

use super::{bindings, call_guest, thread};

// pass-through functions' aliases are unused: their stubs jump straight to the provider (guest view == provider view: one header, one arch, atl-bionic's implementation check)
#[allow(dead_code)]
mod api {
    include!(concat!(env!("OUT_DIR"), "/provider.rs"));
}

/// A guest callback and its cookie, for the trampoline the provider calls.
struct Guest {
    f: usize,
    cookie: usize,
}

/// `int __system_property_foreach(void (*)(const prop_info*, void*), void*)`.
pub(super) extern "C" fn foreach(f: usize, cookie: *mut c_void) -> i32 {
    let Some(p) = bindings::provider_symbol(c"__system_property_foreach") else {
        return -1;
    };
    // SAFETY: the provider's export of this name, whose type is the header's (build.rs `provider`).
    let provider: api::__system_property_foreach = unsafe { std::mem::transmute(p) };
    let mut g = Guest {
        f,
        cookie: cookie as usize,
    };
    // SAFETY: `g` outlives the call; the provider calls `foreach_one` synchronously only.
    unsafe { provider(Some(foreach_one), (&raw mut g).cast()) }
}

unsafe extern "C" fn foreach_one(pi: *const api::prop_info, g: *mut c_void) {
    // SAFETY: the `Guest` `foreach` passed, alive for its call.
    let g = unsafe { &*g.cast::<Guest>() };
    let ht = thread::attach_current();
    // SAFETY: the guest's `void (*)(const prop_info*, void*)`, this thread's record.
    unsafe { call_guest(&mut *ht, g.f, pi as usize, g.cookie, 0, 0) };
}

/// `void __system_property_read_callback(const prop_info*, void (*)(void*, const char*, const char*, uint32_t), void*)`.
pub(super) extern "C" fn read_callback(pi: *const api::prop_info, f: usize, cookie: *mut c_void) {
    let Some(p) = bindings::provider_symbol(c"__system_property_read_callback") else {
        return;
    };
    // SAFETY: the provider's export of this name, whose type is the header's (build.rs `provider`).
    let provider: api::__system_property_read_callback = unsafe { std::mem::transmute(p) };
    let mut g = Guest {
        f,
        cookie: cookie as usize,
    };
    // SAFETY: `pi` is the guest's, from the shared area; `g` outlives the call, made synchronously.
    unsafe { provider(pi, Some(read_one), (&raw mut g).cast()) }
}

unsafe extern "C" fn read_one(
    g: *mut c_void,
    name: *const c_char,
    value: *const c_char,
    serial: u32,
) {
    // SAFETY: the `Guest` `read_callback` passed, alive for its call.
    let g = unsafe { &*g.cast::<Guest>() };
    let ht = thread::attach_current();
    // SAFETY: the guest's `void (*)(void*, const char*, const char*, uint32_t)`, this thread's record.
    unsafe {
        call_guest(
            &mut *ht,
            g.f,
            g.cookie,
            name as usize,
            value as usize,
            serial as usize,
        )
    };
}
