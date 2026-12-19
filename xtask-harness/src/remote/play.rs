// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cargo xtask remote play`: Google Play from the host's install slot, on the host's persistent Google data root (`<project dir>/data/atl-gapps`, plan remote-install I5/D3), shown over VNC (view.rs ladder).
//! Nothing here provisions or composes on its own: first use runs the installed `atl-launch google-apps setup` on a terminal (a person types the consent and names the package they downloaded), every use runs the installed `atl run`, whose argv is `atl::atld_argv`'s.
//! The Google account lives in the data root on the target: no log or file of the run comes back to this host.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus, Stdio};

use anyhow::{Context, Result, bail, ensure};
use atl_services_types::compositor_registry::TiltKeys;

use super::install::{Ctx, DATA_DIR, DATA_LOCK, INSTALL_DIR, RUN_DIR};
use super::nest::Nest;
use super::{
    Display, Host, LABWC_SETUP, LABWC_SETUP_LOG, View, labwc_dir, lock_sh, probe_display, sh_quote,
    ssh_opts, ssh_opts_sh, word,
};
use crate::gate_build::{self, Group};
use crate::{arches, nested_wayland};

const PLAY_STORE: &str = "com.android.vending";
/// The root's name under `data/`: the one `atl-launch google-apps` defaults to beside a user's data root.
const ROOT_NAME: &str = "atl-gapps";
/// Play's own dir beside the slots: the labwc setup helper, the display's scratch files and atld's console log.
const PLAY_DIR: &str = "play";
/// The display's scratch files: `<play dir>/out/nest/`.
const SCRATCH: &str = "nest";
/// `--view`'s default: unprivileged, clear of a target's own VNC server (5900) and of the ports Windows reserves around it.
const DEFAULT_PORT: u16 = 25900;
/// Seconds atld has after its TERM before KILL.
const STOP_GRACE: u64 = 10;
/// `timeout`'s exit status at its limit.
const TIMED_OUT: i32 = 124;

#[derive(clap::Args)]
pub struct PlayArgs {
    /// ssh alias from WSL `~/.ssh/config`, or `local:<absolute dir>` (the dir is the project dir).
    #[arg(long)]
    pub host: String,
    /// The VNC port: wayvnc's on the target's loopback and the local end of the tunnel.
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1024..))]
    pub view: u16,
    /// Ends Play after this many seconds. Default: it runs until the window closes (or Ctrl-C).
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub hold: Option<u64>,
    /// `atl run --landlock`: `required` (default) refuses a target whose kernel has no Landlock; `when-available` runs the sandboxes without that layer there.
    #[arg(long, default_value = "required")]
    pub landlock: atl_broker::Landlock,
    /// `atl run --tilt-keys`: held Left / Right (or A / D) tilt the device. `auto` (default): only where the target has no accelerometer; `on`: always; `off`: exact AOSP sensors. The value is required.
    #[arg(long, value_name = "auto|on|off", default_value_t = TiltKeys::Auto)]
    pub tilt_keys: TiltKeys,
    /// Runs it. Without it: prints the plan (read only on the target).
    #[arg(long)]
    pub apply: bool,
}

/// What the target holds, read only.
#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    installed: bool,
    root: bool,
    imported: bool,
    busy: bool,
}

impl Found {
    fn root_state(&self) -> &'static str {
        match (self.root, self.imported, self.busy) {
            (false, ..) => "not created yet",
            (true, _, true) => "exists, in use by a running atld",
            (true, true, false) => "exists, Google apps imported",
            (true, false, false) => "exists, no Google apps imported",
        }
    }
}

/// What the target's kernel says about Landlock, asked the way the sandbox asks (the syscall), by capability and never by host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kernel {
    /// The ABI version `landlock_create_ruleset` returned, or `None` when only the LSM list shows it.
    Has(Option<u32>),
    Lacks,
    /// Neither the syscall nor the LSM list could be read: no verdict.
    Unknown,
}

