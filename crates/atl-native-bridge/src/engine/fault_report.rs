// SPDX-License-Identifier: AGPL-3.0-or-later
//! The fatal-signal report, one implementation for every engine: identity's signal paths and the QEMU engine's `atl_host.fault_report` both end here.
//! TLS-free and heap-free (stack buffers, raw syscalls): callable from a signal handler on any thread pointer, including a guest TCB or FS 0. Per host arch only the raw syscall and the ucontext's pc/sp differ (`cfg(target_arch)`, this module only).

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Guest pcs that get the full report; a further new pc gets the short line.
const REPORTED_PCS: usize = 64;

/// Guest pcs already reported in full: lock-free, heap-free, TLS-free (signal context). A slot holds pc + 1, 0 = empty, so pc 0 (unresolved) is a key like any other.
pub struct ReportedPcs([AtomicUsize; REPORTED_PCS]);

/// What [`ReportedPcs::admit`] found for a pc.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    /// New and now recorded: report in full.
    First,
    /// Recorded before.
    Repeat,
    /// New, no slot left.
    Full,
}

impl ReportedPcs {
    pub const fn new() -> Self {
        Self([const { AtomicUsize::new(0) }; REPORTED_PCS])
    }

    /// Slots fill in order and are never freed, so the first empty one ends the search. Two threads with one new pc: the exchange lets one through.
    fn admit(&self, pc: usize) -> Seen {
        let key = pc.wrapping_add(1);
        for slot in &self.0 {
            match slot.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Seen::First,
                Err(held) if held == key => return Seen::Repeat,
                Err(_) => {}
            }
        }
        Seen::Full
    }
}

impl Default for ReportedPcs {
    fn default() -> Self {
        Self::new()
    }
}

/// Report of a guest fault, once per guest pc: a guest may cause and handle one fault thousands of times, and `full` (maps reads, stack words) costs milliseconds each. The first fault of `pc` runs `full`; every other writes exactly one line through one `out` call, so the fault that ends the process still leaves one.
///
/// # Safety
/// `info`: null or the kernel's siginfo of the signal being handled.
pub unsafe fn report_once(
    reported: &ReportedPcs,
    sig: i32,
    info: *const libc::siginfo_t,
    pc: usize,
    full: impl FnOnce(),
    mut out: impl FnMut(&[u8]),
) {
    let tail = match reported.admit(pc) {
        Seen::First => return full(),
        Seen::Repeat => "full report of this pc earlier",
        Seen::Full => "no full report: guest pc table full",
    };
    // SAFETY: caller contract.
    let (code, addr) = unsafe { code_addr(info) };
    let tid = raw_syscall3(libc::SYS_gettid, 0, 0, 0);
    let mut line = [0u8; 192];
    let mut w = &mut line[..];
    let _ = writeln!(
        w,
        "atl-native-bridge: guest fault (short): sig {sig} code {code} addr {addr:#x} guest pc {pc:#x} tid {tid}: {tail}"
    );
    let left = w.len();
    out(&line[..line.len() - left]);
}

/// si_code + si_addr; zeros without a siginfo.
///
/// # Safety
/// `info`: null or the kernel's siginfo of the signal being handled.
unsafe fn code_addr(info: *const libc::siginfo_t) -> (i32, usize) {
    // SAFETY: caller contract.
    unsafe {
        info.as_ref()
            .map_or((0, 0), |i| (i.si_code, i.si_addr() as usize))
    }
}

