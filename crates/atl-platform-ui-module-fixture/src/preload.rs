// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--preload` (app-start-early D1): what mapping the window module does to a process that will fork, as the zygote's load: threads, descriptors, children and signal state before and after,
//! and, for each RNG library the load brought in, whether two forked children draw different bytes (a constructor that seeded state must notice the fork).

use std::ffi::{c_int, c_void};
use std::io::{Read, Write};

use anyhow::{Context, Result, ensure};

use crate::{dlsym, result};

/// gnutls.h `gnutls_rnd_level_t` GNUTLS_RND_KEY.
const GNUTLS_RND_KEY: c_int = 2;
/// Bytes per draw: two independent 256-bit draws never match by chance.
const DRAW: usize = 32;

/// What a fork inherits that a constructor could have changed.
struct State {
    threads: usize,
    fds: Vec<String>,
    children: String,
    signals: String,
}

fn state() -> Result<State> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let mut fds = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let path = entry?.path();
        let target = std::fs::read_link(&path)?;
        // the listing's own descriptor
        if target != std::path::Path::new(&format!("/proc/{}/fd", std::process::id())) {
            fds.push(format!("{}={}", path.display(), target.display()));
        }
    }
    fds.sort();
    let mut children = String::new();
    for task in std::fs::read_dir("/proc/self/task")? {
        children += &std::fs::read_to_string(task?.path().join("children"))?;
    }
    Ok(State {
        threads: std::fs::read_dir("/proc/self/task")?.count(),
        fds,
        children,
        signals: status
            .lines()
            .filter(|l| l.starts_with("Sig") && !l.starts_with("SigQ") || l.starts_with("ShdPnd"))
            .map(|l| l.replace('\t', ""))
            .collect::<Vec<_>>()
            .join(" "),
    })
}

/// One library's `draw` (fills the buffer, false on failure).
type Draw = Box<dyn Fn(&mut [u8; DRAW]) -> bool>;

/// `file` only if the process has it loaded already.
fn loaded(file: &std::ffi::CStr) -> Option<*mut c_void> {
    // SAFETY: a NUL-terminated name; RTLD_NOLOAD loads nothing.
    let handle = unsafe { libc::dlopen(file.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
    (!handle.is_null()).then_some(handle)
}

fn gnutls() -> Option<Draw> {
    let symbol = dlsym(loaded(c"libgnutls.so.30")?, "gnutls_rnd")?;
    // SAFETY: gnutls' `int gnutls_rnd(gnutls_rnd_level_t, void *, size_t)`.
    let rnd: unsafe extern "C" fn(c_int, *mut c_void, usize) -> c_int =
        unsafe { std::mem::transmute(symbol) };
    // SAFETY: a buffer of the stated length.
    Some(Box::new(move |b| unsafe {
        rnd(GNUTLS_RND_KEY, b.as_mut_ptr().cast(), b.len()) == 0
    }))
}

fn openssl() -> Option<Draw> {
    let symbol = dlsym(loaded(c"libcrypto.so.3")?, "RAND_bytes")?;
    // SAFETY: OpenSSL's `int RAND_bytes(unsigned char *, int)`.
    let rand: unsafe extern "C" fn(*mut u8, c_int) -> c_int =
        unsafe { std::mem::transmute(symbol) };
    // SAFETY: a buffer of the stated length.
    Some(Box::new(move |b| unsafe {
        rand(b.as_mut_ptr(), DRAW as c_int) == 1
    }))
}

/// One forked child's draw.
fn child_draw(draw: &Draw) -> Result<[u8; DRAW]> {
    let (mut read, mut write) = std::io::pipe()?;
    // SAFETY: the process has one thread (checked by the caller), so the child may go on as usual; it leaves by _exit.
    let pid = unsafe { libc::fork() };
    ensure!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        let mut bytes = [0; DRAW];
        let ok = draw(&mut bytes) && write.write_all(&bytes).is_ok();
        // SAFETY: ends the child without running the parent's exit handlers.
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    drop(write);
    let mut bytes = [0; DRAW];
    let got = read.read_exact(&mut bytes);
    let mut status = 0;
    // SAFETY: the child just forked; `status` is an out-parameter.
    let reaped = unsafe { libc::waitpid(pid, &raw mut status, 0) };
    ensure!(
        reaped == pid,
        "waitpid: {}",
        std::io::Error::last_os_error()
    );
    got.context("the child drew nothing")?;
    Ok(bytes)
}

pub(crate) fn probe() -> Result<()> {
    let before = state()?;
    let path = atl_platform_ui::preload_module().map_err(|e| anyhow::anyhow!(e))?;
    let after = state()?;
    result("preload_path", path);
    result("preload_threads", after.threads);
    let same = |a: bool| if a { "same" } else { "changed" };
    result("preload_fds", same(before.fds == after.fds));
    result("preload_children", same(before.children == after.children));
    result("preload_signals", same(before.signals == after.signals));
    if after.threads != 1 {
        // no fork from a threaded process
        return Ok(());
    }
    for (name, library) in [("gnutls", gnutls()), ("openssl", openssl())] {
        let value = match library {
            None => "absent",
            Some(draw) => {
                // the parent's generator exists before the fork: the harder case
                let mut own = [0; DRAW];
                ensure!(draw(&mut own), "{name}: the parent's draw failed");
                let (a, b) = (child_draw(&draw)?, child_draw(&draw)?);
                if a != b && a != own && b != own {
                    "differ"
                } else {
                    "repeated"
                }
            }
        };
        result(&format!("preload_rng_{name}"), value);
    }
    Ok(())
}
