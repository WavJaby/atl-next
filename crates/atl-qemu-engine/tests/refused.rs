// SPDX-License-Identifier: AGPL-3.0-or-later
//! Refused misaligned accesses (riscv64 host), harness-less, on the engine `.so` through its C ABI: a memory range that refuses every misaligned access, as a hart does for device / PCIe memory, modelled in user space, so it needs no board and runs under `qemu-riscv64`.
//! Model: one memfd mapped twice, the guest's view with no access rights and a hidden writable one. Every access of the view, translated code's and QEMU's helpers' alike, faults into [`on_fault`]: an aligned one is done on the hidden view and stepped over; a misaligned one is counted and handed to the engine as Linux reports a hart's access fault (SEGV_ACCERR, si_addr = the instruction's own address, arch/riscv/kernel/traps.c).
//! Env (xtask qemu_spike.rs sets it; without it the run prints SKIP): `ATL_ENGINE_SO`, `ATL_REFUSED_FIXTURE` = the static guest program (testdata/qemu-spike/refused.c), whose table names the guest functions; `ATL_REFUSED_ONLY` = the gates to run, all when unset; `ATL_REFUSED_WORD` set = the range refuses aligned 4-byte accesses too, so the pieces of a split 8-byte access: gate 3 must turn red there.
//! Gates, one line each, `refused: (x) ok` or `refused: (x) FAIL <why>`:
//! (D) the model's decoder on known encodings; (1) the measured loop, 1000 `st1 {v.4s}` / `vst1.32` at a 12-byte stride: the range equals an independently computed image; (2) that loop was refused once;
//! (3) every store and load shape at every offset the instruction allows: the right bytes, at most one refusal per instruction; (4) a range that refuses aligned accesses too: the guest gets its SIGSEGV after at most 2 refusals, in translated code and in QEMU's helper;
//! (5) 4 threads on one fresh site; (6) a store across the end of the mapping, on a split site: fault address, pc and base register; (7) unmapped, read-only and no-access pages, on a fresh and on a split site;
//! (8) guest state across the restart: registers, base write-back, flags, FP status, an open exclusive, Thumb IT state; (9) a site is forgotten with its code: rewritten, unmapped; (H) host code refused on a guest thread: the engine declines it.
#![allow(clippy::print_stdout, reason = "test harness output is its verdict")]

#[cfg(all(feature = "qemu", target_arch = "riscv64"))]
#[path = "refused/decode.rs"]
mod decode;

#[cfg(all(feature = "qemu", target_arch = "riscv64"))]
mod refused {
    use std::ffi::{CString, c_int, c_void};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use atl_engine_api::{
        ABI_MAJOR, ABI_MINOR, AtlCpu, AtlEngine, AtlEngineHandle, AtlEntry, AtlHost, AtlLanes,
        AtlStack, AtlTrap, PROT_READ, PROT_WRITE, TrapKind, check_engine_table,
    };

    use super::decode::{Access, decode, self_check};

    /// A guest word: the table's, and a pointer's.
    #[cfg(atl_qe_guest = "arm")]
    type Word = u32;
    #[cfg(not(atl_qe_guest = "arm"))]
    type Word = u64;

    /// Gate (1): passes and stride of the measured loop (Temple Run's vertex copy: 12-byte vertices written 16 bytes at a time).
    const PASSES: usize = 1000;
    const STRIDE: usize = 12;
    /// The refusing range: the loop's PASSES * STRIDE + 4 bytes, in whole pages.
    const VIEW_LEN: usize = 16 << 10;
    /// Refusals before the run is called a loop. One per site: the fixture has under 40 accessing instructions, and the threads gate adds at most 3.
    const REFUSAL_CAP: u64 = 100;
    /// Threads of gate (5).
    const THREADS: usize = 4;
    const PAGE: usize = 4096;
    /// `si_code` of an unmapped address (uapi asm-generic/siginfo.h).
    const SEGV_MAPERR: c_int = 1;
    /// `si_code` of a protection violation (uapi asm-generic/siginfo.h).
    const SEGV_ACCERR: c_int = 2;