/// Last-chance fault report on stderr: signal, code, fault address, pc + sp, thread name, the mappings of pc and fault address, then the stack words above sp. `fs`: the interrupted thread pointer, 0 when the caller does not know it.
///
/// # Safety
/// `info` / `uc`: null or the kernel's siginfo / ucontext of the signal being handled.
pub unsafe fn fault_report(
    why: &str,
    sig: i32,
    info: *const libc::siginfo_t,
    uc: *const libc::c_void,
    fs: usize,
) {
    // SAFETY: the kernel's siginfo / ucontext for this delivery, or null.
    let (code, addr) = unsafe { code_addr(info) };
    // SAFETY: as above.
    let (pc, sp) = unsafe { uc.cast::<libc::ucontext_t>().as_ref() }.map_or((0, 0), pc_sp);
    let mut comm = [0u8; 32];
    let fd = raw_open(c"/proc/thread-self/comm");
    let comm_len = if fd < 0 {
        0
    } else {
        let n = raw_read(fd, &mut comm).max(0) as usize;
        raw_close(fd);
        n
    };
    let name = comm[..comm_len]
        .strip_suffix(b"\n")
        .unwrap_or(&comm[..comm_len]);
    let tid = raw_syscall3(libc::SYS_gettid, 0, 0, 0);
    let mut line = [0u8; 256];
    let mut w = &mut line[..];
    let _ = write!(
        w,
        "atl-native-bridge: fatal-signal report: {why}: sig {sig} code {code} addr {addr:#x} pc {pc:#x} sp {sp:#x} fs {fs:#x} tid {tid} thread \""
    );
    let _ = w.write_all(name);
    let _ = writeln!(w, "\"");
    let left = w.len();
    raw_write_stderr(&line[..line.len() - left]);
    super::null_returns::report(tid as u32, raw_write_stderr);
    // addr - 1: the mapping an overrun left, whose end is the fault address
    emit_mappings(&[pc, addr, addr.wrapping_sub(1)]);
    // stack words: the caller chain of frame-pointerless code; skipped when the fault is on the stack itself (overflow), where reading it would fault again inside the handler
    let span = STACK_WORDS * 8;
    if sp == 0 || (sp.saturating_sub(PAGE)..sp + span).contains(&addr) {
        return;
    }
    for row in 0..STACK_WORDS / 4 {
        let mut w = &mut line[..];
        let _ = write!(w, "atl-native-bridge: stack +{:#x}", row * 32);
        for i in 0..4 {
            // SAFETY: the interrupted thread's live stack, read upward from its sp; STACK_WORDS stays inside the frames above it.
            let word = unsafe { ((sp + (row * 4 + i) * 8) as *const usize).read() };
            let _ = write!(w, " {word:#x}");
        }
        let _ = writeln!(w);
        let left = w.len();
        raw_write_stderr(&line[..line.len() - left]);
    }
}

/// Interrupted pc + sp. x86_64: glibc `ucontext_t` is the kernel frame's layout.
#[cfg(target_arch = "x86_64")]
fn pc_sp(u: &libc::ucontext_t) -> (usize, usize) {
    let g = &u.uc_mcontext.gregs;
    (
        g[libc::REG_RIP as usize] as usize,
        g[libc::REG_RSP as usize] as usize,
    )
}

/// Interrupted pc + sp. riscv64: `__gregs` is the kernel's `struct user_regs_struct` (pc at 0, sp = x2 at 2).
#[cfg(target_arch = "riscv64")]
fn pc_sp(u: &libc::ucontext_t) -> (usize, usize) {
    let g = &u.uc_mcontext.__gregs;
    (g[libc::REG_PC] as usize, g[libc::REG_SP] as usize)
}

/// Raw 3-argument syscall. The diagnostics here run on a thread pointer that may not be glibc's (guest TCB, FS 0): glibc's open/read/write/close are cancellation points that read
/// THREAD_SELF and its `syscall` sets errno through TLS, so either faults there (g5 caught it). Returns the kernel's value (negative errno on failure).
fn raw_syscall3(nr: libc::c_long, a: usize, b: usize, c: usize) -> isize {
    let ret: isize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: the callers pass only open/read/write/close/gettid with pointers to live buffers / NUL-terminated paths; the kernel clobbers rcx and r11 only.
    unsafe {
        std::arch::asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "riscv64")]
    // SAFETY: the same callers; riscv64 `ecall` takes nr in a7, args in a0-a2, returns in a0 and clobbers nothing else.
    unsafe {
        std::arch::asm!(
            "ecall",
            in("a7") nr,
            inlateout("a0") a as isize => ret,
            in("a1") b,
            in("a2") c,
            options(nostack),
        );
    }
    ret
}

