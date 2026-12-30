// SPDX-License-Identifier: AGPL-3.0-or-later
//! Always: `OUT_DIR/thunk_constants.rs`, atl-bridgegen's aarch64 and arm thunk constants (`lib.rs` `thunk`).
//! With feature `qemu`: `OUT_DIR/qemu_layout.rs`, atl-bridgegen's `layout_module` of QEMU's `target/arm/cpu.h` (`CPUArchState` and the records it holds), parsed with the exact flags the PIC build compiles its target's `linux-user/<target>/cpu_loop.c` with -- the file P1's hook is called from ([`TARGETS`]: aarch64 or arm); cfg `atl_qe_guest = "<target>"` names it for the engine's per-target code.
//! With feature `qemu`: `OUT_DIR/engine_abi_layout.rs`, the engine C ABI's sizes, offsets and values from atl-engine-api's `atl_engine.h` (atl-bridgegen `engine_abi`); lib.rs checks the Rust mirror against them.
//! With feature `qemu`: `libatl_host_shims.a`, `src/host_signal.c` (QEMU's host fault decode, `linux-user/include/host/<host>/host-signal.h`, for signal.rs) and `src/host_atomic.c` (QEMU's 16-byte atomics predicate, for the guest CPU tier) compiled by the unit's own compile command and archived by the build's own `STATIC_LINKER` (build.ninja): the host arch's decode and capability are QEMU's, not a second copy.
//! Flags and the source tree come from `$ATL_QEMU_BUILD/compile_commands.json` (meson's), so the offsets are clang's for the pinned, patched headers and that build's generated config headers; nothing is hand-copied.
//! Breaks (`ATL_QEMU_ENGINE_BREAK=<name>[,<name>]`, [`BREAKS`]) turn a cfg on for this package only.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use atl_bridgegen::buildscript;
use atl_bridgegen::{Lang, Source, Target};

/// The PIC build dir (`<out>/qemu/<target>-linux-user-pic/build`); `xtask test qemu-spike` sets it.
const BUILD_ENV: &str = "ATL_QEMU_BUILD";

/// One QEMU linux-user target the engine drives: the build dir's compile database names which (the unit it holds).
struct GuestTarget {
    /// The QEMU target dir (`linux-user/<it>/`), also the cfg value `atl_qe_guest="<it>"` the engine's per-target code selects on.
    name: &'static str,
    /// The translation unit whose compile command is reused: P1's call site.
    unit: &'static str,
    /// Offsets, sizes and flag values the engine reads, evaluated by clang in the unit: (macro name, C integer expression).
    fields: &'static [(&'static str, &'static str)],
}

/// What a host-attached CPU needs on every target (attach.rs), as linux-user's clone path builds a thread (syscall.c `do_fork`): `env_cpu` = env - sizeof(CPUState) (include/exec/cpu-common.h), `CPUState.opaque` = the TaskState, the TaskState fields `do_fork` copies from the parent, and `CF_PARALLEL` (`begin_parallel_context`, linux-user/user-internals.h).
const COMMON_FIELDS: &[(&str, &str)] = &[
    ("ATL_SIZEOF_CPUSTATE", "sizeof(CPUState)"),
    ("ATL_OFFSET_CPU_OPAQUE", "offsetof(CPUState, opaque)"),
    ("ATL_SIZEOF_TASKSTATE", "sizeof(TaskState)"),
    ("ATL_OFFSET_TS_INFO", "offsetof(TaskState, info)"),
    ("ATL_OFFSET_TS_BPRM", "offsetof(TaskState, bprm)"),
    (
        "ATL_OFFSET_TS_SIGNAL_MASK",
        "offsetof(TaskState, signal_mask)",
    ),
    (
        "ATL_SIZEOF_TS_SIGNAL_MASK",
        "sizeof(((TaskState *)0)->signal_mask)",
    ),
    ("ATL_CF_PARALLEL", "CF_PARALLEL"),
];