    static TABLE: AtomicU64 = AtomicU64::new(0);
    static FAULT: AtomicUsize = AtomicUsize::new(0);
    static VIEW: AtomicUsize = AtomicUsize::new(0);
    static HIDDEN: AtomicUsize = AtomicUsize::new(0);
    static REFUSED: AtomicU64 = AtomicU64::new(0);
    static ALLOWED: AtomicU64 = AtomicU64::new(0);
    /// Widths in bytes, or-ed, whose aligned accesses the range refuses as well.
    static REFUSED_WIDTHS: AtomicUsize = AtomicUsize::new(0);
    /// Refusals of gate (1)'s loop.
    static LOOP_REFUSED: AtomicU64 = AtomicU64::new(0);
    /// Refused accesses of host code the engine declined.
    static DECLINED: AtomicU64 = AtomicU64::new(0);
    /// Gate (H) is running: a declined refusal is expected and stepped over.
    static HOST_ACCESS: AtomicBool = AtomicBool::new(false);

    /// Ends the run from signal context: a line, then exit status 1.
    fn stop(msg: &str) -> ! {
        // SAFETY: write(2) of a live buffer, then an async-signal-safe exit.
        unsafe {
            libc::write(1, msg.as_ptr().cast(), msg.len());
            libc::_exit(1)
        }
    }

    /// Does the aligned access `a` at `at` (hidden view) on the registers `x` (`x[0]` = pc, `x[r]` = r).
    ///
    /// # Safety
    /// `at` is a mapped, writable address aligned to the access.
    unsafe fn perform(x: &mut [u64; 32], a: Access, at: usize) {
        // SAFETY: the caller's.
        unsafe {
            if a.store {
                let v = if a.reg == 0 { 0 } else { x[usize::from(a.reg)] };
                match a.width {
                    1 => (at as *mut u8).write_volatile(v as u8),
                    2 => (at as *mut u16).write_volatile(v as u16),
                    4 => (at as *mut u32).write_volatile(v as u32),
                    _ => (at as *mut u64).write_volatile(v),
                }
            } else {
                let v = match (a.width, a.signed) {
                    (1, false) => u64::from((at as *const u8).read_volatile()),
                    (1, true) => (at as *const i8).read_volatile() as u64,
                    (2, false) => u64::from((at as *const u16).read_volatile()),
                    (2, true) => (at as *const i16).read_volatile() as u64,
                    (4, false) => u64::from((at as *const u32).read_volatile()),
                    (4, true) => (at as *const i32).read_volatile() as u64,
                    _ => (at as *const u64).read_volatile(),
                };
                if a.reg != 0 {
                    x[usize::from(a.reg)] = v;
                }
            }
        }
        x[0] += u64::from(a.len);
    }

    /// The process's SIGSEGV handler: the model, then the engine.
    extern "C" fn on_fault(sig: c_int, info: *mut libc::siginfo_t, uc: *mut c_void) {
        // SAFETY: this delivery's siginfo and ucontext.
        let (addr, x) = unsafe {
            (
                (*info).si_addr() as usize,
                &mut (*uc.cast::<libc::ucontext_t>()).uc_mcontext.__gregs,
            )
        };
        let view = VIEW.load(Ordering::Relaxed);
        let mut insn_len = 0;
        if view != 0 && (view..view + VIEW_LEN).contains(&addr) {
            let pc = x[0] as usize;
            // SAFETY: pc is the instruction that just executed; its second halfword is read only when it has one.
            let insn = unsafe {
                decode((pc as *const u16).read(), || {
                    ((pc + 2) as *const u16).read()
                })
            };
            let Some(a) = insn else {
                stop(
                    "refused: FAIL the range was accessed by an instruction the model does not know\n",
                );
            };
            insn_len = u64::from(a.len);
            let ea = x[usize::from(a.base)].wrapping_add(a.offset as u64) as usize;
            if ea.is_multiple_of(usize::from(a.width))
                && usize::from(a.width) & REFUSED_WIDTHS.load(Ordering::Relaxed) == 0
            {
                ALLOWED.fetch_add(1, Ordering::Relaxed);
                // SAFETY: ea lies in the view (its fault address), aligned, so the whole access does; the hidden view maps the same bytes.
                unsafe { perform(x, a, HIDDEN.load(Ordering::Relaxed) + (ea - view)) };
                return;
            }
            if REFUSED.fetch_add(1, Ordering::Relaxed) >= REFUSAL_CAP {
                stop("refused: FAIL refusal cap reached: a site keeps being refused\n");
            }
            // SAFETY: this delivery's siginfo; si_addr is the word after the three ints and padding (uapi siginfo.h, 64-bit).
            unsafe {
                (*info).si_code = SEGV_ACCERR;
                info.cast::<usize>().add(2).write(pc);
            }
        }
        let f = FAULT.load(Ordering::Relaxed);
        if f == 0 {
            stop("refused: FAIL a fault before the engine was up\n");
        }
        // SAFETY: the table's `fault`, stored by `run`.
        let f: unsafe extern "C" fn(c_int, *mut c_void, *mut c_void) -> bool =
            unsafe { std::mem::transmute(f) };
        // SAFETY: the kernel's siginfo and ucontext of this delivery (the ABI's fault); it may leave by longjmp, nothing here has a destructor.
        if !unsafe { f(sig, info.cast(), uc) } {
            if insn_len == 0 || !HOST_ACCESS.load(Ordering::Relaxed) {
                stop("refused: FAIL the engine declined a fault\n");
            }
            DECLINED.fetch_add(1, Ordering::Relaxed);
            x[0] += insn_len;
        }
    }

