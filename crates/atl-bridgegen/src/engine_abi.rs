// SPDX-License-Identifier: AGPL-3.0-or-later
//! The engine C ABI's build-time facts, all from `crates/atl-engine-api/include/atl_engine.h`: the layouts and values clang reads from it (the route QEMU's CPU layouts take, `rust::layout_module`), and the version script of the engine `.so`.
//! Consumers: atl-qemu-engine's build script (the layout check against atl-engine-api's Rust mirror) and xtask's engine link and nm gate, which take [`TLS_EXPORTS`] and [`version_script`] as the one list.

use std::path::Path;

use anyhow::{Context, Result};

use crate::{Lang, Source, Target, buildscript, interface, rust};

/// The table's exported name.
pub const TABLE: &str = "atl_engine";

/// The engine `.so`'s exports besides [`TABLE`]: QEMU's `__thread` state of the calling host thread, read by the engine with dlsym on its own handle (`thread_cpu`: the thread's CPUState; `helper_retaddr`: its fault slot). Everything else in the `.so` is local.
pub const TLS_EXPORTS: &[&str] = &["thread_cpu", "helper_retaddr"];

/// The header's facts, as (name in the generated Rust module, C expression): every size, offset and value the Rust mirror states.
const FACTS: &[(&str, &str)] = &[
    ("ATL_ABI_MAJOR", "ATL_ENGINE_ABI_MAJOR"),
    ("ATL_ABI_MINOR", "ATL_ENGINE_ABI_MINOR"),
    ("ATL_VALUE_PROT_READ", "ATL_PROT_READ"),
    ("ATL_VALUE_PROT_WRITE", "ATL_PROT_WRITE"),
    ("ATL_VALUE_PROT_EXEC", "ATL_PROT_EXEC"),
    ("ATL_VALUE_TRAP_BOOT", "ATL_TRAP_BOOT"),
    ("ATL_VALUE_TRAP_CALL", "ATL_TRAP_CALL"),
    ("ATL_VALUE_TRAP_BIND", "ATL_TRAP_BIND"),
    ("ATL_VALUE_TRAP_REPORT", "ATL_TRAP_REPORT"),
    ("ATL_SIZEOF_HOST", "sizeof(atl_host)"),
    ("ATL_OFFSET_HOST_MAJOR", "offsetof(atl_host, major)"),
    ("ATL_OFFSET_HOST_MINOR", "offsetof(atl_host, minor)"),
    ("ATL_OFFSET_HOST_SIZE", "offsetof(atl_host, size)"),
    ("ATL_OFFSET_HOST_CTX", "offsetof(atl_host, ctx)"),
    ("ATL_OFFSET_HOST_TRAP", "offsetof(atl_host, trap)"),
    ("ATL_OFFSET_HOST_TRAP_EX", "offsetof(atl_host, trap_ex)"),
    (
        "ATL_OFFSET_HOST_FAULT_REPORT",
        "offsetof(atl_host, fault_report)",
    ),
    ("ATL_OFFSET_HOST_ENTRY", "offsetof(atl_host, entry)"),
    ("ATL_OFFSET_HOST_FLAGS", "offsetof(atl_host, flags)"),
    ("ATL_VALUE_HOST_CAS16_LOCK", "ATL_HOST_CAS16_LOCK"),
    ("ATL_VALUE_HOST_RELAXED_FLOAT", "ATL_HOST_RELAXED_FLOAT"),
    ("ATL_VALUE_HOST_CODE_CLEAR", "ATL_HOST_CODE_CLEAR"),
    ("ATL_SIZEOF_ENTRY", "sizeof(atl_entry)"),
    ("ATL_OFFSET_ENTRY_FN", "offsetof(atl_entry, fn)"),
    ("ATL_OFFSET_ENTRY_TARGET", "offsetof(atl_entry, target)"),
    ("ATL_VALUE_VREG_STRIDE", "ATL_VREG_STRIDE"),
    ("ATL_SIZEOF_LANES", "sizeof(atl_lanes)"),
    ("ATL_VALUE_LANE_REGS", "ATL_LANE_REGS"),
    ("ATL_VALUE_LANE_FP", "ATL_LANE_FP"),
    ("ATL_VALUE_LANE_STACK", "ATL_LANE_STACK"),
    ("ATL_OFFSET_LANES_REGS", "offsetof(atl_lanes, regs)"),
    ("ATL_OFFSET_LANES_FP", "offsetof(atl_lanes, fp)"),
    ("ATL_OFFSET_LANES_RET", "offsetof(atl_lanes, ret)"),
    ("ATL_SIZEOF_STACK", "sizeof(atl_stack)"),
    ("ATL_OFFSET_STACK_SIZE", "offsetof(atl_stack, size)"),
    ("ATL_OFFSET_STACK_GUARD", "offsetof(atl_stack, guard)"),
    ("ATL_OFFSET_STACK_BASE", "offsetof(atl_stack, base)"),
    ("ATL_OFFSET_STACK_LEN", "offsetof(atl_stack, len)"),
    ("ATL_SIZEOF_ENGINE", "sizeof(atl_engine)"),
    ("ATL_OFFSET_ENGINE_MAJOR", "offsetof(atl_engine, major)"),
    ("ATL_OFFSET_ENGINE_MINOR", "offsetof(atl_engine, minor)"),
    ("ATL_OFFSET_ENGINE_SIZE", "offsetof(atl_engine, size)"),
    ("ATL_OFFSET_ENGINE_CREATE", "offsetof(atl_engine, create)"),
    ("ATL_OFFSET_ENGINE_DESTROY", "offsetof(atl_engine, destroy)"),
    ("ATL_OFFSET_ENGINE_MAP", "offsetof(atl_engine, map)"),
    ("ATL_OFFSET_ENGINE_DETACH", "offsetof(atl_engine, detach)"),
    ("ATL_OFFSET_ENGINE_CALL_EX", "offsetof(atl_engine, call_ex)"),
    (
        "ATL_OFFSET_ENGINE_ATTACH_EX",
        "offsetof(atl_engine, attach_ex)",
    ),
    ("ATL_OFFSET_ENGINE_FAULT", "offsetof(atl_engine, fault)"),
    (
        "ATL_OFFSET_ENGINE_END_CALL",
        "offsetof(atl_engine, end_call)",
    ),
    (
        "ATL_OFFSET_ENGINE_MAP_WINDOW",
        "offsetof(atl_engine, map_window)",
    ),
    (
        "ATL_OFFSET_ENGINE_UNMAP_WINDOW",
        "offsetof(atl_engine, unmap_window)",
    ),
    (
        "ATL_OFFSET_ENGINE_FAULT_PC",
        "offsetof(atl_engine, fault_pc)",
    ),
    (
        "ATL_OFFSET_ENGINE_STACK_WINDOW",
        "offsetof(atl_engine, stack_window)",
    ),
    (
        "ATL_OFFSET_ENGINE_FORK_START",
        "offsetof(atl_engine, fork_start)",
    ),
    (
        "ATL_OFFSET_ENGINE_FORK_END",
        "offsetof(atl_engine, fork_end)",
    ),
];