/// The targets: aarch64 (arm64 guests) and arm (arm32 guests, phase 4 P1). Both read `target/arm/cpu.h`; the fields differ by what the target's linux-user uses.
const TARGETS: &[GuestTarget] = &[
    GuestTarget {
        name: "aarch64",
        unit: "linux-user/aarch64/cpu_loop.c",
        // TPIDR_EL0 = `cp15.tpidr_el[0]`, the register linux-user's `cpu_set_tls` writes (linux-user/aarch64/target_cpu.h); GCS state (attach refuses GCS on, `do_fork` copies the lock)
        fields: &[
            (
                "ATL_OFFSET_TPIDR_EL0",
                "offsetof(CPUARMState, cp15.tpidr_el[0])",
            ),
            // v<i>'s low lane is `vfp.zregs[i].d[0]` (target/arm/cpu.h:675, vector-type.h:35); the stride is one ARMVectorReg (Q6-1)
            ("ATL_OFFSET_ZREGS", "offsetof(CPUARMState, vfp.zregs)"),
            ("ATL_SIZEOF_ZREG", "sizeof(ARMVectorReg)"),
            ("ATL_OFFSET_ZREG_D", "offsetof(ARMVectorReg, d)"),
            (
                "ATL_OFFSET_TS_GCS_EL0_LOCKED",
                "offsetof(TaskState, gcs_el0_locked)",
            ),
            (
                "ATL_OFFSET_GCSPR_EL0",
                "offsetof(CPUARMState, cp15.gcspr_el[0])",
            ),
            (
                "ATL_OFFSET_GCSCR_EL0",
                "offsetof(CPUARMState, cp15.gcscr_el[0])",
            ),
            ("ATL_GCSCR_PCRSEL", "GCSCR_PCRSEL"),
        ],
    },
    GuestTarget {
        name: "arm",
        unit: "linux-user/arm/cpu_loop.c",
        // r0..r15 = `regs[16]` (uint32_t, r15 = pc); `thumb` and `condexec_bits` (IT state) are the parts of CPSR a call sets; the thread pointer is TPIDRURO = `cp15.tpidrro_el[0]` (linux-user/arm/target_cpu.h `cpu_set_tls`, non-secure: user mode has no EL3 view)
        fields: &[
            ("ATL_OFFSET_REGS", "offsetof(CPUARMState, regs)"),
            ("ATL_OFFSET_THUMB", "offsetof(CPUARMState, thumb)"),
            (
                "ATL_OFFSET_CONDEXEC",
                "offsetof(CPUARMState, condexec_bits)",
            ),
            (
                "ATL_OFFSET_TPIDRURO",
                "offsetof(CPUARMState, cp15.tpidrro_el[0])",
            ),
        ],
    },
];

/// Headers whose records form the interface, relative to the QEMU tree.
const HEADERS: &[&str] = &["target/arm/cpu.h"];
/// Headers the unit also includes for the field offsets only; their records are not part of the interface. linux-user/qemu.h: `TaskState`; exec/translation-block.h: `CF_PARALLEL`.
const OFFSET_HEADERS: &[&str] = &["linux-user/qemu.h", "exec/translation-block.h"];
/// The cfg naming the target (`atl_qe_guest = "<name>"`).
const GUEST_CFG: &str = "atl_qe_guest";