    unsafe extern "C" fn trap(_: *mut c_void, kind: u32, _: u32, regs: *const u64) -> u64 {
        if kind == TrapKind::Boot as u32 {
            // SAFETY: regs points at the eight registers the ABI passes.
            TABLE.store(unsafe { *regs }, Ordering::SeqCst);
        }
        0
    }

    unsafe extern "C" fn trap_ex(
        _: *mut c_void,
        _: u32,
        _: u32,
        _: *mut AtlTrap,
        _: *mut AtlLanes,
    ) {
    }

    unsafe extern "C" fn fault_report(_: *mut c_void, _: c_int, _: *mut c_void, _: *mut c_void) {}

    unsafe extern "C" fn no_entry(_: *mut c_void, _: u32, _: *mut AtlEntry) -> c_int {
        1
    }

    fn env(name: &str) -> Result<CString, String> {
        let v = std::env::var(name).map_err(|_| format!("{name} unset"))?;
        CString::new(v).map_err(|e| e.to_string())
    }

    /// Entry `i` of the fixture's table.
    fn word(i: usize) -> usize {
        // SAFETY: the table is a static array of the parked guest program (identity addresses), read inside its bounds.
        unsafe { (TABLE.load(Ordering::SeqCst) as *const Word).add(i).read() as usize }
    }

    /// The table's entries after its accessor rows, in its order.
    #[derive(Clone, Copy)]
    enum Fx {
        LoopMt,
        PostAll,
        PostEnd,
        PostSt,
        PostLd,
        PostCode,
        State,
        It,
        Sys,
        SegvAction,
        Record,
    }

    fn fx(f: Fx) -> usize {
        word(2 + word(1) * 6 + f as usize)
    }

    fn refusals() -> u64 {
        REFUSED.load(Ordering::SeqCst)
    }

    /// Err unless `got` == `want`.
    fn same<T: PartialEq + std::fmt::Debug>(what: &str, got: T, want: T) -> Result<(), String> {
        if got == want {
            Ok(())
        } else {
            Err(format!("{what}: {got:x?}, want {want:x?}"))
        }
    }

    /// Guest syscall numbers.
    #[cfg(atl_qe_guest = "arm")]
    mod nr {
        pub const RT_SIGACTION: usize = 174;
        pub const MUNMAP: usize = 91;
        pub const MPROTECT: usize = 125;
        /// mmap2: the offset is in pages; 0 here.
        pub const MMAP: usize = 192;
    }
    #[cfg(not(atl_qe_guest = "arm"))]
    mod nr {
        pub const RT_SIGACTION: usize = 134;
        pub const MUNMAP: usize = 215;
        pub const MPROTECT: usize = 226;
        pub const MMAP: usize = 222;
    }

    /// The booted engine, one attached
    /// The booted engine, one attached CPU, the refusing range and a page of ordinary guest memory.
    struct Run {
        table: &'static AtlEngine,
        engine: *mut AtlEngineHandle,
        cpu: *mut AtlCpu,
        view: usize,
        scratch: usize,
    }

    /// Runs the guest function `f` on `cpu`, the calling thread's.
    fn guest_call(
        table: &AtlEngine,
        engine: *mut AtlEngineHandle,
        cpu: *mut AtlCpu,
        f: usize,
        args: &[usize],
    ) {
        // SAFETY: AtlLanes is plain integers.
        let mut lanes: AtlLanes = unsafe { std::mem::zeroed() };
        for (lane, a) in lanes.regs.iter_mut().zip(args) {
            *lane = *a as u64;
        }
        let mut tp = 0u64;
        let call = table.call_ex.expect("call_ex");
        // SAFETY: engine and cpu are live, on the attaching thread; f is a fixture function that uses no thread pointer.
        unsafe {
            call(
                engine,
                cpu,
                &mut tp,
                f as u64,
                &mut lanes,
                std::ptr::null(),
                0,
            )
        };
    }