/// `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)` (syscall 444 on every arch of arches.toml: the generic table) through perl, as `install.rs` PROBE_SH does for `riscv_hwprobe`: prints `abi N` or `errno E`. ENOSYS (38, kernel built without) and EOPNOTSUPP (95, off at boot) are a measured absence, any other errno (a filtered syscall) is no verdict. Where perl is missing, or has no verdict, the LSM list decides (`landlock` in `/sys/kernel/security/lsm`, 5.13+): `lsm yes` / `lsm no`; nothing is printed where securityfs is not readable.
const LANDLOCK_SH: &str = r#"if command -v perl >/dev/null 2>&1; then
  perl -e '$v = syscall(444, 0, 0, 1); if ($v > 0) { print "abi $v\n" } else { print "errno ", $!+0, "\n" }' 2>/dev/null
fi
if [ -r /sys/kernel/security/lsm ]; then
  case ",$(cat /sys/kernel/security/lsm 2>/dev/null)," in *,landlock,*) echo "lsm yes" ;; *) echo "lsm no" ;; esac
fi
exit 0
"#;

fn parse_kernel(text: &str) -> Kernel {
    let find = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::trim)
    };
    if let Some(abi) = find("abi ").and_then(|v| v.parse().ok()) {
        return Kernel::Has(Some(abi));
    }
    if matches!(find("errno "), Some("38" | "95")) {
        return Kernel::Lacks;
    }
    match find("lsm ") {
        Some("yes") => Kernel::Has(None),
        Some("no") => Kernel::Lacks,
        _ => Kernel::Unknown,
    }
}

impl Kernel {
    fn line(self) -> String {
        match self {
            Kernel::Has(Some(abi)) => format!("play: Landlock: the target's kernel has it (ABI {abi})"),
            Kernel::Has(None) => "play: Landlock: the target's kernel lists it".to_owned(),
            Kernel::Lacks => "play: Landlock: the target's kernel has none".to_owned(),
            Kernel::Unknown => {
                "play: Landlock: unknown (no perl, no readable /sys/kernel/security/lsm); atld's own refusal names it".to_owned()
            }
        }
    }
}

/// The `required` setting needs a kernel that has Landlock; an unknown kernel is left to atld, whose refusal names the cause.
fn landlock_blocker(setting: atl_broker::Landlock, kernel: Kernel) -> Option<String> {
    (setting == atl_broker::Landlock::Required && kernel == Kernel::Lacks).then(|| {
        "the target's kernel has no Landlock, so `atl run --landlock required` would refuse to start: add `--landlock when-available` (the sandboxes then run without the file-access layer; namespaces and seccomp stay on)".to_owned()
    })
}

/// The flag a start of Play on this kernel needs, for the commands printed to the manager.
fn landlock_flag(kernel: Kernel) -> &'static str {
    if kernel == Kernel::Lacks {
        " --landlock when-available"
    } else {
        ""
    }
}

fn data_rel() -> String {
    format!("{DATA_DIR}/{ROOT_NAME}")
}

/// Prints one word per fact of the project dir `project`.
fn probe_sh(project: &str) -> String {
    let data = data_rel();
    format!(
        "cd {} 2>/dev/null || exit 0\n[ -x {INSTALL_DIR}/bin/atl ] && [ -x {INSTALL_DIR}/bin/atl-launch ] && echo installed\n[ -d {data} ] && echo root\n[ -d {data}/partitions ] && echo imported\n[ -e {data}/{DATA_LOCK} ] && ! flock -n {data}/{DATA_LOCK} true && echo busy\nexit 0\n",
        sh_quote(project)
    )
}

fn parse_found(text: &str) -> Found {
    let has = |word: &str| text.lines().any(|l| l.trim() == word);
    Found {
        installed: has("installed"),
        root: has("root"),
        imported: has("imported"),
        busy: has("busy"),
    }
}