const BREAK_ENV: &str = "ATL_QEMU_ENGINE_BREAK";
/// AOSP libsigchain's object (art/sigchainlib/sigchain.cc, built as-is by `xtask test qemu-spike`); the spike harness links it and registers the engine's special handler on it, as ART does.
const SIGCHAIN_ENV: &str = "ATL_QEMU_SIGCHAIN_OBJ";
/// The deliberate breaks: name -> cfg. Red with it, green without (xtask qemu_spike.rs runs each).
const BREAKS: &[(&str, &str)] = &[
    // gate (a): the CALL trap answers the callback's result with bit 0 flipped
    ("ret-reg", "atl_qe_ret_reg"),
    // gate (d): the special declines a fault in TCG code, so it reaches the pre-QEMU handler instead of QEMU's
    ("fault-route", "atl_qe_fault_route"),
    // gate (s1): the special hands a guest fault to QEMU without calling the host's fault_report
    ("no-fault-report", "atl_qe_no_fault_report"),
    // gate (e): the special hands a host-only fault to QEMU's handler (which aborts) instead of declining it
    ("chain-order", "atl_qe_chain_order"),
    // gate (f): the special declines a host write to a write-protected translated-code page instead of handing it to QEMU's handler (which un-protects it)
    ("drop-accerr", "atl_qe_drop_accerr"),
    // gate (g): every thread classifies its faults with the BOOT thread's helper_retaddr
    ("boot-only", "atl_qe_boot_only"),
    // gates (i), (j): the special leaves QEMU's die_with_signal kill to sigchain's SIG_DFL revert, which consumes it (exit 1 / hang)
    ("no-fatal", "atl_qe_no_fatal"),
    // gate (k): a host fault with previous action SIG_IGN keeps re-running under sigchain's SIG_IGN return
    ("ign-loop", "atl_qe_ign_loop"),
    // gates (x), (e): BOOT does not restore the pre-QEMU action, so a host fault after a guest one reaches QEMU's handler (die_from_signal)
    ("no-restore", "atl_qe_no_restore"),
    // gate (y): the old route, guest faults through the current user action (QEMU's handler, not restored): a host sigaction after boot takes them
    ("user-route", "atl_qe_user_route"),
    // gate (w): BOOT leaves QEMU's handler on SIGFPE/ILL/QUIT/TRAP, so a host trap (ud2, SIGILL) on a thread with no CPU dies inside it by SIGSEGV (NULL thread_cpu)
    ("no-core-restore", "atl_qe_no_core_restore"),
    // gate (e): the harness registers the special without SIGCHAIN_ALLOW_NORETURN, so QEMU's longjmp leaves sigchain's per-thread handling flag set and later faults skip every special
    ("no-noreturn", "atl_qe_no_noreturn"),
    // gate (l): the bind decode tests bit 14, so a binding thunk (bit 15) reaches QEMU's syscall path
    ("bind-decode", "atl_qe_bind_decode"),
    // gate (u): attach hands every host thread the boot CPU instead of a `cpu_copy`
    ("shared-cpu", "atl_qe_shared_cpu"),
    // gate (n): attach leaves `thread_cpu` NULL, which `lock_user` (linux-user/uaccess.c) reads on every syscall buffer
    ("skip-thread-cpu", "atl_qe_skip_thread_cpu"),
    // gate (n): attach skips `tcg_register_thread`, so the thread's `tcg_ctx` stays NULL for its first translation
    ("skip-tcg", "atl_qe_skip_tcg"),
    // gate (m): the `svc #RET` stub address stays thread-local, set only on the BOOT thread
    ("ret-stub-local", "atl_qe_ret_stub_local"),
    // gate (q, Q5-1a): the engine table says major + 1: the host refuses the library
    ("abi-major-next", "atl_qe_abi_major_next"),
    // gate (q, D9): the boot env is published after BOOT's callback, so map and attach inside BOOT fail
    ("boot-late", "atl_qe_boot_late"),
    // gate (z): the engine passes no `-cpu`, so the guest gets QEMU's `max` and its HWCAP differs from the device profile
    ("cpu-max", "atl_qe_cpu_max"),
    // gate (z): the guest CPU tier's predicate inverted, so this engine runs the other tier
    ("cpu-tier", "atl_qe_cpu_tier"),
    // gate (q, D9): the creator returns before BOOT (no wait on the boot helper)
    ("no-boot-join", "atl_qe_no_boot_join"),
    // gate (r): attach skips the copy's queued work (its plugin init hook), so detach's exit hook asserts (plugins/core.c:293)
    ("no-init-drain", "atl_qe_no_init_drain"),
    // gate (qemu-abi, d): call_ex writes no stack words, so the callee's 9th int and 9th double read whatever lies at sp
    ("call-stack", "atl_qe_call_stack"),
    // gate (qemu-abi, d): call_ex sets no FP lane, so the callee's double arguments read the CPU's own v0..v7
    ("call-v", "atl_qe_call_v"),
    // gate (s): every attached CPU gets the first CPU's guest stack, so concurrent guest frames overwrite each other
    ("shared-stack", "atl_qe_shared_stack"),
    // gate (t): the guard page below each guest stack is RW and VALID, so a store below the stack succeeds
    ("no-guard", "atl_qe_no_guard"),
    // gate (qemu-abi, z): attach_ex drops the requested stack size, every stack gets the 1 MiB default
    ("ignore-size", "atl_qe_ignore_size"),
    // gate (qemu-abi, f): create leaves QEMU's RCU registration on the loading thread, which attach then registers twice: the registry turns into a cycle, the next grace period never ends and fork blocks
    ("rcu-twice", "atl_qe_rcu_twice"),
    // gate (qemu-thread, c): detach skips the CPU teardown (unparent, unref -> finalize) and keeps the TaskState, so every exited thread leaves its CPU on the heap
    ("keep-cpu", "atl_qe_keep_cpu"),
    // gate (u): attach copies the oldest live attached CPU (a running parent) instead of the parked boot CPU, keeping its sp: the child's frames land on the parent's stack
    ("copy-caller", "atl_qe_copy_caller"),
    // refused gate (1): a refused misaligned access goes to the guest as its fault (riscv64 hosts)
    ("no-refused", "atl_qe_no_refused"),
    // refused gates (2), (5), (6): the block is left, the guest instruction not remembered
    ("split-no-mark", "atl_qe_split_no_mark"),
    // refused gate (4): a refusal that splitting cannot help is dropped instead of delivered
    ("split-handled", "atl_qe_split_handled"),
    // gate (v): attach registers no guest alternate stack, so an SA_ONSTACK handler for a stack overflow has nowhere to run and QEMU kills the process
    ("no-altstack", "atl_qe_no_altstack"),
    // gate (v): every attached CPU registers the first CPU's alternate stack
    ("shared-altstack", "atl_qe_shared_altstack"),
    // gate (v): the alternate stack is 8 KiB instead of bionic's 32 KiB
    ("small-altstack", "atl_qe_small_altstack"),
];