    impl Run {
        fn window(
            table: &AtlEngine,
            engine: *mut AtlEngineHandle,
            len: usize,
        ) -> Result<usize, String> {
            let mut at = 0u64;
            let map = table.map_window.ok_or("no map_window")?;
            // SAFETY: engine is live; at is a live out parameter.
            match unsafe { map(engine, len as u64, PROT_READ | PROT_WRITE, &mut at) } {
                0 => Ok(at as usize),
                rc => Err(format!("map_window: {rc}")),
            }
        }

        fn boot() -> Result<Run, String> {
            let (so, exe) = (env("ATL_ENGINE_SO")?, env("ATL_REFUSED_FIXTURE")?);
            // SAFETY: so is NUL-terminated.
            let handle = unsafe { libc::dlopen(so.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if handle.is_null() {
                return Err("dlopen the engine failed".to_owned());
            }
            // SAFETY: handle is live; the name is NUL-terminated.
            let table = unsafe { libc::dlsym(handle, c"atl_engine".as_ptr()) }.cast::<AtlEngine>();
            // SAFETY: the engine's exported static, or null.
            let table = unsafe { table.as_ref() }.ok_or("no atl_engine")?;
            check_engine_table(table)?;
            FAULT.store(table.fault.ok_or("no fault")? as usize, Ordering::SeqCst);
            // the action before QEMU: the engine puts it back at BOOT
            // SAFETY: a zeroed sigaction with a three-argument handler and SA_SIGINFO.
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = on_fault as *const () as usize;
                act.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                libc::sigfillset(&mut act.sa_mask);
                if libc::sigaction(libc::SIGSEGV, &act, std::ptr::null_mut()) != 0 {
                    return Err("sigaction failed".to_owned());
                }
            }
            let host = AtlHost {
                major: ABI_MAJOR,
                minor: ABI_MINOR,
                size: size_of::<AtlHost>() as u32,
                ctx: std::ptr::null_mut(),
                trap: Some(trap),
                trap_ex: Some(trap_ex),
                fault_report: Some(fault_report),
                entry: Some(no_entry),
                flags: 0,
            };
            let mut engine = std::ptr::null_mut();
            // SAFETY: host, exe and engine outlive the call.
            let rc = unsafe { table.create.ok_or("no create")?(&host, exe.as_ptr(), &mut engine) };
            if rc != 0 || TABLE.load(Ordering::SeqCst) == 0 {
                return Err(format!("create: {rc}, or no BOOT"));
            }
            let mut cpu = std::ptr::null_mut();
            let mut stack = AtlStack::default();
            // SAFETY: engine is live; stack and cpu are live locals.
            let rc =
                unsafe { table.attach_ex.ok_or("no attach_ex")?(engine, &mut stack, &mut cpu) };
            if rc != 0 {
                return Err(format!("attach_ex: {rc}"));
            }
            let scratch = Run::window(table, engine, 4096)?;
            // one page more, which gate (6) unmaps
            let view = Run::window(table, engine, VIEW_LEN + PAGE)?;
            // SAFETY: a fresh memfd of VIEW_LEN bytes; the fixed mapping replaces the window just made, the other is new.
            let hidden = unsafe {
                let fd = libc::memfd_create(c"refused".as_ptr(), 0);
                if fd < 0 || libc::ftruncate(fd, VIEW_LEN as libc::off_t) != 0 {
                    return Err("memfd failed".to_owned());
                }
                let rw = libc::PROT_READ | libc::PROT_WRITE;
                let fixed = libc::MAP_SHARED | libc::MAP_FIXED;
                let v = libc::mmap(view as *mut c_void, VIEW_LEN, libc::PROT_NONE, fixed, fd, 0);
                let h = libc::mmap(std::ptr::null_mut(), VIEW_LEN, rw, libc::MAP_SHARED, fd, 0);
                if v == libc::MAP_FAILED || h == libc::MAP_FAILED {
                    return Err("mapping the memfd failed".to_owned());
                }
                h as usize
            };
            HIDDEN.store(hidden, Ordering::SeqCst);
            VIEW.store(view, Ordering::SeqCst);
            Ok(Run {
                table,
                engine,
                cpu,
                view,
                scratch,
            })
        }

        fn call(&self, f: usize, args: &[usize]) {
            guest_call(self.table, self.engine, self.cpu, f, args);
        }

        fn hidden(&self) -> &'static mut [u8] {
            // SAFETY: the hidden view, mapped for good; no guest code runs while the slice is used.
            unsafe {
                std::slice::from_raw_parts_mut(HIDDEN.load(Ordering::SeqCst) as *mut u8, VIEW_LEN)
            }
        }