/// The installed guided setup on the data root, run from the home dir (the project dir is relative to it).
fn setup_sh(project: &str) -> String {
    format!(
        "cd {} && exec {INSTALL_DIR}/bin/atl-launch google-apps setup --data-root {}",
        sh_quote(project),
        data_rel()
    )
}

/// The launch, `atl run` of the install slot under the absolute project dir `abs` (a shell expression), with the Landlock and key tilt settings passed through.
fn launch_words(abs: &str, landlock: atl_broker::Landlock, tilt_keys: TiltKeys) -> [String; 9] {
    [
        format!("\"{abs}/{INSTALL_DIR}/bin/atl\""),
        "run".to_owned(),
        "--landlock".to_owned(),
        landlock.to_string(),
        "--tilt-keys".to_owned(),
        tilt_keys.to_string(),
        "--data-root".to_owned(),
        format!("\"{abs}/{}\"", data_rel()),
        PLAY_STORE.to_owned(),
    ]
}

/// The lines `remote status` and the plan print about the data root: its state and the commands of a first use.
fn root_lines(host: &str, project: &str, found: &Found, kernel: Kernel) -> Vec<String> {
    let setup = setup_sh(project);
    let flag = landlock_flag(kernel);
    let mut lines = vec![
        format!(
            "play: data root {host}:{project}/{}: {}",
            data_rel(),
            found.root_state()
        ),
        kernel.line(),
    ];
    if !found.imported {
        lines.push(format!(
            "play: first use, 1: download a GApps package (Android 16) yourself and copy it there: scp <package.zip> {host}:{project}/"
        ));
        lines.push(format!(
            "play: first use, 2: `cargo xtask remote play --host {host}{flag} --apply` in a terminal asks for consent and the package path (`{project}/<package.zip>`); by hand: ssh -t {host} {}",
            sh_quote(&setup)
        ));
    }
    lines.push(format!(
        "play: start: cargo xtask remote play --host {host}{flag} --apply"
    ));
    lines
}

/// [`root_lines`] of the context's host, for `remote status`.
pub(super) fn status_lines(ctx: &Ctx) -> Result<Vec<String>> {
    let found = parse_found(&ctx.host.run_script(&probe_sh(&ctx.project))?);
    let kernel = parse_kernel(&ctx.host.run_script(LANDLOCK_SH)?);
    Ok(root_lines(&ctx.host.label(), &ctx.project, &found, kernel))
}

/// The display the ladder starts from: a display the run owns, whatever the target's session is; only an X11 session is kept, for its last tier.
fn ladder_display(probed: Display) -> Option<Display> {
    match probed {
        Display::Headless => None,
        Display::NestedX11 => Some(Display::NestedX11),
        Display::Session | Display::NestedHeadless | Display::NestedXvnc => {
            Some(Display::NestedHeadless)
        }
    }
}