fn selected_breaks() -> Result<Vec<&'static str>> {
    let Ok(value) = std::env::var(BREAK_ENV) else {
        return Ok(Vec::new());
    };
    value
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|name| {
            BREAKS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|&(_, cfg)| cfg)
                .with_context(|| {
                    let known: Vec<&str> = BREAKS.iter().map(|&(n, _)| n).collect();
                    format!(
                        "{BREAK_ENV}={name}: no such break (known: {})",
                        known.join(", ")
                    )
                })
        })
        .collect()
}

/// Splits a meson compile command: words by spaces, `'...'` quoted (meson quotes only `-D` values holding `"`).
fn words(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in cmd.chars() {
        match c {
            '\'' => {
                quoted = !quoted;
                any = true;
            }
            ' ' if !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            _ => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// The preprocessor arguments of `cmd` (include dirs absolute against `dir`, defines, the C standard); codegen and output flags are dropped.
fn preprocessor_args(cmd: &[String], dir: &Path) -> Vec<String> {
    let abs = |p: &str| dir.join(p).display().to_string();
    let mut out = Vec::new();
    let mut it = cmd.iter();
    while let Some(a) = it.next() {
        if let Some(p) = a.strip_prefix("-I") {
            out.push(format!("-I{}", abs(p)));
        } else if a == "-iquote" || a == "-isystem" {
            if let Some(p) = it.next() {
                out.extend([a.clone(), abs(p)]);
            }
        } else if let Some(p) = a.strip_prefix("-isystem") {
            out.extend(["-isystem".to_owned(), abs(p)]);
        } else if a.starts_with("-D") || a.starts_with("-U") || a.starts_with("-std=") {
            out.push(a.clone());
        }
    }
    out
}

/// The build's target and its unit's compile_commands.json entry. A one-target build (`xtask qemu` builds one) holds exactly one of [`TARGETS`]' units.
struct UnitEntry {
    target: &'static GuestTarget,
    /// The entry's directory.
    dir: PathBuf,
    /// The QEMU source root.
    src: PathBuf,
    /// The command, as words.
    cmd: Vec<String>,
}

fn unit_entry(build: &Path) -> Result<UnitEntry> {
    let db_path = build.join("compile_commands.json");
    buildscript::rerun_if_changed(&db_path);
    let db: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&db_path).with_context(|| db_path.display().to_string())?,
    )?;
    let entries = db
        .as_array()
        .context("compile_commands.json: not an array")?;
    let mut found = TARGETS.iter().filter_map(|t| {
        entries
            .iter()
            .find(|e| e["file"].as_str().is_some_and(|f| f.ends_with(t.unit)))
            .map(|e| (t, e))
    });
    let (target, entry) = found.next().with_context(|| {
        let units: Vec<&str> = TARGETS.iter().map(|t| t.unit).collect();
        format!("{}: no entry for any of {units:?}", db_path.display())
    })?;
    ensure!(
        found.next().is_none(),
        "{}: units of more than one target",
        db_path.display()
    );
    let dir = PathBuf::from(entry["directory"].as_str().context("entry: no directory")?);
    let file = dir.join(entry["file"].as_str().context("entry: no file")?);
    let src = file
        .to_str()
        .and_then(|f| f.strip_suffix(target.unit))
        .map(PathBuf::from)
        .context("entry file does not end with the unit")?;
    let cmd = words(entry["command"].as_str().context("entry: no command")?);
    Ok(UnitEntry {
        target,
        dir,
        src,
        cmd,
    })
}

/// C files of src/ that export what QEMU keeps in inline functions and macros.
const HOST_SHIMS: &[&str] = &["host_signal", "host_atomic"];

/// Compiles `src/<name>.c` with the unit's command (its source, `-o` and depfile words swapped) to `out/<name>.o`: its macros and flags are the engine's own. Reruns on every file it read.
#[expect(
    clippy::disallowed_types,
    reason = "a build script: it runs the QEMU build's compiler on the host, never a runtime process"
)]
fn host_shim(build: &Path, manifest: &Path, out: &Path, name: &str) -> Result<PathBuf> {
    let UnitEntry { dir, cmd, .. } = unit_entry(build)?;
    let shim = manifest.join(format!("src/{name}.c"));
    let obj = out.join(format!("{name}.o"));
    let deps = out.join(format!("{name}.d"));
    let mut words = cmd.iter();
    let mut c = std::process::Command::new(words.next().context("empty unit command")?);
    while let Some(w) = words.next() {
        match w.as_str() {
            "-MD" => {}
            "-MQ" | "-MF" | "-o" | "-c" => {
                words.next();
            }
            _ => {
                c.arg(w);
            }
        }
    }
    let status = c
        .arg("-c")
        .arg(&shim)
        .arg("-o")
        .arg(&obj)
        .arg("-MD")
        .arg("-MF")
        .arg(&deps)
        .current_dir(&dir)
        .status()
        .with_context(|| format!("compiling {name}.c"))?;
    ensure!(status.success(), "{name}.c: compile failed");
    // make rule `obj: dep dep \`: the shim, QEMU's headers, the build's config-host.h (it decides the 16-byte atomics)
    let text = std::fs::read_to_string(&deps)?;
    let (_, list) = text
        .split_once(": ")
        .with_context(|| format!("{}: no rule", deps.display()))?;
    for dep in list.split_whitespace().filter(|w| *w != "\\") {
        buildscript::rerun_if_changed(&dir.join(dep));
    }
    Ok(obj)
}