        fn scratch(&self) -> &'static mut [u8] {
            // SAFETY: as `hidden`, the ordinary page.
            unsafe { std::slice::from_raw_parts_mut(self.scratch as *mut u8, 64) }
        }

        /// (1), (2): pass i stores the words 4i .. 4i+3 at 12 * i.
        fn gate_1(&self) -> Result<String, String> {
            self.hidden().fill(0xee);
            let before = REFUSED.load(Ordering::SeqCst);
            self.call(word(0), &[self.view, PASSES, STRIDE]);
            let refused = REFUSED.load(Ordering::SeqCst) - before;
            let mut want = vec![0xee; VIEW_LEN];
            for i in 0..PASSES {
                for lane in 0..4 {
                    let at = i * STRIDE + lane * 4;
                    want[at..at + 4].copy_from_slice(&((4 * i + lane) as u32).to_le_bytes());
                }
            }
            if self.hidden()[..] != want[..] {
                return Err("the range differs from the image".to_owned());
            }
            LOOP_REFUSED.store(refused, Ordering::SeqCst);
            if refused == 0 {
                return Err("no refusal: the model did not refuse".to_owned());
            }
            Ok(format!("{refused} refusals in {PASSES} passes"))
        }

        /// (2): what the first run of the loop cost.
        fn gate_2(&self) -> Result<String, String> {
            if LOOP_REFUSED.load(Ordering::SeqCst) == 0 {
                self.gate_1()?;
            }
            let refused = LOOP_REFUSED.load(Ordering::SeqCst);
            same("refusals of the loop's site", refused, 1)?;
            Ok("1 refusal".to_owned())
        }

        /// (3): each accessor of the table at each offset 0..16 its step allows.
        fn gate_3(&self) -> Result<String, String> {
            let before = REFUSED.load(Ordering::SeqCst);
            // distinct bytes with the top bit set in every element, so a wrong extension shows
            let pattern: Vec<u8> = (0..64).map(|i| 0x80 | i as u8).collect();
            for row in 0..word(1) {
                let field = |k: usize| word(2 + row * 6 + k);
                let (f, kind, elem, count, out, step) =
                    (field(0), field(1), field(2), field(3), field(4), field(5));
                let len = elem * count;
                let before = refusals();
                for off in (0..16usize).step_by(step) {
                    let how = if off.is_multiple_of(8) {
                        "aligned"
                    } else {
                        "split"
                    };
                    let at = format!("row {row} {how} offset {off}");
                    if kind == 0 {
                        self.hidden()[..64].fill(0);
                        self.scratch().copy_from_slice(&pattern);
                        self.call(f, &[self.view + off, self.scratch]);
                        let mut want = [0u8; 64];
                        want[off..off + len].copy_from_slice(&pattern[..len]);
                        if self.hidden()[..64] != want {
                            return Err(format!("{at}: store {:x?}", &self.hidden()[..64]));
                        }
                    } else {
                        self.hidden()[..64].copy_from_slice(&pattern);
                        self.scratch().fill(0);
                        self.call(f, &[self.view + off, self.scratch]);
                        let ext = if kind == 2 { 0xff } else { 0 };
                        let mut want = [0u8; 64];
                        for i in 0..count {
                            let slot = &mut want[i * out..(i + 1) * out];
                            slot.fill(ext);
                            slot[..elem].copy_from_slice(&pattern[off + i * elem..][..elem]);
                        }
                        if self.scratch()[..] != want {
                            return Err(format!("{at}: load {:x?}", self.scratch()));
                        }
                    }
                }
                if refusals() - before > 1 {
                    return Err(format!("row {row}: refused more than once"));
                }
            }
            Ok(format!(
                "{} accessors, {} refusals",
                word(1),
                REFUSED.load(Ordering::SeqCst) - before
            ))
        }

