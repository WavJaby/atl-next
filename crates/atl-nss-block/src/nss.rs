// SPDX-License-Identifier: AGPL-3.0-or-later
//! The glibc NSS `hosts` service `atlblock` (glibc manual, NSS Modules Interface): a [`crate::blocked`] name is 0.0.0.0 / ::, any other name is not found, so the next service of nsswitch.conf answers.
//! It runs inside every app process: no thread, no state, no heap; the list is mapped per lookup, so a newly downloaded one holds at once. A missing or bad list is UNAVAIL.

use std::ffi::{CStr, c_char, c_int};
use std::os::fd::OwnedFd;

use rustix::fs::{Mode, OFlags};
use rustix::mm::{MapFlags, ProtFlags};

use crate::{BLOCK_DIR, DOMAINS, MAX_BYTES, blocked};

/// nss.h `enum nss_status`.
const TRYAGAIN: c_int = -2;
const UNAVAIL: c_int = -1;
const NOTFOUND: c_int = 0;
const SUCCESS: c_int = 1;
/// netdb.h h_errno values.
const NETDB_INTERNAL: c_int = -1;
const HOST_NOT_FOUND: c_int = 1;
const NO_RECOVERY: c_int = 3;

/// nss.h `struct gaih_addrtuple`.
#[repr(C)]
pub struct AddrTuple {
    next: *mut AddrTuple,
    name: *const c_char,
    family: c_int,
    addr: [u32; 4],
    scopeid: u32,
}

/// The list file mapped read-only. atld replaces the file by rename, never rewrites it, so the mapping cannot shrink under a reader.
struct Mapped {
    at: *mut std::ffi::c_void,
    len: usize,
}

impl Mapped {
    fn open(path: &CStr) -> Option<Mapped> {
        let fd: OwnedFd =
            rustix::fs::open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).ok()?;
        let len = usize::try_from(rustix::fs::fstat(&fd).ok()?.st_size).ok()?;
        // an empty file cannot be mapped; a longer one than atld writes is not its file
        if len == 0 || len > MAX_BYTES {
            return (len == 0).then_some(Mapped {
                at: std::ptr::null_mut(),
                len: 0,
            });
        }
        // SAFETY: a new private read-only mapping at an address the kernel picks, unmapped by Drop only
        let at = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::PRIVATE,
                &fd,
                0,
            )
        }
        .ok()?;
        Some(Mapped { at, len })
    }

    fn bytes(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: `len` readable bytes mapped at `at` for as long as self
        unsafe { std::slice::from_raw_parts(self.at.cast(), self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        if self.len != 0 {
            // SAFETY: the mapping made in open, borrowed by nothing past self
            let _ = unsafe { rustix::mm::munmap(self.at, self.len) };
        }
    }
}

/// Where the list is, as a C string, built without allocating.
fn list_path() -> Option<([u8; 64], usize)> {
    let mut path = [0u8; 64];
    let mut at = 0;
    for part in [BLOCK_DIR, "/", DOMAINS] {
        path.get_mut(at..at + part.len())?
            .copy_from_slice(part.as_bytes());
        at += part.len();
    }
    Some((path, at + 1))
}

/// SUCCESS when `name` is blocked, else the status to return with errnop / h_errnop set.
///
/// # Safety
/// `name` is a NUL-terminated string; `errnop` and `herrnop` are writable.
unsafe fn decide(name: *const c_char, errnop: *mut c_int, herrnop: *mut c_int) -> c_int {
    // SAFETY: the caller's contract
    let name = unsafe { CStr::from_ptr(name) };
    let list =
        list_path().and_then(|(p, n)| Mapped::open(CStr::from_bytes_with_nul(p.get(..n)?).ok()?));
    let (status, herr) = match &list {
        Some(l) if blocked(l.bytes(), name.to_bytes()) => return SUCCESS,
        Some(_) => (NOTFOUND, HOST_NOT_FOUND),
        None => (UNAVAIL, NO_RECOVERY),
    };
    // SAFETY: the caller's contract
    unsafe {
        errnop.write(libc::ENOENT);
        herrnop.write(herr);
    }
    status
}

/// Carves aligned `T`s out of glibc's result buffer.
struct Buffer {
    at: *mut u8,
    left: usize,
}

impl Buffer {
    fn take<T>(&mut self, count: usize) -> Option<*mut T> {
        let pad = self.at.align_offset(align_of::<T>());
        let need = pad.checked_add(size_of::<T>().checked_mul(count)?)?;
        self.left = self.left.checked_sub(need)?;
        // SAFETY: `need` bytes of the buffer were left, so both ends stay inside it
        let start = unsafe { self.at.add(pad) };
        // SAFETY: as above
        self.at = unsafe { self.at.add(need) };
        Some(start.cast())
    }

    /// A copy of `s` with its NUL.
    ///
    /// # Safety
    /// The buffer is writable.
    unsafe fn string(&mut self, s: *const c_char) -> Option<*mut c_char> {
        // SAFETY: `s` is the NUL-terminated name the lookup got
        let bytes = unsafe { CStr::from_ptr(s) }.to_bytes_with_nul();
        let to: *mut u8 = self.take(bytes.len())?;
        // SAFETY: `to` has bytes.len() bytes of the buffer, which the name is not part of
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len()) };
        Some(to.cast())
    }
}