/// `open(path, O_RDONLY)` without glibc (see [`raw_syscall3`]); negative on failure.
fn raw_open(path: &std::ffi::CStr) -> i32 {
    raw_syscall3(
        libc::SYS_openat,
        libc::AT_FDCWD as usize,
        path.as_ptr() as usize,
        libc::O_RDONLY as usize,
    ) as i32
}

/// `read` into `buf` without glibc; negative on failure.
fn raw_read(fd: i32, buf: &mut [u8]) -> isize {
    raw_syscall3(
        libc::SYS_read,
        fd as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
    )
}

/// `write(2, buf)` without glibc; a failed write loses only these bytes.
pub fn raw_write_stderr(buf: &[u8]) {
    raw_syscall3(libc::SYS_write, 2, buf.as_ptr() as usize, buf.len());
}

/// `close` without glibc.
fn raw_close(fd: i32) {
    raw_syscall3(libc::SYS_close, fd as usize, 0, 0);
}

/// Guard below sp that `fault_report` treats as the stack (one 4 KiB page: the smallest guard a fault past sp lands in, on every supported host).
const PAGE: usize = 4096;

/// Stack words a report dumps: enough for a few frames of caller chain.
pub const STACK_WORDS: usize = 96;

/// Whether maps line `line` (`start-end perms ...`, hex) covers `addr`.
fn maps_line_covers(line: &[u8], addr: usize) -> bool {
    let hex = |s: &[u8]| {
        s.iter().try_fold(0usize, |v, c| {
            Some(v.checked_mul(16)? + (*c as char).to_digit(16)? as usize)
        })
    };
    let mut range = line
        .split(|c| *c == b' ')
        .next()
        .unwrap_or(&[])
        .split(|c| *c == b'-');
    match (range.next().and_then(hex), range.next().and_then(hex)) {
        (Some(start), Some(end)) => (start..end).contains(&addr),
        _ => false,
    }
}

/// Writes to stderr the `/proc/self/maps` lines covering `addrs`; streamed through a stack buffer.
pub fn emit_mappings(addrs: &[usize]) {
    let fd = raw_open(c"/proc/self/maps");
    if fd < 0 {
        return;
    }
    let mut buf = [0u8; 8192];
    let mut have = 0;
    loop {
        let n = raw_read(fd, &mut buf[have..]);
        if n <= 0 {
            break;
        }
        have += n as usize;
        let mut done = 0;
        while let Some(nl) = buf[done..have].iter().position(|c| *c == b'\n') {
            let line = &buf[done..=done + nl];
            if addrs.iter().any(|a| maps_line_covers(line, *a)) {
                raw_write_stderr(line);
            }
            done += nl + 1;
        }
        buf.copy_within(done..have, 0);
        have -= done;
    }
    raw_close(fd);
}

/// Writes the module line of a guest fault for `addr`, the host address of the guest pc (`atl_engine.fault_pc`; the guest pc at -B 0); 0 when the engine did not resolve it.
/// `atl-native-bridge: fault module: <name> <class>`: `name` is the base name of the mapping covering `addr` in /proc/self/maps (the process's own view of the paths), or `[anon]` (covered, no path), `[unmapped]` (nothing covers `addr`), `[unresolved]` (addr 0), or a kernel label such as `[vdso]`.
/// `class`: `ours` (the Android system and vendor trees: our runtime's libraries), `app` (the app's install and data dirs), `other` (any other path), `none` (no file). A file-backed name carries `+0x<file offset>` of `addr`; no symbol, no backtrace.
pub fn emit_module(addr: usize) {
    let mut line = [0u8; 512];
    let n = match raw_open(c"/proc/self/maps") {
        fd if fd < 0 => render(&mut line, b"[unreadable]", None, None),
        fd => {
            let n = module_text(|buf| raw_read(fd, buf), addr, &mut line);
            raw_close(fd);
            n
        }
    };
    raw_write_stderr(&line[..n]);
}