/// [`HOST_SHIMS`] compiled ([`host_shim`]) and archived with the build's `STATIC_LINKER` tool into `out/libatl_host_shims.a`; links it into this crate.
#[expect(
    clippy::disallowed_types,
    reason = "a build script: it runs the QEMU build's archiver on the host, never a runtime process"
)]
fn host_shims(build: &Path, manifest: &Path, out: &Path) -> Result<()> {
    let objs = HOST_SHIMS
        .iter()
        .map(|name| host_shim(build, manifest, out, name))
        .collect::<Result<Vec<_>>>()?;
    // meson's rule: `rm -f $out && <ar> $LINK_ARGS $out $in`
    let ninja = std::fs::read_to_string(build.join("build.ninja"))?;
    let ar = ninja
        .split("rule STATIC_LINKER\n")
        .nth(1)
        .and_then(|r| r.lines().next())
        .and_then(|l| l.split("&& ").nth(1))
        .and_then(|l| l.split_whitespace().next())
        .context("build.ninja: no STATIC_LINKER archiver")?;
    let lib = out.join("libatl_host_shims.a");
    let _ = std::fs::remove_file(&lib);
    let status = std::process::Command::new(ar)
        .arg("crs")
        .arg(&lib)
        .args(&objs)
        .status()
        .with_context(|| format!("running {ar}"))?;
    ensure!(status.success(), "{ar}: archive failed");
    println!("cargo::rustc-link-search=native={}", out.display());
    println!("cargo::rustc-link-lib=static=atl_host_shims");
    Ok(())
}