/// The script the target runs on stdin: the display and its VNC server, then `atl run` until its window closes, `hold` passes or the pipe to this host closes.
fn play_script(
    project: &str,
    view: &View,
    hold: Option<u64>,
    landlock: atl_broker::Landlock,
    tilt_keys: TiltKeys,
) -> String {
    let nest = Nest {
        tag: "play",
        scratch: SCRATCH,
        display: view.display(),
        view: Some(view),
        setup: word(&format!("@BASE@/{LABWC_SETUP}")),
        dmabuf_probe: false,
        render_node: None,
        // the display's logs stay on the target: the failing step names the file
        logs: &|names| {
            names
                .iter()
                .map(|n| format!("echo \"see $BASE/out/{n}\" >&2"))
                .collect::<Vec<_>>()
                .join("; ")
        },
    };
    let (start, _) = nest.start();
    let cfg = labwc_dir(SCRATCH);
    let argv = launch_words("$ABS", landlock, tilt_keys).join(" ");
    let limit = hold.unwrap_or(0);
    format!(
        "# xtask remote play: written by remote/play.rs, do not edit\n{{\ncd {} || exit 2\nABS=$(pwd)\ncd {RUN_DIR}/{PLAY_DIR} || exit 2\nset -u\nBASE=$(pwd)\nexec 7<&0\n{}rm -rf \"$BASE/out/{SCRATCH}\"\nmkdir -p \"$BASE/out/{cfg}\"\ncat > \"$BASE/out/{cfg}/rc.xml\" <<'ATL_EOF'\n{}\nATL_EOF\n{start}env -i PATH=/usr/local/bin:/usr/bin:/bin HOME=\"$HOME\" LANG=\"${{LANG:-C.UTF-8}}\" XDG_RUNTIME_DIR=\"/run/user/$(id -u)\" DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/$(id -u)/bus\" WAYLAND_DISPLAY=\"$WL\" setsid timeout --foreground -k {STOP_GRACE} {limit} {argv} < /dev/null 7<&- > \"$BASE/atl.log\" 2>&1 &\npid=$!\n( cat <&7 > /dev/null 2>&1; kill -TERM \"$pid\" 2>/dev/null ) > /dev/null 2>&1 &\nWD=$!\necho \"remote play: Play Store is starting; close its window or press Ctrl-C to end. atld's log stays on the target: $BASE/atl.log\" >&2\nwait \"$pid\"\nrc=$?\nkill \"$WD\" 2>/dev/null || true\nkill -KILL -- \"-$pid\" 2>/dev/null || true\n{}exit \"$rc\"\n}}\n",
        sh_quote(project),
        lock_sh("remote play"),
        nested_wayland::RC_XML.trim_end(),
        nest.end(),
    )
}