        fn window_of(&self, len: usize) -> Result<usize, String> {
            Run::window(self.table, self.engine, len)
        }

        /// A guest syscall; Err for a negative result.
        fn sys(&self, words: [usize; 7]) -> Result<usize, String> {
            let at = self.scratch + 2048;
            let args = at as *mut Word;
            for (i, w) in words.into_iter().enumerate() {
                // SAFETY: the ordinary page, 7 words inside it; no guest code runs now.
                unsafe { args.add(i).write_volatile(w as Word) };
            }
            self.call(fx(Fx::Sys), &[at]);
            // SAFETY: as above.
            let ret = unsafe { args.read_volatile() };
            if ret > Word::MAX - 4096 {
                return Err(format!("guest syscall {}: {ret:#x}", words[0]));
            }
            Ok(ret as usize)
        }

        /// The guest's SIGSEGV handler: from here on a guest fault is recorded and the faulting function returns.
        fn catch_segv(&self) -> Result<(), String> {
            let sig = libc::SIGSEGV as usize;
            self.sys([nr::RT_SIGACTION, sig, fx(Fx::SegvAction), 0, 8, 0, 0])
                .map(|_| ())
        }

        /// Calls `f` (its first instruction accesses `at` and writes the base back) and checks that the guest took one SIGSEGV there: address (None: a refusal, which names no data address), code, pc, base register untouched.
        fn faults(&self, f: Fx, at: usize, want: Option<(usize, c_int)>) -> Result<(), String> {
            let rec = |i: usize| {
                // SAFETY: the fixture's record, 5 words; no guest code runs now.
                unsafe { (fx(Fx::Record) as *const Word).add(i).read_volatile() as usize }
            };
            let before = rec(0);
            self.call(fx(f), &[at]);
            same("guest SIGSEGVs", rec(0) - before, 1)?;
            if let Some((addr, code)) = want {
                same("si_addr", rec(1), addr)?;
                same("si_code", rec(2), code as usize)?;
            }
            same("pc", rec(3), fx(f))?;
            same("base register", rec(4), at)
        }

        /// (4)
        fn gate_4(&self) -> Result<String, String> {
            REFUSED_WIDTHS.store(4 | 8, Ordering::SeqCst);
            let mut seen = Vec::new();
            // aligned on a fresh site, the same on the split site, then misaligned: refused in the helper
            for (off, most) in [(0, 2), (0, 1), (4, 1)] {
                let before = refusals();
                self.faults(Fx::PostAll, self.view + off, None)?;
                seen.push(refusals() - before);
                if refusals() - before > most {
                    return Err(format!("offset {off}: {seen:?} refusals, want <= {most}"));
                }
            }
            REFUSED_WIDTHS.store(0, Ordering::SeqCst);
            Ok(format!("{seen:?} refusals before the guest's SIGSEGV"))
        }

        /// (5): each thread runs the loop on its own quarter.
        fn gate_5(&self) -> Result<String, String> {
            let quarter = VIEW_LEN / THREADS;
            let passes = (quarter - 16) / STRIDE;
            self.hidden().fill(0xee);
            let before = refusals();
            let start = std::sync::Barrier::new(THREADS);
            let (table, engine, view) = (self.table, self.engine as usize, self.view);
            std::thread::scope(|s| {
                let run = |t: usize| {
                    let start = &start;
                    s.spawn(move || {
                        let engine = engine as *mut AtlEngineHandle;
                        let mut cpu = std::ptr::null_mut();
                        let mut stack = AtlStack::default();
                        // SAFETY: engine is live; stack and cpu are live locals.
                        let rc = unsafe {
                            table.attach_ex.expect("attach_ex")(engine, &mut stack, &mut cpu)
                        };
                        start.wait();
                        if rc != 0 {
                            return Err(format!("attach_ex: {rc}"));
                        }
                        let args = [view + t * quarter, passes, STRIDE];
                        guest_call(table, engine, cpu, fx(Fx::LoopMt), &args);
                        // SAFETY: this thread's own CPU, no guest code on it.
                        unsafe { table.detach.expect("detach")(engine, cpu) };
                        Ok(())
                    })
                };
                let threads: Vec<_> = (0..THREADS).map(run).collect();
                threads
                    .into_iter()
                    .try_for_each(|t| t.join().map_err(|_| "a thread died".to_owned())?)
            })?;
            let mut want = vec![0xee; VIEW_LEN];
            for t in 0..THREADS {
                for i in 0..passes {
                    for lane in 0..4 {
                        let at = t * quarter + i * STRIDE + lane * 4;
                        want[at..at + 4].copy_from_slice(&((4 * i + lane) as u32).to_le_bytes());
                    }
                }
            }
            if self.hidden()[..] != want[..] {
                return Err("the range differs from the image".to_owned());
            }
            let refused = refusals() - before;
            if refused == 0 || refused > THREADS as u64 {
                return Err(format!("{refused} refusals"));
            }
            Ok(format!("{refused} refusals on {THREADS} threads"))
        }