/// The buffer is too small: glibc calls again with a bigger one.
///
/// # Safety
/// `errnop` and `herrnop` are writable.
unsafe fn again(errnop: *mut c_int, herrnop: *mut c_int) -> c_int {
    // SAFETY: the caller's contract
    unsafe {
        errnop.write(libc::ERANGE);
        herrnop.write(NETDB_INTERNAL);
    }
    TRYAGAIN
}

/// getaddrinfo's call for any family: both addresses.
///
/// # Safety
/// glibc's NSS contract: `name` NUL-terminated; `buffer` holds `buflen` writable bytes; `pat`, `errnop`, `herrnop` writable, `*pat` null or a writable tuple.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_atlblock_gethostbyname4_r(
    name: *const c_char,
    pat: *mut *mut AddrTuple,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    herrnop: *mut c_int,
    _ttlp: *mut i32,
) -> c_int {
    // SAFETY: the NSS contract
    let status = unsafe { decide(name, errnop, herrnop) };
    if status != SUCCESS {
        return status;
    }
    let mut buf = Buffer {
        at: buffer.cast(),
        left: buflen,
    };
    // SAFETY: the NSS contract
    let (Some(own), Some(tuples)) = (unsafe { buf.string(name) }, buf.take::<AddrTuple>(2)) else {
        // SAFETY: the NSS contract
        return unsafe { again(errnop, herrnop) };
    };
    // SAFETY: two aligned tuples of the buffer
    let second = unsafe { tuples.add(1) };
    let tuple = |next, family| AddrTuple {
        next,
        name: own,
        family,
        addr: [0; 4],
        scopeid: 0,
    };
    // SAFETY: as above, and `pat` as the contract says
    unsafe {
        second.write(tuple(std::ptr::null_mut(), libc::AF_INET));
        tuples.write(tuple(second, libc::AF_INET6));
        if (*pat).is_null() {
            pat.write(tuples);
        } else {
            (*pat).write(tuples.read());
        }
    }
    SUCCESS
}

/// One family's address as a `hostent`.
///
/// # Safety
/// As [`_nss_atlblock_gethostbyname4_r`], with `host` writable and `canonp` null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_atlblock_gethostbyname3_r(
    name: *const c_char,
    af: c_int,
    host: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    herrnop: *mut c_int,
    _ttlp: *mut i32,
    canonp: *mut *mut c_char,
) -> c_int {
    // SAFETY: the NSS contract
    let status = unsafe { decide(name, errnop, herrnop) };
    if status != SUCCESS {
        return status;
    }
    let len: usize = match af {
        libc::AF_INET => 4,
        libc::AF_INET6 => 16,
        _ => {
            // SAFETY: the NSS contract
            unsafe {
                errnop.write(libc::EAFNOSUPPORT);
                herrnop.write(NO_RECOVERY);
            }
            return UNAVAIL;
        }
    };
    let mut buf = Buffer {
        at: buffer.cast(),
        left: buflen,
    };
    // SAFETY: the NSS contract
    let own = unsafe { buf.string(name) };
    let (Some(own), Some(addr), Some(list)) = (
        own,
        // in6_addr's alignment
        buf.take::<[u32; 4]>(1),
        buf.take::<*mut c_char>(3),
    ) else {
        // SAFETY: the NSS contract
        return unsafe { again(errnop, herrnop) };
    };
    // SAFETY: the buffer's own pieces and the caller's writable `host` / `canonp`
    unsafe {
        addr.write([0; 4]);
        list.write(addr.cast());
        list.add(1).write(std::ptr::null_mut());
        // no alias: the list's end
        list.add(2).write(std::ptr::null_mut());
        host.write(libc::hostent {
            h_name: own,
            h_aliases: list.add(2),
            h_addrtype: af,
            h_length: len as c_int,
            h_addr_list: list,
        });
        if !canonp.is_null() {
            canonp.write(own);
        }
    }
    SUCCESS
}

/// gethostbyname2_r's call.
///
/// # Safety
/// As [`_nss_atlblock_gethostbyname3_r`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_atlblock_gethostbyname2_r(
    name: *const c_char,
    af: c_int,
    host: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    herrnop: *mut c_int,
) -> c_int {
    // SAFETY: the same contract
    unsafe {
        _nss_atlblock_gethostbyname3_r(
            name,
            af,
            host,
            buffer,
            buflen,
            errnop,
            herrnop,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    }
}
