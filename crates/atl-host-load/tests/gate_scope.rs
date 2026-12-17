// SPDX-License-Identifier: AGPL-3.0-or-later
//! The gate's own scope is delegated: atld (atl-platform-host-linux `ensure_delegated`) then stays in it with the app it starts, so the stall the judge reads includes the app's.
//! Its own test binary: [`atl_host_load::Gate::begin`] relaunches the process (exec through `systemd-run`), which would end every other test running in it.
#![expect(
    clippy::disallowed_types,
    reason = "a host test: it asks the user manager (systemd-run, systemctl) about the gate's scope and runs no app, so no broker"
)]

use std::process::Command;

#[test]
fn the_gate_scope_is_delegated() {
    let probe = Command::new("systemd-run")
        .args(atl_host_load::USER_SCOPE_ARGS)
        .args(["--", "true"])
        .status();
    assert!(
        probe.is_ok_and(|s| s.success()),
        "no user manager scope here (systemd-run --user --scope): nothing can be measured"
    );
    // returns in the gate's scope: the relaunched process in atl-gate-<pid>.scope, or a managed row's leaf as is (`cargo xtask check --only test` runs each test binary in one)
    let _gate = atl_host_load::Gate::begin();
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").expect("/proc/self/cgroup");
    let unit = cgroup
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .and_then(|path| path.split('/').rfind(|c| c.ends_with(".scope")))
        .unwrap_or_else(|| panic!("no scope in {cgroup:?}: the gate did not enter one"))
        .to_owned();
    let out = Command::new("systemctl")
        .args(["--user", "show", "--property=Delegate", "--value", &unit])
        .output()
        .expect("systemctl --user show");
    let delegate = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        delegate.trim(),
        "yes",
        "{unit}: Delegate={delegate:?} (stderr {:?}); atld would leave the gate's scope",
        String::from_utf8_lossy(&out.stderr)
    );
}