        /// One refusal at `f`, which splits the site.
        fn split_site(&self, f: usize) -> Result<(), String> {
            let before = refusals();
            self.call(f, &[self.view + 4]);
            same("refusals of a fresh site", refusals() - before, 1)
        }

        /// (6): the last 4 bytes of the range, then 12 past it.
        fn gate_6(&self) -> Result<String, String> {
            self.split_site(fx(Fx::PostEnd))?;
            let end = self.view + VIEW_LEN;
            self.sys([nr::MUNMAP, end, PAGE, 0, 0, 0, 0])?;
            let before = refusals();
            self.faults(Fx::PostEnd, end - 4, Some((end, SEGV_MAPERR)))?;
            same("refusals", refusals() - before, 0)?;
            Ok("fault at the first byte past the range".to_owned())
        }

        /// (7)
        fn gate_7(&self) -> Result<String, String> {
            let w = self.window_of(4 * PAGE)?;
            self.sys([nr::MPROTECT, w + PAGE, PAGE, PROT_READ as usize, 0, 0, 0])?;
            self.sys([nr::MPROTECT, w + 2 * PAGE, PAGE, 0, 0, 0, 0])?;
            self.sys([nr::MUNMAP, w + 3 * PAGE, PAGE, 0, 0, 0, 0])?;
            let mut n = 0;
            for (f, pages) in [
                (
                    Fx::PostSt,
                    &[(1, SEGV_ACCERR), (2, SEGV_ACCERR), (3, SEGV_MAPERR)][..],
                ),
                (Fx::PostLd, &[(2, SEGV_ACCERR), (3, SEGV_MAPERR)][..]),
            ] {
                for site in ["fresh", "split"] {
                    if site == "split" {
                        self.split_site(fx(f))?;
                    }
                    let before = refusals();
                    for &(page, code) in pages {
                        for off in [0, 4] {
                            let at = w + page * PAGE + off;
                            self.faults(f, at, Some((at, code)))
                                .map_err(|e| format!("{site} site, page {page} + {off}: {e}"))?;
                            n += 1;
                        }
                    }
                    same("refusals", refusals() - before, 0)?;
                }
            }
            Ok(format!("{n} faults with address, code, pc and base"))
        }

        /// (8)
        fn gate_8(&self) -> Result<String, String> {
            let (out, excl) = (self.scratch + 1024, self.scratch + 1280);
            self.hidden()[..64].fill(0);
            // SAFETY: the ordinary page; no guest code runs now.
            unsafe { (excl as *mut Word).write_volatile(41) };
            let before = refusals();
            self.call(fx(Fx::State), &[self.view + 4, out, excl]);
            same("state: refusals", refusals() - before, 1)?;
            // SAFETY: as above.
            let read = |at: usize| unsafe { (at as *const Word).read_volatile() as usize };
            let got: Vec<usize> = (0..6).map(|i| read(out + i * size_of::<Word>())).collect();
            // base + 16, stxr's success, N and C, QC and IXC, the two registers
            let want = vec![self.view + 20, 0, 0xa000_0000, 0x0800_0010, 0x1111, 0x2222];
            same("state", got, want)?;
            same("exclusive word", read(excl) as u32, 42)?;
            same("bytes", &self.hidden()[4..20], &[0x5a; 16][..])?;
            if fx(Fx::It) != 0 {
                let before = refusals();
                self.call(fx(Fx::It), &[self.view + 2, out]);
                same("IT: refusals", refusals() - before, 1)?;
                same("IT state", read(out), 1)?;
                let stored = &self.hidden()[2..6];
                same("IT: bytes", stored, &(out as u32).to_le_bytes()[..])?;
            }
            Ok("registers, write-back, flags, FP status, exclusive".to_owned())
        }