/// The Rust module (`pub const ATL_...: u64`) of [`FACTS`] for the header at `header`, read by clang for `host`. The C unit goes into `out`.
pub fn layout_module(header: &Path, out: &Path, host: &str) -> Result<String> {
    let unit = out.join("engine_abi.c");
    let mut text = String::from("#include <stddef.h>\n");
    text.push_str(&format!("#include \"{}\"\n", header.display()));
    for (name, expr) in FACTS {
        text.push_str(&format!("#define {name} {expr}\n"));
    }
    std::fs::write(&unit, text)?;
    let macros: Vec<&str> = FACTS.iter().map(|&(n, _)| n).collect();
    let also = [header.to_path_buf()];
    let source = Source {
        path: &unit,
        lang: Lang::C,
        also: &also,
        macros: &macros,
    };
    // the host view: the engine `.so` runs in the host process, compiled by the host's clang
    let target = Target {
        arch: host.to_owned(),
        triple: buildscript::clang_triple_from_cargo()?,
        args: Vec::new(),
    };
    let iface = interface(
        "engine_abi",
        "atl-engine-api include/atl_engine.h (engine C ABI)",
        &source,
        std::slice::from_ref(&target),
    )
    .context("engine ABI layouts")?;
    rust::layout_module(&iface, host)
}

/// The engine `.so`'s version script: [`TABLE`] and `exports` global, everything else local. Callers pass [`TLS_EXPORTS`]; a break passes less.
pub fn version_script(exports: &[&str]) -> String {
    let mut s = format!("{{\n  global:\n    {TABLE};\n");
    for name in exports {
        s.push_str(&format!("    {name};\n"));
    }
    s.push_str("  local:\n    *;\n};\n");
    s
}