/// The layout module of the build's target, and that target.
fn layout(build: &Path, out: &Path, host: &str) -> Result<(String, &'static GuestTarget)> {
    let UnitEntry {
        target: guest,
        dir,
        src,
        cmd,
    } = unit_entry(build)?;
    let args = preprocessor_args(&cmd, &dir);
    ensure!(
        args.iter().any(|a| a.starts_with("-DCONFIG_TARGET=")),
        "{}: compile command defines no CONFIG_TARGET",
        guest.unit
    );
    let fields: Vec<(&str, &str)> = COMMON_FIELDS.iter().chain(guest.fields).copied().collect();
    let also: Vec<PathBuf> = HEADERS.iter().map(|h| src.join(h)).collect();
    let offset_headers: Vec<PathBuf> = OFFSET_HEADERS.iter().map(|h| src.join(h)).collect();
    for h in also.iter().chain(&offset_headers) {
        buildscript::rerun_if_changed(h);
    }
    let unit = out.join("qemu_cpu.c");
    let mut text = String::from("#include \"qemu/osdep.h\"\n");
    for h in HEADERS.iter().chain(OFFSET_HEADERS) {
        text.push_str(&format!("#include \"{h}\"\n"));
    }
    // fields inside anonymous unions get generated names (`cp15.anon13`) that renumber when cpu.h gains a union: name the path instead, clang evaluates it
    for (name, expr) in &fields {
        text.push_str(&format!("#define {name} {expr}\n"));
    }
    std::fs::write(&unit, text)?;
    let macros: Vec<&str> = fields.iter().map(|&(n, _)| n).collect();
    let source = Source {
        path: &unit,
        lang: Lang::C,
        also: &also,
        macros: &macros,
    };
    // the host view: the library runs in the host process, compiled by the PIC build's host compiler
    let target = Target {
        arch: host.to_owned(),
        triple: buildscript::clang_triple_from_cargo()?,
        args,
    };
    let what = format!(
        "qemu target/arm/cpu.h ({}-linux-user, PIC build flags)",
        guest.name
    );
    let iface = atl_bridgegen::interface("qemu_cpu", &what, &source, std::slice::from_ref(&target))
        .context("QEMU CPU layouts")?;
    Ok((atl_bridgegen::rust::layout_module(&iface, host)?, guest))
}