        /// (9): a copy of the accessor in a page of its own; rewritten in place, then unmapped and mapped again.
        fn gate_9(&self) -> Result<String, String> {
            let rwx = 7;
            let fixed_private_anonymous = 0x32;
            let code = self.window_of(PAGE)?;
            // access + return: 4 bytes each, position-independent
            let write = || {
                // SAFETY: 8 bytes of fixture code to a guest page this gate owns, mapped writable; a page write-protected for its translations faults into the engine, which unprotects it.
                unsafe {
                    (code as *mut u64)
                        .write_volatile((fx(Fx::PostCode) as *const u64).read_unaligned());
                }
            };
            self.sys([nr::MPROTECT, code, PAGE, rwx, 0, 0, 0])?;
            write();
            self.split_site(fx(Fx::PostCode))?;
            for step in ["new", "rewritten", "mapped again"] {
                match step {
                    "rewritten" => write(),
                    "mapped again" => {
                        self.sys([nr::MUNMAP, code, PAGE, 0, 0, 0, 0])?;
                        let flags = fixed_private_anonymous;
                        let at =
                            self.sys([nr::MMAP, code, PAGE, rwx, flags, u32::MAX as usize, 0])?;
                        same("mmap", at, code)?;
                        write();
                    }
                    _ => {}
                }
                self.split_site(code).map_err(|e| format!("{step}: {e}"))?;
                let before = refusals();
                self.call(code, &[self.view + 4]);
                self.call(fx(Fx::PostCode), &[self.view + 4]);
                same(step, refusals() - before, 0)?;
            }
            Ok("refused once more after each change, another page's site kept".to_owned())
        }

        /// (H): the store of this thread's own code, which has a guest CPU but runs no guest code.
        fn gate_h(&self) -> Result<String, String> {
            let before = refusals();
            HOST_ACCESS.store(true, Ordering::SeqCst);
            // SAFETY: an address in the range; the handler steps over the store.
            unsafe { std::arch::asm!("sd zero, 0({})", in(reg) self.view + 4) };
            HOST_ACCESS.store(false, Ordering::SeqCst);
            same("refusals", refusals() - before, 1)?;
            same("declined", DECLINED.load(Ordering::SeqCst), 1)?;
            Ok("declined once".to_owned())
        }
    }

    pub fn main() {
        if std::env::var_os("ATL_ENGINE_SO").is_none() {
            println!("refused: SKIP (ATL_ENGINE_SO unset)");
            return;
        }
        let run = match Run::boot().and_then(|r| r.catch_segv().map(|()| r)) {
            Ok(r) => r,
            Err(e) => {
                println!("refused: (B) FAIL {e}");
                std::process::exit(1);
            }
        };
        if std::env::var_os("ATL_REFUSED_WORD").is_some() {
            REFUSED_WIDTHS.store(4, Ordering::SeqCst);
        }
        let only = std::env::var("ATL_REFUSED_ONLY").ok();
        let gates: [(char, &dyn Fn() -> Result<String, String>); 11] = [
            ('D', &|| self_check().map(|()| "decoder".to_owned())),
            ('1', &|| run.gate_1()),
            ('2', &|| run.gate_2()),
            ('3', &|| run.gate_3()),
            ('4', &|| run.gate_4()),
            ('5', &|| run.gate_5()),
            ('6', &|| run.gate_6()),
            ('7', &|| run.gate_7()),
            ('8', &|| run.gate_8()),
            ('9', &|| run.gate_9()),
            ('H', &|| run.gate_h()),
        ];
        let mut ok = true;
        for (gate, check) in gates {
            if only.as_ref().is_some_and(|o| !o.contains(gate)) {
                continue;
            }
            match check() {
                Ok(detail) => println!("refused: ({gate}) ok\nrefused: ({gate}) {detail}"),
                Err(e) => {
                    println!("refused: ({gate}) FAIL {e}");
                    ok = false;
                }
            }
        }
        println!(
            "refused: {} aligned accesses performed",
            ALLOWED.load(Ordering::SeqCst)
        );
        std::process::exit(i32::from(!ok));
    }
}

fn main() {
    #[cfg(all(feature = "qemu", target_arch = "riscv64"))]
    refused::main();
    #[cfg(not(all(feature = "qemu", target_arch = "riscv64")))]
    println!("refused: SKIP (feature qemu off, or not a riscv64 host)");
}