/// The module text for `addr` over the maps text `read` streams (`\n`-terminated lines, any read size), into `out`; returns its length. Stops at the first covering line.
fn module_text(mut read: impl FnMut(&mut [u8]) -> isize, addr: usize, out: &mut [u8]) -> usize {
    if addr == 0 {
        return render(out, b"[unresolved]", None, None);
    }
    let mut buf = [0u8; 8192];
    let mut have = 0;
    loop {
        let n = read(&mut buf[have..]);
        if n <= 0 {
            break;
        }
        have += n as usize;
        let mut done = 0;
        while let Some(nl) = buf[done..have].iter().position(|c| *c == b'\n') {
            if let Some(len) = covering_text(&buf[done..=done + nl], addr, out) {
                return len;
            }
            done += nl + 1;
        }
        buf.copy_within(done..have, 0);
        have -= done;
    }
    if let Some(len) = covering_text(&buf[..have], addr, out) {
        return len;
    }
    render(out, b"[unmapped]", None, None)
}

/// The module text of the maps line covering `addr`, into `out`; None when `line` does not cover it.
fn covering_text(line: &[u8], addr: usize, out: &mut [u8]) -> Option<usize> {
    if !maps_line_covers(line, addr) {
        return None;
    }
    let (name, class) = describe(path_field(line));
    let offset = (!name.starts_with(b"["))
        .then(|| file_offset(line, addr))
        .flatten();
    Some(render(out, name, offset, class))
}

/// The file offset of `addr` in the maps line covering it: `addr - start + offset` (fields 1 and 3, hex).
fn file_offset(line: &[u8], addr: usize) -> Option<usize> {
    let hex = |s: &[u8]| usize::from_str_radix(std::str::from_utf8(s).ok()?, 16).ok();
    let mut fields = line.split(|c| *c == b' ');
    let start = hex(fields.next()?.split(|c| *c == b'-').next()?)?;
    let off = hex(fields.nth(1)?)?;
    Some(addr - start + off)
}

/// The path of a maps line: the text after its five leading fields (`start-end perms offset dev inode`). Empty for an anonymous mapping.
fn path_field(line: &[u8]) -> &[u8] {
    let mut rest = line;
    for _ in 0..5 {
        rest = rest.trim_ascii_start();
        let end = rest
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(rest.len());
        rest = &rest[end..];
    }
    rest.trim_ascii()
}

/// The name and class of a maps path: the base name of a file with its class ([`class_of`]); a `[...]` kernel label is `other`; no path is `[anon]` with no class.
fn describe(path: &[u8]) -> (&[u8], Option<Class>) {
    if path.is_empty() {
        (&b"[anon]"[..], None)
    } else if path.starts_with(b"[") {
        (path, Some(Class::Other))
    } else {
        let base = path.rsplit(|c| *c == b'/').next().unwrap_or(path);
        (base, Some(class_of(path)))
    }
}

/// Class of a guest fault's module, by its path ([`class_of`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    /// Our runtime's files: the Android system and vendor trees.
    Ours,
    /// The app's own files: its install and data dirs.
    App,
    /// Any other path.
    Other,
}

/// What a file is by its path, through the Android paths of `atl_android_paths` (the process's view, see [`emit_module`]): `ours` under the system and vendor partitions, `app` under `/data/app` (install) and `/data/user`, `/data/user_de` (data), else `other`.
fn class_of(path: &[u8]) -> Class {
    use atl_android_paths as p;
    if [p::SYSTEM, p::VENDOR, p::PRODUCT, p::SYSTEM_EXT]
        .iter()
        .any(|root| under(path, root))
    {
        Class::Ours
    } else if [p::DATA_APP, p::DATA_USER, p::DATA_USER_DE]
        .iter()
        .any(|root| under(path, root))
    {
        Class::App
    } else {
        Class::Other
    }
}

/// Whether `path` lies inside directory `root` (the prefix must end at a `/`).
fn under(path: &[u8], root: &str) -> bool {
    path.strip_prefix(root.as_bytes())
        .is_some_and(|rest| rest.starts_with(b"/"))
}

