// SPDX-License-Identifier: AGPL-3.0-or-later
//! Refused misaligned accesses (riscv64 host), harness-less, on the engine `.so` through its C ABI: a memory range that refuses every misaligned access, as a hart does for device / PCIe memory, modelled in user space, so it needs no board and runs under `qemu-riscv64`.
//! Model: one memfd mapped twice, the guest's view with no access rights and a hidden writable one. Every access of the view, translated code's and QEMU's helpers' alike, faults into [`on_fault`]: an aligned one is done on the hidden view and stepped over; a misaligned one is counted and handed to the engine as Linux reports a hart's access fault (SEGV_ACCERR, si_addr = the instruction's own address, arch/riscv/kernel/traps.c).
//! Env (xtask qemu_spike.rs sets it; without it the run prints SKIP): `ATL_ENGINE_SO`, `ATL_REFUSED_FIXTURE` = the static guest program (testdata/qemu-spike/refused.c), whose table names the guest functions.
//! Gates, one line each, `refused: (x) ok` or `refused: (x) FAIL <why>`: (1) the measured loop, 1000 `st1 {v.4s}` / `vst1.32` at a 12-byte stride: the range equals an independently computed image; (3) every store and load shape at every offset the instruction allows: the right bytes.
#![allow(clippy::print_stdout, reason = "test harness output is its verdict")]

#[cfg(all(feature = "qemu", target_arch = "riscv64"))]
#[path = "refused/decode.rs"]
mod decode;

#[cfg(all(feature = "qemu", target_arch = "riscv64"))]
mod refused {
    use std::ffi::{CString, c_int, c_void};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use atl_engine_api::{
        ABI_MAJOR, ABI_MINOR, AtlCpu, AtlEngine, AtlEngineHandle, AtlHost, AtlLanes, AtlStack,
        PROT_READ, PROT_WRITE, TrapKind, check_engine_table,
    };

    use super::decode::{Access, decode};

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
    /// Refusals before the run is called a loop. Today's engine takes one per misaligned host access: at most 2 per pass of gate (1), and far fewer in gate (3).
    const REFUSAL_CAP: u64 = 4 * PASSES as u64;
    /// `si_code` of a protection violation (uapi asm-generic/siginfo.h).
    const SEGV_ACCERR: c_int = 2;

    static TABLE: AtomicU64 = AtomicU64::new(0);
    static FAULT: AtomicUsize = AtomicUsize::new(0);
    static VIEW: AtomicUsize = AtomicUsize::new(0);
    static HIDDEN: AtomicUsize = AtomicUsize::new(0);
    static REFUSED: AtomicU64 = AtomicU64::new(0);
    static ALLOWED: AtomicU64 = AtomicU64::new(0);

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
            let ea = x[usize::from(a.base)].wrapping_add(a.offset as u64) as usize;
            if ea.is_multiple_of(usize::from(a.width)) {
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
            stop("refused: FAIL the engine declined a fault\n");
        }
    }

    unsafe extern "C" fn trap(_: *mut c_void, kind: u32, _: u32, regs: *const u64) -> u64 {
        if kind == TrapKind::Boot as u32 {
            // SAFETY: regs points at the eight registers the ABI passes.
            TABLE.store(unsafe { *regs }, Ordering::SeqCst);
        }
        0
    }

    unsafe extern "C" fn trap_ex(_: *mut c_void, _: u32, _: u32, _: *mut AtlLanes) {}

    unsafe extern "C" fn fault_report(_: *mut c_void, _: c_int, _: *mut c_void, _: *mut c_void) {}

    fn env(name: &str) -> Result<CString, String> {
        let v = std::env::var(name).map_err(|_| format!("{name} unset"))?;
        CString::new(v).map_err(|e| e.to_string())
    }

    /// Entry `i` of the fixture's table.
    fn word(i: usize) -> usize {
        // SAFETY: the table is a static array of the parked guest program (identity addresses), read inside its bounds.
        unsafe { (TABLE.load(Ordering::SeqCst) as *const Word).add(i).read() as usize }
    }

    /// The booted engine, one attached CPU, the refusing range and a page of ordinary guest memory.
    struct Run {
        table: &'static AtlEngine,
        engine: *mut AtlEngineHandle,
        cpu: *mut AtlCpu,
        view: usize,
        scratch: usize,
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
                act.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                libc::sigfillset(&mut act.sa_mask);
                // the engine completes a refused access inside its handler, on the refusing view itself: those pieces reach the model as nested faults
                libc::sigdelset(&mut act.sa_mask, libc::SIGSEGV);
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
            let view = Run::window(table, engine, VIEW_LEN)?;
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
            // SAFETY: AtlLanes is plain integers.
            let mut lanes: AtlLanes = unsafe { std::mem::zeroed() };
            for (lane, a) in lanes.regs.iter_mut().zip(args) {
                *lane = *a as u64;
            }
            let mut tp = 0u64;
            let call = self.table.call_ex.expect("call_ex");
            // SAFETY: engine and cpu are live, on the attaching thread; f is a fixture function that uses no thread pointer.
            unsafe { call(self.engine, self.cpu, &mut tp, f as u64, &mut lanes) };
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

        /// (1): pass i stores the words 4i .. 4i+3 at 12 * i.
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
            if refused == 0 {
                return Err("no refusal: the model did not refuse".to_owned());
            }
            Ok(format!("{refused} refusals in {PASSES} passes"))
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
                for off in (0..16).step_by(step) {
                    let at = format!("row {row} offset {off}");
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
            }
            Ok(format!(
                "{} accessors, {} refusals",
                word(1),
                REFUSED.load(Ordering::SeqCst) - before
            ))
        }
    }

    pub fn main() {
        if std::env::var_os("ATL_ENGINE_SO").is_none() {
            println!("refused: SKIP (ATL_ENGINE_SO unset)");
            return;
        }
        let run = match Run::boot() {
            Ok(r) => r,
            Err(e) => {
                println!("refused: (B) FAIL {e}");
                std::process::exit(1);
            }
        };
        let mut ok = true;
        for (gate, r) in [('1', run.gate_1()), ('3', run.gate_3())] {
            match r {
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
