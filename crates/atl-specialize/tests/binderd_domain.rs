// SPDX-License-Identifier: MIT
//! binderd runs in its exec-time sandbox (atl-sandbox, plan D2-4): `Broker::start` launches this test binary in binderd's place -- same plan, seccomp filter and launcher -- and the probe reports what it can see.
//! The root holds only the binary's ELF closure, so the launcher is absent (`sandbox=err:2`), and the launcher logs its Landlock ABI (`atl-sandbox: landlock abi=`): the domain applied.
//! Deliberate break: the plan also binds the launcher -> `sandbox` opens -> this fails.
//! Probe mode = `CARGO` unset: cargo sets it for every test run; Broker::start clears the environment. The probe stays inside binderd's seccomp allow-list: open, read, write, close, exit -- no stat (std's fs::read would statx).
//! harness = false: a libtest harness would add calls outside that list.

use std::io::{Read, Write};
use std::process::ExitCode;

const SANDBOX: &str = env!("CARGO_BIN_EXE_atl-sandbox");

fn outcome(path: &std::path::Path) -> String {
    let mut buf = [0u8; 16];
    match std::fs::File::open(path).and_then(|mut f| f.read(&mut buf)) {
        Ok(_) => "ok".into(),
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(-1)),
    }
}

fn probe() -> ExitCode {
    // argv[0]: the path the launcher exec'd (current_exe would readlink /proc, absent and outside the filter)
    let own = std::env::args_os()
        .next()
        .map_or_else(|| "no-argv0".into(), |p| outcome(p.as_ref()));
    let sandbox = outcome(std::path::Path::new(SANDBOX));
    let _ = writeln!(std::io::stderr(), "probe: own={own} sandbox={sandbox}");
    ExitCode::SUCCESS
}

fn gate() -> std::io::Result<ExitCode> {
    let exe = std::env::current_exe()?;
    let log_path =
        std::env::temp_dir().join(format!("atl-binderd-domain-{}.log", std::process::id()));
    let log = std::fs::File::create(&log_path)?;
    // nothing spawned here, so the stage stays unused
    let stage = log_path.with_extension("stage");
    // the stub argument is only stored (adbd and web still launch through it until D2-5/D2-6): binderd itself runs under SANDBOX alone
    let (broker, mut process) =
        atl_broker::Broker::start(&exe, SANDBOX.as_ref(), SANDBOX.as_ref(), &stage, log)?;
    let status = process.child.wait()?;
    drop(broker);
    let _ = std::fs::remove_dir(&stage);
    let text = std::fs::read_to_string(&log_path)?;
    std::fs::remove_file(&log_path)?;
    let want = "probe: own=ok sandbox=err:2";
    let ok = status.success()
        && text
            .lines()
            .any(|l| l.starts_with("atl-sandbox: landlock abi="))
        && text.lines().any(|l| l == want);
    let mut err = std::io::stderr();
    if ok {
        let _ = writeln!(
            err,
            "binderd_domain: pass ({})",
            text.lines().next().unwrap_or("")
        );
        Ok(ExitCode::SUCCESS)
    } else {
        let _ = writeln!(
            err,
            "binderd_domain: FAILED: status {status}, want `{want}`, log:\n{text}"
        );
        Ok(ExitCode::FAILURE)
    }
}

fn main() -> ExitCode {
    if std::env::var_os("CARGO").is_none() {
        return probe();
    }
    gate().unwrap_or_else(|e| {
        let _ = writeln!(std::io::stderr(), "binderd_domain: FAILED: {e}");
        ExitCode::FAILURE
    })
}