/// Writes `atl-native-bridge: fault module: <name>[+0x<offset>] <class>` and a newline into `out`; returns the length written, cut short when `out` is too small. `class` None prints `none`.
fn render(out: &mut [u8], name: &[u8], offset: Option<usize>, class: Option<Class>) -> usize {
    let total = out.len();
    let text: &[u8] = match class {
        Some(Class::Ours) => b"ours",
        Some(Class::App) => b"app",
        Some(Class::Other) => b"other",
        None => b"none",
    };
    let mut w = out;
    let _ = w.write_all(b"atl-native-bridge: fault module: ");
    let _ = w.write_all(name);
    if let Some(off) = offset {
        let _ = write!(w, "+{off:#x}");
    }
    let _ = w.write_all(b" ");
    let _ = w.write_all(text);
    let _ = w.write_all(b"\n");
    total - w.len()
}

#[cfg(test)]
mod tests {
    use super::{
        Class, REPORTED_PCS, ReportedPcs, Seen, class_of, maps_line_covers, module_text,
        path_field, report_once,
    };

    /// First / repeat per pc, pc 0 included; a full table refuses a new pc and still knows the old ones.
    #[test]
    fn a_pc_is_reported_once_until_the_table_is_full() {
        let t = ReportedPcs::new();
        assert_eq!(t.admit(0), Seen::First);
        assert_eq!(t.admit(0), Seen::Repeat);
        for pc in 1..REPORTED_PCS {
            assert_eq!(t.admit(pc * 4), Seen::First);
        }
        assert_eq!(t.admit(REPORTED_PCS * 4), Seen::Full);
        assert_eq!(t.admit(4), Seen::Repeat);
        assert_eq!(t.admit(0), Seen::Repeat);
    }

    /// The first fault of a pc runs the full report (the only path that reads maps) and writes nothing itself; a later one skips it and writes one line in one call.
    #[test]
    fn a_repeat_writes_one_line_and_no_full_report() {
        let t = ReportedPcs::new();
        let (mut fulls, mut writes) = (0, Vec::new());
        for _ in 0..3 {
            // SAFETY: a null siginfo is allowed.
            unsafe {
                report_once(
                    &t,
                    11,
                    std::ptr::null(),
                    0x1234,
                    || fulls += 1,
                    |line| writes.push(String::from_utf8(line.to_vec()).expect("ascii")),
                )
            };
        }
        assert_eq!(fulls, 1);
        assert_eq!(writes.len(), 2);
        for line in &writes {
            assert!(
                line.starts_with("atl-native-bridge: guest fault (short): sig 11 code 0 addr 0x0 guest pc 0x1234 tid "),
                "{line}"
            );
            assert!(
                line.ends_with(": full report of this pc earlier\n"),
                "{line}"
            );
            assert_eq!(line.matches('\n').count(), 1);
        }
    }

    /// proc(5): the range is `start-end`, end exclusive; a line without one covers nothing.
    #[test]
    fn maps_range_is_half_open() {
        let line = b"7f00-7f10 r-xp 00000000 08:30 1 /lib/x.so\n";
        assert!(maps_line_covers(line, 0x7f00));
        assert!(maps_line_covers(line, 0x7f0f));
        assert!(!maps_line_covers(line, 0x7f10));
        assert!(!maps_line_covers(b"not a mapping\n", 0x7f00));
    }

    /// Fixture `/proc/self/maps` of a process: the platform's files, an app's library, a `/tmp` file, anonymous memory, a kernel label. The Android paths come from `atl_android_paths` (the android-paths gate rejects path literals in tests too).
    fn maps() -> String {
        use atl_android_paths as p;
        [
            format!("00400000-00401000 r-xp 00000000 08:30 1 {}/bin/linker64", p::SYSTEM),
            format!("00401000-00402000 rw-p 00001000 08:30 1 {}/bin/linker64", p::SYSTEM),
            format!("00402000-00403000 r-xp 00000000 08:30 2 {}/com.example-1/lib/arm64/libpairipcore.so", p::DATA_APP),
            "7f000000-7f001000 rw-p 00000000 00:00 0".to_owned(),
            "7f001000-7f002000 r-xp 00000000 08:30 3 /tmp/plain.so".to_owned(),
            format!("7f002000-7f003000 r-xp 00000000 08:30 4 {}/lib64/libc.so", p::SYSTEM),
            "7f003000-7f004000 r--p 00000000 00:00 0 [vdso]".to_owned(),
        ]
        .iter()
        .map(|line| format!("{line}\n"))
        .collect()
    }