fn main() -> Result<()> {
    for &(_, cfg) in BREAKS {
        println!("cargo::rustc-check-cfg=cfg({cfg})");
    }
    println!("cargo::rerun-if-env-changed={BREAK_ENV}");
    println!("cargo::rerun-if-env-changed={BUILD_ENV}");
    println!("cargo::rerun-if-env-changed={SIGCHAIN_ENV}");
    println!("cargo::rustc-check-cfg=cfg(atl_qe_sigchain)");
    let names: Vec<String> = TARGETS.iter().map(|t| format!("\"{}\"", t.name)).collect();
    println!(
        "cargo::rustc-check-cfg=cfg({GUEST_CFG}, values({}))",
        names.join(", ")
    );
    for cfg in selected_breaks()? {
        println!("cargo::rustc-cfg={cfg}");
    }
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    // the thunk ABI's constants (BIND, the trap decode's bit): atl-bridgegen's emitter is the one source, so they cannot drift from the pool
    std::fs::write(
        out.join("thunk_constants.rs"),
        format!(
            "{}{}",
            atl_bridgegen::aarch64::constants_rust(),
            atl_bridgegen::arm::constants_rust()
        ),
    )?;
    if std::env::var_os("CARGO_FEATURE_QEMU").is_none() {
        return Ok(());
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let arches = buildscript::checkout(&manifest)?.join("arches.toml");
    let host = buildscript::host_arch(
        &std::fs::read_to_string(&arches)?,
        &std::env::var("TARGET")?,
    )?;
    let build = PathBuf::from(std::env::var(BUILD_ENV).with_context(|| {
        format!("feature qemu needs {BUILD_ENV} (`xtask qemu --pic` build dir)")
    })?);
    let (module, guest) = layout(&build, &out, &host.arch)?;
    std::fs::write(out.join("qemu_layout.rs"), module)?;
    println!("cargo::rustc-cfg={GUEST_CFG}=\"{}\"", guest.name);
    host_shims(&build, &manifest, &out)?;
    // the engine C ABI's facts, read from the header by clang; lib.rs checks atl-engine-api's Rust mirror against them
    let header = manifest.join("../atl-engine-api/include/atl_engine.h");
    buildscript::rerun_if_changed(&header);
    std::fs::write(
        out.join("engine_abi_layout.rs"),
        atl_bridgegen::engine_abi::layout_module(&header, &out, &host.arch)?,
    )?;
    // the spike harness is an executable: P1's call in the dlopened QEMU library binds to this strong definition only if it is in the dynamic symbol table
    for sym in ["atl_svc_hook", "atl_svc_direct", "atl_svc_entry"] {
        println!("cargo::rustc-link-arg-tests=-Wl,--export-dynamic-symbol={sym}");
    }
    // ART's sigchain, linked into the harness: its `sigaction` / `signal` / `sigprocmask` are this executable's, and QEMU's library binds to them only if they are exported
    if let Some(obj) = std::env::var_os(SIGCHAIN_ENV) {
        println!("cargo::rustc-cfg=atl_qe_sigchain");
        println!(
            "cargo::rustc-link-arg-tests={}",
            PathBuf::from(obj).display()
        );
        println!("cargo::rustc-link-arg-tests=-lstdc++");
        for sym in ["sigaction", "signal", "sigprocmask"] {
            println!("cargo::rustc-link-arg-tests=-Wl,--export-dynamic-symbol={sym}");
        }
    }
    Ok(())
}
