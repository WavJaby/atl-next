// SPDX-License-Identifier: AGPL-3.0-or-later
//! Typed entries of the QEMU crossing: one `atl_entry_fn` per distinct prototype, which a translated binding thunk calls with no trap (atl_engine.h).
//! An entry loads exactly its prototype's arguments from the guest's registers, calls the target as an `extern "C"` function of those types (rustc extends the narrow integers and places them by the host's ABI) and writes the result back.
//! Prototypes needing guest stack words (more than [`REGS`] of a bank) or a `va_list` get none: their thunks keep the trap.
//! The emitted text names, from its includer: `Class`, `Sig`, `EntryFn`, `entry_target`, `F32Arg`, `F32Ret`, `F64Ret`, `f32_arg`, `f64_arg`, `f32_ret`, `f64_ret` (the FP glue, where the host differences and breaks live).

use std::collections::BTreeMap;
use std::fmt::Write;

use crate::jni::Class;

/// AAPCS64's argument registers per bank (x0..x7, v0..v7).
const REGS: usize = 8;

/// The Rust type an argument or result of `class` is passed as; None where no typed call takes it.
fn rust_type(class: Class) -> Option<&'static str> {
    Some(match class {
        Class::Int { bits, signed } => match (bits, signed) {
            (8, true) => "i8",
            (8, false) => "u8",
            (16, true) => "i16",
            (16, false) => "u16",
            (32, true) => "i32",
            (32, false) => "u32",
            (64, true) => "i64",
            (64, false) => "u64",
            _ => return None,
        },
        Class::Long { signed: true } => "i64",
        Class::Long { signed: false } => "u64",
        Class::Ptr => "usize",
        Class::F32 => "F32Arg",
        Class::F64 => "f64",
        Class::Void | Class::VaList => return None,
    })
}

/// The statement writing result `r` of `class` to the guest: an integer zero-extended from its width into x0.
fn store(class: Class) -> Option<String> {
    Some(match class {
        Class::Void => String::new(),
        Class::F32 => "f32_ret(x, v, r);".to_owned(),
        Class::F64 => "f64_ret(x, v, r);".to_owned(),
        Class::Ptr => "*x = r as u64;".to_owned(),
        _ => {
            let unsigned = rust_type(class)?.replace('i', "u");
            format!("*x = r as {unsigned} as u64;")
        }
    })
}

/// The entry `name` of one prototype; None when it has none.
fn entry(name: &str, ret: Class, params: &[Class]) -> Option<String> {
    let (mut x, mut v) = (0, 0);
    let mut types = Vec::with_capacity(params.len());
    let mut args = Vec::with_capacity(params.len());
    for &class in params {
        let ty = rust_type(class)?;
        types.push(ty);
        if class.is_fp() {
            let load = if class == Class::F32 {
                "f32_arg"
            } else {
                "f64_arg"
            };
            args.push(format!("{load}(v, {v})"));
            v += 1;
        } else {
            args.push(format!("*x.add({x}) as {ty}"));
            x += 1;
        }
    }
    if x > REGS || v > REGS {
        return None;
    }
    let result = match ret {
        Class::Void => String::new(),
        Class::F32 => " -> F32Ret".to_owned(),
        Class::F64 => " -> F64Ret".to_owned(),
        _ => format!(" -> {}", rust_type(ret)?),
    };
    let store = store(ret)?;
    let bind = if ret == Class::Void { "" } else { "let r = " };
    Some(format!(
        "unsafe extern \"C\" fn {name}(x: *mut u64, v: *mut u64, target: usize) {{\n    \
         // SAFETY: `x` and `v` are the guest's registers, `target` a function of this prototype (atl_entry_fn)\n    \
         unsafe {{\n        \
         let f = core::mem::transmute::<usize, unsafe extern \"C\" fn({}){result}>(entry_target(target));\n        \
         {bind}f({});\n        {store}\n    }}\n}}\n",
        types.join(", "),
        args.join(", "),
    ))
}

/// The entries of the prototypes `sigs` (repeats folded, in a fixed order) and `lookup(sig) -> Option<EntryFn>`.
pub fn rust(sigs: &[(Class, Vec<Class>)]) -> String {
    let distinct: BTreeMap<String, &(Class, Vec<Class>)> =
        sigs.iter().map(|s| (format!("{s:?}"), s)).collect();
    let mut out = String::new();
    let mut arms = String::new();
    let mut n = 0;
    for (ret, params) in distinct.into_values() {
        let name = format!("e{n}");
        let Some(text) = entry(&name, *ret, params) else {
            continue;
        };
        n += 1;
        out.push_str(&text);
        let params: Vec<String> = params.iter().map(|c| format!("Class::{c:?}")).collect();
        let _ = writeln!(
            arms,
            "        (Class::{ret:?}, [{}]) => Some({name}),",
            params.join(", ")
        );
    }
    let _ = write!(
        out,
        "/// The typed entry of prototype `sig`; None without a prototype or a typed form.\n\
         pub fn lookup(sig: Sig) -> Option<EntryFn> {{\n    \
         match (sig.ret, sig.params?) {{\n{arms}        _ => None,\n    }}\n}}\n"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const I8: Class = Class::Int {
        bits: 8,
        signed: true,
    };

    /// Each argument comes from its own bank's next register, with its own type; the result is zero-extended from its width.
    #[test]
    fn arguments_take_their_banks_registers_in_order() {
        let text = rust(&[(I8, vec![Class::Ptr, Class::F32, I8, Class::F64])]);
        assert!(text.contains(
            "unsafe extern \"C\" fn(usize, F32Arg, i8, f64) -> i8>(entry_target(target))"
        ));
        assert!(
            text.contains("f(*x.add(0) as usize, f32_arg(v, 0), *x.add(1) as i8, f64_arg(v, 1));")
        );
        assert!(text.contains("*x = r as u8 as u64;"));
    }

    /// A ninth argument of a bank is a stack word and a `va_list` is no register value: no entry, no arm.
    #[test]
    fn a_prototype_outside_the_registers_gets_none() {
        let nine = vec![Class::Ptr; 9];
        let nine_fp = vec![Class::F64; 9];
        let text = rust(&[
            (Class::Void, nine),
            (Class::Void, nine_fp),
            (Class::Void, vec![Class::VaList]),
        ]);
        assert!(!text.contains("fn e0") && !text.contains("=> Some("));
    }

    /// Eight of each bank still fit; a prototype listed twice gets one function; a void result stores nothing.
    #[test]
    fn repeats_fold_and_a_full_register_file_fits() {
        let mut params = vec![Class::Ptr; 8];
        params.extend([Class::F32; 8]);
        let text = rust(&[(Class::Void, params.clone()), (Class::Void, params.clone())]);
        assert!(text.contains("fn e0(") && !text.contains("fn e1("));
        assert!(text.contains("*x.add(7) as usize"));
        assert!(text.contains("f32_arg(v, 7)"));
        assert!(!text.contains("let r ="));
    }
}