    /// `read` for [`module_text`] over `maps`, at most `chunk` bytes a read, so lines split across reads.
    fn reader<'a>(maps: &'a [u8], chunk: usize) -> impl FnMut(&mut [u8]) -> isize + 'a {
        let mut at = 0;
        move |buf: &mut [u8]| {
            let n = buf.len().min(chunk).min(maps.len() - at);
            buf[..n].copy_from_slice(&maps[at..at + n]);
            at += n;
            n as isize
        }
    }

    fn module(addr: usize) -> String {
        let mut out = [0u8; 512];
        let text = maps();
        let n = module_text(reader(text.as_bytes(), 7), addr, &mut out);
        String::from_utf8_lossy(&out[..n]).into_owned()
    }

    fn line(name: &str, class: &str) -> String {
        format!("atl-native-bridge: fault module: {name} {class}\n")
    }

    /// The covering mapping names the module; ranges are half-open, so a pc at a mapping's end belongs to the next mapping or to none.
    #[test]
    fn module_names_the_covering_mapping() {
        assert_eq!(module(0x0040_0000), line("linker64+0x0", "ours"));
        assert_eq!(module(0x0040_1fff), line("linker64+0x1fff", "ours"));
        assert_eq!(module(0x0040_2000), line("libpairipcore.so+0x0", "app"));
        assert_eq!(module(0x0040_2fff), line("libpairipcore.so+0xfff", "app"));
        assert_eq!(module(0x0040_3000), line("[unmapped]", "none"));
        assert_eq!(module(0x7f00_0fff), line("[anon]", "none"));
        assert_eq!(module(0x7f00_1000), line("plain.so+0x0", "other"));
        assert_eq!(module(0x7f00_2abc), line("libc.so+0xabc", "ours"));
        assert_eq!(module(0x7f00_3000), line("[vdso]", "other"));
        assert_eq!(module(0x7e00_0000), line("[unmapped]", "none"));
    }

    /// Address 0 is the engine's "unresolved" answer, not a mapping.
    #[test]
    fn unresolved_pc_is_named_as_such() {
        assert_eq!(module(0), line("[unresolved]", "none"));
    }

    /// The class is the path prefix in the Android tree: the system and vendor partitions are ours, the app's install and data dirs are app; a sibling name (`/system2`, `/data/application`) is not inside a root.
    #[test]
    fn class_follows_the_android_path_prefix() {
        use atl_android_paths as p;
        for path in [
            format!("{}/lib64/libc.so", p::SYSTEM),
            format!("{}/lib64/egl/libEGL_atl.so", p::VENDOR),
            format!("{}/lib64/x.so", p::SYSTEM_EXT),
        ] {
            assert_eq!(class_of(path.as_bytes()), Class::Ours, "{path}");
        }
        for path in [
            format!("{}/com.example-1/lib/arm64/libpairipcore.so", p::DATA_APP),
            format!("{}/0/com.example/files/x.so", p::DATA_USER),
            format!("{}/0/com.example/x.so", p::DATA_USER_DE),
        ] {
            assert_eq!(class_of(path.as_bytes()), Class::App, "{path}");
        }
        for path in [
            format!("{}2/lib64/x.so", p::SYSTEM),
            format!("{}lication/x.so", p::DATA_APP),
            format!("{}/misc/keystore/x", p::DATA),
            "/tmp/plain.so".to_owned(),
        ] {
            assert_eq!(class_of(path.as_bytes()), Class::Other, "{path}");
        }
    }

    /// The path keeps its inner spaces; the five fields before it do not.
    #[test]
    fn path_is_the_text_after_five_fields() {
        let path = format!("{}/a b/lib x.so", atl_android_paths::DATA_APP);
        let line = format!("00400000-00401000 r-xp 00000000 08:30 1 {path}\n");
        assert_eq!(path_field(line.as_bytes()), path.as_bytes());
    }
}