/// Runs `script` on the target, its output on this terminal, its stdin held open until it ends: a dropped connection or Ctrl-C closes it and the script ends atld.
fn run_held(host: &Host, script: &str) -> Result<ExitStatus> {
    let mut cmd = match host {
        Host::Ssh(alias) => {
            let mut c = Command::new("ssh");
            c.args(ssh_opts()).arg(alias).args(["sh", "-s"]);
            c
        }
        Host::Local(_) => {
            let mut c = Command::new("sh");
            c.arg("-s");
            c
        }
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting the run on {}", host.label()))?;
    let mut pipe = child.stdin.take().context("no stdin for the run")?;
    pipe.write_all(script.as_bytes())?;
    let status = child.wait()?;
    drop(pipe);
    Ok(status)
}

/// The guided setup on the target, on this terminal (`ssh -t`): the consent and the package path are the person's.
fn run_setup(host: &Host, project: &str) -> Result<()> {
    let script = setup_sh(project);
    let status = match host {
        Host::Ssh(alias) => Command::new("ssh")
            .args(ssh_opts())
            .arg("-t")
            .arg(alias)
            .arg(&script)
            .status(),
        Host::Local(_) => Command::new("sh").arg("-c").arg(&script).status(),
    }
    .context("running the setup")?;
    ensure!(
        status.success(),
        "google-apps setup did not import ({status}); nothing was started"
    );
    Ok(())
}

/// Builds the labwc setup helper for the tree's row and copies it beside the slots (a harness tool, not part of the install tree).
fn push_helper(root: &Path, host: &Host, project: &str, row: &str) -> Result<()> {
    let out = xtask::native::host_out(root, None, row)?;
    let bin = gate_build::ensure(root, &out, &[Group::Release])?.bin(LABWC_SETUP);
    let dir = format!("{project}/{RUN_DIR}/{PLAY_DIR}");
    host.run_script(&format!("mkdir -p {}\n", sh_quote(&dir)))?;
    let mut cmd = Command::new("rsync");
    cmd.args(["-a", "--chmod=u+x"]);
    let dest = match host {
        Host::Ssh(alias) => {
            cmd.args(["-e", &format!("ssh {}", ssh_opts_sh())]);
            format!("{alias}:{dir}/")
        }
        Host::Local(_) => format!("{dir}/"),
    };
    let status = cmd.arg(&bin).arg(&dest).status().context("running rsync")?;
    ensure!(
        status.success(),
        "rsync of {LABWC_SETUP} to {dest}: {status}"
    );
    Ok(())
}

pub(super) fn play(root: &Path, a: &PlayArgs) -> Result<ExitCode> {
    let arches = arches::load(root)?;
    let ctx = Ctx::new(Host::parse(&a.host)?, &arches)?;
    ctx.host.reach()?;
    let host = ctx.host.label();
    let project = ctx.project.clone();
    let found = parse_found(&ctx.host.run_script(&probe_sh(&project))?);
    ensure!(
        found.installed,
        "remote play: {host}:{project}/{INSTALL_DIR} holds no install; first: cargo xtask remote install --host {host} --apply (add --with engine-arm64: an arm64 GApps package runs under it on another CPU)"
    );
    let manifest = ctx.installed(INSTALL_DIR)??;
    println!(
        "remote play: {host}: install tree {}, {}, runs ABIs {} (a GApps package for another CPU needs its engine: remote update --host {host} --with engine-arm64 --apply)",
        manifest.tree_id(),
        manifest.arch,
        manifest.abis.join(" ")
    );
    let kernel = parse_kernel(&ctx.host.run_script(LANDLOCK_SH)?);
    for line in root_lines(&host, &project, &found, kernel) {
        println!("{line}");
    }
    let mut blockers = Vec::new();
    blockers.extend(landlock_blocker(a.landlock, kernel));
    if found.busy {
        blockers.push("the data root is in use: end the running Play first".to_owned());
    }
    let (probed, why) = probe_display(&a.host)?;
    println!("remote play: the target's display: {why}");
    let view = match ladder_display(probed) {
        None => Err(anyhow::anyhow!("no display can be made: {why}")),
        Some(display) => ctx.host.check_view(display, a.view),
    };
    match &view {
        Ok(v) => {
            for line in v.lines("play", &host) {
                println!("{line}");
            }
        }
        Err(e) => blockers.push(format!("{e:#}")),
    }
    println!(
        "remote play: runs {} {}",
        launch_words(&project, a.landlock, a.tilt_keys)
            .join(" ")
            .replace('"', ""),
        a.hold.map_or_else(
            || "until its window closes".to_owned(),
            |s| format!("for at most {s} s")
        )
    );
    for b in &blockers {
        println!("remote play: blocked: {b}");
    }
    let view = match view {
        Ok(v) if blockers.is_empty() => v,
        _ => {
            println!("remote play: FAILED: blocked, nothing was started");
            return Ok(ExitCode::FAILURE);
        }
    };
    if !a.apply {
        println!("remote play: dry run, nothing was started; --apply runs it");
        return Ok(ExitCode::SUCCESS);
    }
    if !found.imported {
        if !std::io::stdin().is_terminal() {
            bail!(
                "remote play: first use needs a person at a terminal (the consent is typed): run it there"
            );
        }
        run_setup(&ctx.host, &project)?;
    }
    ctx.host.run_script(&format!(
        "mkdir -p {}\n",
        sh_quote(&format!("{project}/{RUN_DIR}/{PLAY_DIR}"))
    ))?;
    if matches!(view, View::Wayvnc { .. }) {
        push_helper(root, &ctx.host, &project, &manifest.arch)?;
    }
    let status = run_held(
        &ctx.host,
        &play_script(&project, &view, a.hold, a.landlock, a.tilt_keys),
    )?;
    let held = a.hold.is_some() && status.code() == Some(TIMED_OUT);
    if status.success() || held {
        println!(
            "remote play: ok, {}",
            if held {
                "held to --hold"
            } else {
                "the window closed"
            }
        );
        Ok(ExitCode::SUCCESS)
    } else {
        println!(
            "remote play: FAILED: {status}; see {host}:{project}/{RUN_DIR}/{PLAY_DIR}/atl.log and out/{SCRATCH}/ ({LABWC_SETUP_LOG}, labwc.log)"
        );
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
mod tests;
