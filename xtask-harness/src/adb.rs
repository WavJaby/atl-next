// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test adb` (plan adbd S2): AOSP's adbd, unpatched, in the broker's [`Profile::Adb`](atl_broker::Profile::Adb), answering AOSP's own host `adb` client over TCP on loopback.
//!
//! adbd reads only what its environment gives (plan adbd A3): ATL's property area (+ `service.adb.listen_addrs=tcp:localhost:<port>`, a loopback listener by property, a free port per run), a device view with `/system/bin/{sh,toolbox,getprop -> toolbox}` and `/bin -> /system/bin`,
//! `/data/misc/adb/adb_keys` holding the client's public key, init's environment. adbd reads `ro.adb.secure` only when the build is unlocked (orange, as this area reports) or debuggable (daemon/main.cpp:221-231); build.prop's user variant sets it to 1, so auth stays required.
//! Gate: `adb -s 127.0.0.1:<port> shell getprop ro.build.version.sdk` prints the build.prop's value (the source the property service loads, read here independently); the only listener on the port is 127.0.0.1 (`/proc/net/tcp{,6}`, what `ss -ltn` reads); the shell's `/proc/self/status` shows uid/gid 2000 and exactly drop_privileges' 14 groups.
//! Row `adbd_runs_under_atl_sandbox`: adbd's host ancestors include atl-sandbox.
//! Break `--break-auth`: no adb_keys -> the client's device state is `unauthorized` and the shell never runs (so no door runs are made).
//!
//! Binder door (plan adbd S3): [`host`] also runs servicemanager and atl-system-services (the broker's binder processes, as atld starts them), and adbd's broker listens on the door ([`atl_broker::Broker::spawn_adbd`]).
//! Gate: [`DOOR_RUNS`] times `adb shell service list` lists exactly services.toml's names (less [`NEEDS_HEALTH`]) plus `manager`, and binderd's log (written when the host ends it) holds one sandboxed uid-2000 `binderd: process` row per `service` run, pids distinct: one connection per process.
//! Break `--break-door`: the door's socket file made unconnectable (mode 0) once adbd serves -> like `--break-auth`, the run passes only if every `service list` fails with no names and binderd registered no door peer; the unbroken run's checks are the red ones.
//!
//! Where it runs: adbd's maps need setuid `newuidmap`, which writes them only where host uid 0 is mapped, and every gate runs in xtask's build namespace (an unprivileged userns; a ram build dir exists only there).
//! So the gate stages adbd's run files into the checkout's run dir (a plain dir, visible outside: xtask out_run.rs), and [`host`] (hidden `adb-host`) runs binderd + the broker's adbd from there as a `systemd-run --user`
//! transient service, outside every namespace as atld's user service would be. A service, not `--scope`: a scope keeps the caller's namespaces. The client checks stay here: the namespace shares the host's network.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use atl_android_paths::{DATA, SDCARD, SYSTEM, SYSTEM_BIN};
use atl_broker::{Broker, Link, Mount, Spawn, adb, control, to_log};

use crate::binder::{spawn_of, wait_limited};
use crate::stage_env::lib_env;

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory holding adbd, sh, toolbox and the host adb (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Break: adbd gets no adb_keys; passes only if the client sees `unauthorized` and no shell output.
    #[arg(long)]
    break_auth: bool,
    /// Break: the binder door's socket is made unconnectable; passes only if `adb shell service list` fails every run and binderd registered no shell process.
    #[arg(long)]
    break_door: bool,
    /// Keep adbd serving this many seconds after the checks (a manual client, e.g. another machine's adb, connects meanwhile); the verdict is printed first.
    #[arg(long, value_name = "SECS")]
    serve: Option<u64>,
    /// Also authorize this public key (a manual client's `adbkey.pub`) in adb_keys.
    #[arg(long, value_name = "PUB")]
    key: Option<PathBuf>,
    /// Run this adb instead of the build dir's AOSP host adb (e.g. an SDK's, for a side-by-side with a phone); it keeps its own key home, so --key must name its adbkey.pub.
    #[arg(long, value_name = "ADB", requires = "key")]
    client: Option<PathBuf>,
}

/// [`host`]'s arguments.
#[derive(clap::Args)]
pub struct HostArgs {
    /// The staged run dir ([`stage`]'s layout).
    #[arg(long)]
    run_dir: PathBuf,
    /// A device ABI the services get, `<abi>=<isa>` (repeat, preferred first): atld_run::device_abis, read by the gate where arches.toml is.
    #[arg(long = "abi")]
    abis: Vec<String>,
}

/// The staged run dir's layout, shared by the gate and [`host`]: programs, adbd's libraries, the device view, the property area, logs, and the state file [`host`] appends one line per event to.
const BIN: &str = "bin";
const LIB: &str = "lib";
const VIEW: &str = "view";
const AREA: &str = "properties";
const ADBD_LOG: &str = "adbd.log";
const BINDERD_LOG: &str = "binderd.log";
const HOST_LOG: &str = "host.log";
const STATE: &str = "host.state";
/// The binder door's socket the broker listens on ([`Broker::spawn_adbd`]).
const DOOR_FILE: &str = "door";
/// servicemanager's layout (VINTF manifests, policy files: `binder::fresh_layout`, `place_policy`, copied: the build dir is empty outside xtask's namespace) and the keyboard maps the services read.
const SM_ROOT: &str = "sm";
const KEYCHARS: &str = "keychars";
const SERVICES_LOG: &str = "services.log";
/// The file the gate creates to end the run: [`host`] then ends adbd, the services and binderd in order (binderd prints its process rows when its admin connection closes) and writes `exited`.
const STOP: &str = "host.stop";
/// The gate binaries [`host`] runs (gate_build.rs `BINS`).
const STAGED_BINS: [&str; 2] = ["atl-binderd", "atl-sandbox"];
/// `adb shell service list` runs the door check makes: each is one process, so one door connection.
const DOOR_RUNS: usize = 3;
/// services.toml rows atl-system-services registers only when atld's health HAL is declared (system_services.rs `IHEALTH` check); this gate runs no HAL, so they are not listed.
const NEEDS_HEALTH: [&str; 2] = ["batteryproperties", "batterystats"];
/// services.toml rows atl-system-services registers only with FEATURE_WIFI (system_services.rs, SystemServer's rule), which atld's `--network-as-wifi` declares; this gate starts the services
/// without atld's feature file, so they are not listed.
const NEEDS_WIFI_FEATURE: [&str; 1] = ["wifi"];
/// How long the services may take to print `services: ready`.
const SERVICES_READY: Duration = Duration::from_secs(60);
/// State lines: `ready <comm of adbd> <comm of each ancestor up to host>`, `exited <status>`, `error <why>`.
const READY: &str = "ready";
const EXITED: &str = "exited";
const ERROR: &str = "error";

/// The listen spec adbd reads first (daemon/main.cpp `adbd_main`: `service.adb.listen_addrs`; socket_spec.cpp: `tcp:localhost:N` = a loopback listener). The port is a free one per run, not adb's default 5555
/// (DEFAULT_ADB_LOCAL_TRANSPORT_PORT, adb.h): `check` runs this gate in several checkouts at once.
const LISTEN_PROP: &str = "service.adb.listen_addrs";
/// The property the gate reads through `adb shell getprop`.
const SDK_PROP: &str = "ro.build.version.sdk";
/// adbd's log line the auth rows read: adb.cpp:426 logs it when `ro.adb.secure` is unset on an unlocked build (auth skipped).
/// Not asserted: adbd_auth.cpp:400 "loading keys from" never reaches adbd.log here; the key outcome (serial `device` vs `unauthorized`) is the check.
const AUTH_SKIPPED: &str = "authentication not required";
/// init's environment as adbd's shell inherits it on a device (system/core/rootdir/init.environ.rc.in), the part this shell reads; the APEX roots and BOOTCLASSPATH family join with ART in the shell (S4).
const INIT_ENV: &[(&str, &str)] = &[
    (
        "PATH",
        "/product/bin:/apex/com.android.runtime/bin:/apex/com.android.art/bin:/system_ext/bin:/system/bin:/system/xbin:/odm/bin:/vendor/bin:/vendor/xbin",
    ),
    ("ANDROID_ROOT", SYSTEM),
    ("ANDROID_DATA", DATA),
    ("EXTERNAL_STORAGE", SDCARD),
];
/// How long adbd may take to listen, and one client command to answer (a loaded machine: a cold adbd listens well under a second).
const START_LIMIT: Duration = Duration::from_secs(10);
const RUN_LIMIT: Duration = Duration::from_secs(20);
/// drop_privileges' 14 supplementary groups (daemon/main.cpp `groups[]`, numbers from android_filesystem_config.h), sorted as the kernel lists them in `/proc/<pid>/status` `Groups:`.
const SHELL_GROUPS: &[u32] = &[
    1004, 1007, 1011, 1015, 1028, 1078, 1079, 3001, 3002, 3003, 3006, 3009, 3011, 3012,
];
/// The shell's identity from the kernel, with mksh builtins only: `id` is a toybox applet, and toybox waits for its own slice (plan adbd A1).
const IDENTITY: &str = "while read -r k v; do case $k in Uid:|Gid:|Groups:) echo \"$k $v\";; esac; done </proc/self/status";

/// Whether `status` (IDENTITY's output) shows real/effective/saved/fs uid and gid AID_SHELL and exactly SHELL_GROUPS.
fn is_shell_identity(status: &str) -> bool {
    let field = |k: &str| -> Vec<u32> {
        status
            .lines()
            .find_map(|l| l.strip_prefix(k))
            .map(|v| {
                v.split_whitespace()
                    .filter_map(|n| n.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    };
    let shell = [adb::AID_SHELL; 4];
    let mut groups = field("Groups:");
    groups.sort_unstable();
    field("Uid:") == shell && field("Gid:") == shell && groups == SHELL_GROUPS
}

/// The value `key` has in build.prop text `text` (last assignment wins, as the property service loads it).
fn prop_of(text: &str, key: &str) -> Option<String> {
    text.lines()
        .rev()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().to_owned())
}

/// The local addresses listening on `port` in `/proc/net/tcp` / `tcp6` text (proc(5): `sl local_address rem_address st ...`, st 0A = LISTEN, address hex in host byte order).
fn listeners(text: &str, port: u16) -> Vec<String> {
    let want = format!(":{port:04X}");
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(3) == Some(&"0A") && f.get(1)?.ends_with(&want)).then(|| f[1].to_owned())
        })
        .collect()
}

/// 127.0.0.1:`port` in /proc/net/tcp form (little-endian host order on x86_64 / riscv64 / aarch64).
fn loopback(port: u16) -> String {
    format!("0100007F:{port:04X}")
}

/// The state `adb devices` lists for `serial` (`<serial>\t<state>` lines); None when it is not listed. Matches the serial, never "any line": the host server lists other devices too.
fn device_state<'a>(devices: &'a str, serial: &str) -> Option<&'a str> {
    devices.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        (f.next() == Some(serial)).then(|| f.next()).flatten()
    })
}

/// The device view under `dir`: system/bin with copies of sh and toolbox and getprop -> toolbox (the phone's layout), data/misc/adb with `keys` concatenated as adb_keys (none: no key file).
fn device_view(dir: &Path, device: &Path, keys: &[PathBuf]) -> Result<()> {
    let bin = dir.join("system/bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::copy(device.join("sh/sh"), bin.join("sh"))?;
    std::fs::copy(device.join("toolbox/toolbox"), bin.join("toolbox"))?;
    std::fs::copy(device.join("service/service"), bin.join("service"))?;
    std::os::unix::fs::symlink("toolbox", bin.join("getprop"))?;
    let misc = dir.join("data/misc/adb");
    std::fs::create_dir_all(&misc)?;
    if !keys.is_empty() {
        let mut text = String::new();
        for k in keys {
            text += std::fs::read_to_string(k)?.trim_end();
            text.push('\n');
        }
        std::fs::write(misc.join("adb_keys"), text)?;
    }
    Ok(())
}

/// One run of the host client with its own server port and key home under `home`: (stdout + stderr, success).
fn client(adb: &Path, home: &Path, server_port: u16, args: &[&str]) -> Result<(String, bool)> {
    let log = home.join("client.log");
    let mut child = Command::new(adb)
        .args(args)
        // the client's key dir is $HOME/.android (adb_utils.cpp adb_get_android_dir_path; this adb reads no ANDROID_USER_HOME)
        .env("HOME", home)
        .env("ANDROID_ADB_SERVER_PORT", server_port.to_string())
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&log)?)
        .stderr(std::fs::File::options().append(true).open(&log)?)
        .spawn()
        .with_context(|| format!("running {}", adb.display()))?;
    let status = wait_limited("exit-adb-run", &mut child, RUN_LIMIT)?;
    let text = std::fs::read_to_string(&log)?;
    Ok((text, status.is_some_and(|s| s.success())))
}

/// A free loopback TCP port for the client's server (the default 5037 may be a developer's own server).
/// The setuid helpers the adb profile writes its maps with (atl-broker adb.rs `write_maps`) and the packages that ship them, for the `host lacks` verdict.
const MAP_HELPERS: [&str; 2] = ["newuidmap", "newgidmap"];
const MAP_HELPERS_PACKAGE: &str = "uidmap on Debian/Ubuntu, shadow on Arch";

/// Whether a `/proc/self/uid_map` (user_namespaces(7): inside, outside, count per row) maps host uid 0. When it does not, a setuid-root file runs without root here (the kernel ignores the bit for an owner the
/// namespace does not map), so newuidmap cannot write a map of more than the caller's own id.
fn maps_host_root(uid_map: &str) -> bool {
    uid_map.lines().any(|l| {
        let n: Vec<u64> = l
            .split_whitespace()
            .filter_map(|f| f.parse().ok())
            .collect();
        matches!(n[..], [_, outside, count] if outside == 0 && count > 0)
    })
}

/// The first of [`MAP_HELPERS`] in no directory of `path` (a PATH value).
fn missing_helper(path: &std::ffi::OsStr) -> Option<&'static str> {
    MAP_HELPERS
        .into_iter()
        .find(|h| !std::env::split_paths(path).any(|d| d.join(h).is_file()))
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

/// The libraries `programs` load from `dirs` (searched in order, as LD_LIBRARY_PATH), transitively by DT_NEEDED; a name in none of them is the host's (glibc): not staged.
fn library_closure(programs: &[PathBuf], dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut queue = programs.to_vec();
    while let Some(obj) = queue.pop() {
        let (_, needed) = atl_broker::elf_deps(&obj).with_context(|| obj.display().to_string())?;
        for name in needed {
            if let Some(lib) = dirs.iter().map(|d| d.join(&name)).find(|p| p.is_file())
                && !found.contains(&lib)
            {
                found.push(lib.clone());
                queue.push(lib);
            }
        }
    }
    Ok(found)
}

/// Copies what [`host`] runs into run dir `dir`: this harness binary, [`STAGED_BINS`], adbd, servicemanager, `service` and atl-system-services in `bin`, their library closure from `out`'s library dirs in `lib` (the build dir may be a ram delta, visible only in this namespace),
/// and the services' layout ([`SM_ROOT`], [`KEYCHARS`]). Returns the device ABIs the services get (`<abi>=<isa>`).
fn stage(
    root: &Path,
    host_arch: &str,
    dir: &Path,
    out: &Path,
    built: &crate::gate_build::Products,
) -> Result<Vec<String>> {
    let (bin, lib) = (dir.join(BIN), dir.join(LIB));
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&lib)?;
    let device = out.join("device");
    let adbd = device.join("adbd/adbd");
    let (servicemanager, service) = (
        device.join("servicemanager/servicemanager"),
        device.join("service/service"),
    );
    let services = crate::packages::bin(
        root,
        out,
        crate::services::PACKAGE,
        crate::services::SYSTEM_SERVICES,
    )?;
    let mut copies = vec![
        (std::env::current_exe()?, bin.join(HARNESS)),
        (adbd.clone(), bin.join("adbd")),
        (servicemanager.clone(), bin.join("servicemanager")),
        (service.clone(), bin.join("service")),
        (services.clone(), bin.join(crate::services::SYSTEM_SERVICES)),
    ];
    copies.extend(STAGED_BINS.map(|b| (built.bin(b), bin.join(b))));
    crate::binder::fresh_layout(&dir.join(SM_ROOT))?;
    crate::binder::place_policy(&dir.join(SM_ROOT), out, "", true)?;
    let keychars = crate::tree::keyboards(&atl_layout::Layout::of(root)?);
    std::fs::create_dir_all(dir.join(KEYCHARS))?;
    for (file, _) in atl::KEYBOARD_FILES {
        copies.push((keychars.join(file), dir.join(KEYCHARS).join(file)));
    }
    let dirs: Vec<PathBuf> = lib_env(out)?
        .iter()
        .filter(|(k, _)| k == "LD_LIBRARY_PATH")
        .flat_map(|(_, v)| std::env::split_paths(v).collect::<Vec<_>>())
        .collect();
    for l in library_closure(
        &[
            adbd,
            device.join("sh/sh"),
            device.join("toolbox/toolbox"),
            servicemanager,
            service,
            services,
        ],
        &dirs,
    )? {
        let name = l.file_name().context("library without a name")?.to_owned();
        copies.push((l, lib.join(name)));
    }
    for (from, to) in copies {
        std::fs::copy(&from, &to).with_context(|| format!("staging {}", from.display()))?;
    }
    let arches = crate::arches::load(root)?;
    Ok(crate::atld_run::device_abis(&arches, host_arch)?
        .iter()
        .map(|a| format!("{}={}", a.abi, a.isa))
        .collect())
}

/// The staged harness binary's name.
const HARNESS: &str = "xtask-harness";

/// [`host`] as a transient user service (`systemd-run --user`, run by the user's manager: outside every namespace of this process). Stopping the unit ends its cgroup: broker, binderd, adbd. Dropped = stopped.
struct HostUnit {
    name: String,
}

impl HostUnit {
    fn start(dir: &Path, abis: &[String]) -> Result<Self> {
        let name = format!("atl-adb-{}", std::process::id());
        let log = dir.join(HOST_LOG);
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--collect", "--quiet", "--unit", &name])
            .arg(format!(
                "--property=StandardOutput=append:{}",
                log.display()
            ))
            .arg(format!("--property=StandardError=append:{}", log.display()))
            .arg("--")
            .arg(dir.join(BIN).join(HARNESS))
            .arg("adb-host")
            .arg("--run-dir")
            .arg(dir);
        for a in abis {
            cmd.arg("--abi").arg(a);
        }
        let status = cmd
            .stdin(Stdio::null())
            .status()
            .context("running systemd-run")?;
        ensure!(
            status.success(),
            "systemd-run --user {status}: adbd's maps need a process outside xtask's user namespace, started by the user's systemd"
        );
        Ok(Self { name })
    }

    fn stop(self) -> Result<()> {
        let status = Command::new("systemctl")
            .args(["--user", "stop", &self.name])
            .status()?;
        // an ended unit is gone already (--collect): stop then answers "not loaded"; only a unit still running is a failure
        let active = Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &self.name])
            .status()?
            .success();
        let name = self.name.clone();
        std::mem::forget(self);
        ensure!(
            status.success() || !active,
            "systemctl --user stop {name}: {status}, unit still active"
        );
        Ok(())
    }
}

impl Drop for HostUnit {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &self.name])
            .status();
    }
}

/// Why `ancestry` (adbd's comm, then each ancestor's) is not adbd under atl-sandbox: no atl-sandbox ancestor. None = under atl-sandbox.
fn sandbox_refusal(ancestry: &[String]) -> Option<String> {
    let above = ancestry.get(1..).unwrap_or_default();
    if !above.iter().any(|c| c == "atl-sandbox") {
        Some(format!(
            "no atl-sandbox among adbd's ancestors {ancestry:?}"
        ))
    } else {
        None
    }
}

/// `pid`'s comm, then each ancestor's up to (not including) this process: `/proc/<pid>/stat` field 4 is the parent.
fn ancestry(pid: i32) -> Result<Vec<String>> {
    let me = i32::try_from(std::process::id())?;
    let mut chain = Vec::new();
    let mut p = pid;
    while p > 1 && p != me {
        let stat = std::fs::read_to_string(format!("/proc/{p}/stat"))?;
        // comm sits in parentheses and may hold spaces: the fields after the last `)` are fixed
        let (head, tail) = stat.rsplit_once(')').context("stat without comm")?;
        chain.push(head.split_once('(').map_or("", |(_, c)| c).to_owned());
        p = tail
            .split_whitespace()
            .nth(1)
            .and_then(|f| f.parse().ok())
            .context("stat without ppid")?;
    }
    Ok(chain)
}

fn append(file: &Path, line: &str) -> Result<()> {
    let mut f = std::fs::File::options()
        .create(true)
        .append(true)
        .open(file)?;
    f.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// `adb-host`: binderd and adbd from staged run dir `dir`, outside every namespace (started by [`HostUnit`]); its state lines go to [`STATE`]. Ends when adbd does (the gate stops the unit).
pub fn host(args: &HostArgs) -> Result<ExitCode> {
    let state = args.run_dir.join(STATE);
    if let Err(e) = serve(&args.run_dir, &state, &args.abis) {
        append(&state, &format!("{ERROR} {e:#}"))?;
        return Err(e);
    }
    Ok(ExitCode::SUCCESS)
}

fn serve(dir: &Path, state: &Path, abis: &[String]) -> Result<()> {
    let uid_map = std::fs::read_to_string("/proc/self/uid_map")?;
    ensure!(
        maps_host_root(&uid_map),
        "adb-host runs in a user namespace that does not map host uid 0 (uid_map {:?}): setuid {} cannot write adbd's maps here",
        uid_map.trim(),
        MAP_HELPERS[0]
    );
    let bin = dir.join(BIN);
    let (b, mut binderd) = Broker::start(
        &bin.join("atl-binderd"),
        &bin.join("atl-sandbox"),
        &dir.join("binderd.stage"),
        std::fs::File::create(dir.join(BINDERD_LOG))?,
        atl_broker::Landlock::Required,
    )
    .context("starting atl-binderd")?;
    // the binder processes atld starts before adbd: servicemanager, then the services (the staged library dir is their whole library path)
    let env = vec![(
        "LD_LIBRARY_PATH".to_owned(),
        dir.join(LIB).display().to_string(),
    )];
    let (mut sm, (found, text)) = crate::binder::spawn_servicemanager(
        &b,
        &dir.join(SM_ROOT),
        &bin.join("servicemanager"),
        &bin.join("service"),
        &env,
    )
    .context("starting servicemanager")?;
    ensure!(found, "servicemanager: {text}");
    let mut services = start_services(&b, dir, abis, &env)?;
    let view = dir.join(VIEW);
    let mut cmd = Command::new(bin.join("adbd"));
    cmd.env("LD_LIBRARY_PATH", dir.join(LIB))
        .envs(INIT_ENV.iter().copied());
    // atld spawns adbd in shell's domain too (spawn_adbd)
    let mut s: Spawn = spawn_of(&cmd, adb::AID_SHELL, atl_sepolicy::domains::SHELL)?;
    for d in ["system", "data"] {
        s.mounts.push(Mount {
            host: view.join(d),
            at: PathBuf::from("/").join(d),
            writable: false,
        });
        s.mounts
            .extend(atl_broker::tree_mounts(&view.join(d))?.into_iter().skip(1));
    }
    s.links.push(Link {
        target: SYSTEM_BIN.into(),
        at: "/bin".into(),
    });
    s.property_area = Some(dir.join(AREA));
    (s.stdout, s.stderr) = to_log(std::fs::File::create(dir.join(ADBD_LOG))?)?;
    let maps = adb::host_maps()?;
    let mut p = b
        .spawn_adbd(s, &maps, &dir.join(DOOR_FILE))
        .context("starting adbd")?;
    // the init forks the program at once; its pid shows in the init's children a moment later
    let start = Instant::now();
    let program = loop {
        // a sandbox that already ended (adbd refused at start) has no program to find: report its end at once
        if let Some(status) = p.child.try_wait()? {
            append(state, &format!("{EXITED} {status}"))?;
            return Ok(());
        }
        match atl_broker::program_host_pid(p.host_pid) {
            Ok(pid) => break pid,
            Err(e) if start.elapsed() > START_LIMIT => return Err(e).context("adbd's host pid"),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    append(state, &format!("{READY} {}", ancestry(program)?.join(" ")))?;
    // until adbd ends by itself or the gate asks for the end (STOP)
    let status = loop {
        if let Some(status) = p.child.try_wait()? {
            break status;
        }
        if dir.join(STOP).exists() {
            p.kill()?;
            break p.child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // the binder processes end before their daemon: binderd prints its process rows when the admin connection closes
    for process in [&mut services, &mut sm] {
        let _ = process.child.kill();
        let _ = process.child.wait();
    }
    drop(b);
    let _ = wait_limited("exit-adb-binderd", &mut binderd.child, RUN_LIMIT)?;
    append(state, &format!("{EXITED} {status}"))?;
    Ok(())
}

/// atl-system-services in the run dir's layout, ready: its control connection answers every request with an error (no installer, no launcher: atld's other jobs), and the log gets `services: ready` once everything is registered.
fn start_services(
    b: &Broker,
    dir: &Path,
    abis: &[String],
    env: &[(String, String)],
) -> Result<atl_broker::Process> {
    let log = dir.join(SERVICES_LOG);
    let mut s = crate::services::system_services_spawn(
        &dir.join(BIN).join(crate::services::SYSTEM_SERVICES),
        abis,
        &dir.join(KEYCHARS),
        &[],
        env,
    )?;
    let (ours, theirs) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::SEQPACKET,
        rustix::net::SocketFlags::CLOEXEC,
        None,
    )?;
    s.stdin = Some(theirs);
    (s.stdout, s.stderr) = to_log(std::fs::File::create(&log)?)?;
    // ends with the services' end of the socket
    let refuse = |request: control::Request| control::Response::Error {
        message: format!("adb gate: no process control ({request:?})"),
    };
    std::thread::Builder::new()
        .name("services-control".into())
        .spawn(move || {
            let _ = control::serve_lanes(ours, refuse, refuse, refuse, refuse, refuse);
        })?;
    let mut services = b.spawn(s).context("starting atl-system-services")?;
    let start = Instant::now();
    while !std::fs::read_to_string(&log)?.contains("services: ready") {
        if let Some(status) = services.child.try_wait()? {
            bail!(
                "atl-system-services exited {status}: {}",
                std::fs::read_to_string(&log)?.trim()
            );
        }
        if start.elapsed() > SERVICES_READY {
            let _ = services.child.kill();
            bail!("atl-system-services not ready after {SERVICES_READY:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(services)
}

/// The names `adb shell service list` must show: services.toml's rows that atl-system-services registers without a health HAL or FEATURE_WIFI ([`NEEDS_HEALTH`], [`NEEDS_WIFI_FEATURE`] left out)
/// and servicemanager's own `manager` (cmds/servicemanager/main.cpp), sorted.
fn door_names(services: &[String]) -> Vec<String> {
    let mut names: Vec<String> = services
        .iter()
        .filter(|s| {
            !NEEDS_HEALTH.contains(&s.as_str()) && !NEEDS_WIFI_FEATURE.contains(&s.as_str())
        })
        .cloned()
        .collect();
    names.push("manager".to_owned());
    names.sort();
    names
}

/// The service names in `service list` output (cmds/service/service.cpp: `Found N services:`, then `<index>\t<name>: [<interface>]` per service), sorted.
fn listed_names(text: &str) -> Vec<String> {
    let mut names: Vec<String> = text
        .lines()
        .filter_map(|l| {
            let (index, rest) = l.split_once('\t')?;
            index.trim().parse::<usize>().ok()?;
            Some(rest.split(": [").next()?.to_owned())
        })
        .collect();
    names.sort();
    names
}

/// The host pids of the door's peers in binderd's log: its `binderd: process <pid> uid 2000 sandboxed 1` rows (a sandboxed shell-uid registration comes only through the door; the gate's own shell-uid processes are not sandboxed-tagged).
fn door_pids(log: &str) -> Vec<i32> {
    log.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l
                .strip_prefix("binderd: process ")?
                .split_whitespace()
                .collect();
            matches!(f.get(1..)?, ["uid", "2000", "sandboxed", "1"])
                .then(|| f[0].parse().ok())
                .flatten()
        })
        .collect()
}

/// The door check's failures. Unbroken: every run listed `want` exactly and binderd holds one door row per run, pids distinct. Broken (`broken`): every run listed nothing and binderd holds no door row.
fn door_fails(want: &[String], listed: &[Vec<String>], pids: &[i32], broken: bool) -> Vec<String> {
    let mut fails = Vec::new();
    for (i, names) in listed.iter().enumerate() {
        let ok = if broken {
            names.is_empty()
        } else {
            names == want
        };
        if !ok {
            fails.push(format!(
                "binder door: `service list` run {i} listed {names:?}, want {}",
                if broken {
                    "nothing".to_owned()
                } else {
                    format!("{want:?}")
                }
            ));
        }
    }
    let mut distinct = pids.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    let rows = if broken { 0 } else { listed.len() };
    if pids.len() != rows || distinct.len() != pids.len() {
        fails.push(format!(
            "binder door: binderd registered shell processes {pids:?}, want {rows} distinct pids (one connection per process)"
        ));
    }
    fails
}

/// Asks [`host`] to end the run and waits for it to: adbd, the services and binderd are gone when it answers `exited`. Returns binderd's log.
fn end_host(dir: &Path) -> Result<String> {
    std::fs::write(dir.join(STOP), "")?;
    let start = Instant::now();
    while !std::fs::read_to_string(dir.join(STATE))?
        .lines()
        .any(|l| l.starts_with(EXITED))
    {
        ensure!(
            start.elapsed() < RUN_LIMIT,
            "adb-host did not end within {RUN_LIMIT:?}: {}",
            std::fs::read_to_string(dir.join(HOST_LOG)).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(std::fs::read_to_string(dir.join(BINDERD_LOG))?)
}

/// A binary the gate runs is not built: `b`, then adb's command on `host`.
fn missing(b: &Path, host: &str) -> String {
    crate::build_state::hint(host, "adb", None, format!("{} missing", b.display()))
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let out = crate::build_state::gate_out(root, args.out.as_deref(), &args.host, "adb")?;
    let device = out.join("device");
    let adbd = device.join("adbd/adbd");
    let adb_client = args
        .client
        .clone()
        .unwrap_or_else(|| out.join("host/adb/adb"));
    for b in [
        &adbd,
        &device.join("sh/sh"),
        &device.join("toolbox/toolbox"),
        &device.join("service/service"),
        &device.join("servicemanager/servicemanager"),
        &adb_client,
    ] {
        ensure!(b.is_file(), "{}", missing(b, &args.host));
    }
    // a host without the helpers cannot run the profile at all: its own verdict, not a failure
    if let Some(helper) = missing_helper(&std::env::var_os("PATH").unwrap_or_default()) {
        println!("adb: host lacks {helper} ({MAP_HELPERS_PACKAGE})");
        let skipped = format!("adb -- host lacks {helper}");
        println!(
            "{}",
            crate::verdict::Verdict {
                cmd: "adb",
                total: None,
                skipped: vec![skipped.as_str()],
                failures: Vec::new(),
            }
            .line()
        );
        return Ok(ExitCode::SUCCESS);
    }
    // held shared for the run: the run dir stays while adbd runs from it
    let (test, _held) = xtask::out_run::fresh_root(root, "adb")?;
    let abis = stage(
        root,
        &args.host,
        &test,
        &out,
        &crate::gate_build::ensure(root, &out, &[crate::gate_build::Group::Release])?,
    )?;
    let home = test.join("home");
    std::fs::create_dir_all(&home)?;
    let server_port = free_port()?;
    // the client's key pair, made by the client itself (adb keygen), as ~/.android/adbkey{,.pub} on a desktop
    let mut keys = Vec::new();
    if args.client.is_none() {
        let dot = home.join(".android");
        std::fs::create_dir_all(&dot)?;
        let key = dot.join("adbkey");
        let (text, ok) = client(
            &adb_client,
            &home,
            server_port,
            &["keygen", &key.display().to_string()],
        )?;
        ensure!(ok, "adb keygen failed: {text}");
        keys.push(dot.join("adbkey.pub"));
    }
    keys.extend(args.key.clone());
    if args.break_auth {
        keys.clear();
    }

    // ATL's property area: the out dir's build.prop + the listen spec, laid out by the property service (the broker's own writer)
    let base = std::fs::read_to_string(out.join(crate::host_art::BUILD_PROP))?;
    let want_sdk = prop_of(&base, SDK_PROP).context("build.prop has no ro.build.version.sdk")?;
    let build_prop = test.join("build.prop");
    let port = free_port()?;
    std::fs::write(
        &build_prop,
        format!("{base}\n{LISTEN_PROP}=tcp:localhost:{port}\n"),
    )?;
    let service = crate::gate_build::property_service(root, &out)?;
    let status = Command::new(&service)
        .arg("--build-prop")
        .arg(&build_prop)
        .arg("--out")
        .arg(test.join(AREA))
        .status()?;
    ensure!(status.success(), "atl-property-service failed ({status})");
    device_view(&test.join(VIEW), &device, &keys)?;

    let unit = HostUnit::start(&test, &abis)?;
    let adbd_log = test.join(ADBD_LOG);
    let mut fails = Vec::new();
    let start = Instant::now();
    let mut ancestry = None;
    let found = loop {
        let state = std::fs::read_to_string(test.join(STATE)).unwrap_or_default();
        for l in state.lines() {
            if let Some(chain) = l.strip_prefix(READY) {
                ancestry = Some(
                    chain
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                );
            } else if l.starts_with(EXITED) || l.starts_with(ERROR) {
                bail!(
                    "adb-host: {l} before adbd listened\nhost log:\n{}\nadbd log:\n{}",
                    std::fs::read_to_string(test.join(HOST_LOG)).unwrap_or_default(),
                    std::fs::read_to_string(&adbd_log).unwrap_or_default()
                );
            }
        }
        let mut l = listeners(&std::fs::read_to_string("/proc/net/tcp")?, port);
        l.extend(listeners(&std::fs::read_to_string("/proc/net/tcp6")?, port));
        if (!l.is_empty() && ancestry.is_some()) || start.elapsed() > START_LIMIT {
            break l;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    println!("adb: adbd ancestry: {ancestry:?}");
    if let Some(why) = sandbox_refusal(ancestry.as_deref().unwrap_or_default()) {
        fails.push(format!("adbd_runs_under_atl_sandbox: {why}"));
    }
    if found != [loopback(port)] {
        fails.push(format!(
            "listeners on port {port}: {found:?}, want only 127.0.0.1"
        ));
    }
    let serial = format!("127.0.0.1:{port}");
    let (conn, _) = client(&adb_client, &home, server_port, &["connect", &serial])?;
    println!("adb: connect: {}", conn.trim());
    let (sdk, sdk_ok) = client(
        &adb_client,
        &home,
        server_port,
        &["-s", &serial, "shell", "getprop", SDK_PROP],
    )?;
    let (id, _) = client(
        &adb_client,
        &home,
        server_port,
        &["-s", &serial, "shell", IDENTITY],
    )?;
    let (devices, _) = client(&adb_client, &home, server_port, &["devices"])?;
    println!(
        "adb: getprop {SDK_PROP}: {}\nadb: id: {}\nadb: devices: {}",
        sdk.trim(),
        id.trim(),
        devices.trim()
    );
    let log = std::fs::read_to_string(&adbd_log)?;
    if args.break_auth {
        let state = device_state(&devices, &serial);
        if state != Some("unauthorized") {
            fails.push(format!(
                "without adb_keys: {serial} is {state:?} in adb devices, want unauthorized: {devices:?}"
            ));
        }
        if sdk_ok || sdk.trim() == want_sdk {
            fails.push(format!(
                "without adb_keys: getprop {SDK_PROP} = {sdk:?} (ok {sdk_ok}), want no answer"
            ));
        }
        if log.contains(AUTH_SKIPPED) {
            fails.push(format!("without adb_keys: adbd log has {AUTH_SKIPPED:?}"));
        }
    } else {
        // auth is enforced (break mode: no key -> unauthorized) and the run's key is accepted (serial reads device)
        if log.contains(AUTH_SKIPPED) {
            fails.push(format!("auth_required: adbd log has {AUTH_SKIPPED:?}"));
        }
        let state = device_state(&devices, &serial);
        if state != Some("device") {
            fails.push(format!(
                "auth_required: {serial} is {state:?} in adb devices, want device (key accepted): {devices:?}"
            ));
        }
        if !sdk_ok || sdk.trim() != want_sdk {
            fails.push(format!(
                "getprop {SDK_PROP} = {:?}, want {want_sdk:?} (build.prop)",
                sdk.trim()
            ));
        }
        if !is_shell_identity(&id) {
            fails.push(format!(
                "adb shell identity = {:?}, want uid/gid 2000 and groups {SHELL_GROUPS:?}",
                id.trim()
            ));
        }
    }
    // binder door: each `service list` is one process of adbd's shell, so one door connection
    let want_names = door_names(&crate::sepolicy::services_names(root)?);
    if args.break_door {
        std::fs::set_permissions(
            test.join(DOOR_FILE),
            std::os::unix::fs::PermissionsExt::from_mode(0o000),
        )?;
    }
    // `--break-auth`: the shell never runs, so no `service` process and no door row is expected
    let door_runs = if args.break_auth { 0 } else { DOOR_RUNS };
    let mut listed = Vec::new();
    for _ in 0..door_runs {
        let (text, _) = client(
            &adb_client,
            &home,
            server_port,
            &["-s", &serial, "shell", "service", "list"],
        )?;
        println!("adb: service list: {}", text.trim().replace('\n', " | "));
        listed.push(listed_names(&text));
    }
    if args.serve.is_none() {
        let binderd_log = end_host(&test)?;
        fails.extend(door_fails(
            &want_names,
            &listed,
            &door_pids(&binderd_log),
            args.break_door,
        ));
    } else {
        println!(
            "adb: binder door rows not checked with --serve (binderd prints them when the run ends)"
        );
    }
    for f in &fails {
        println!("adb: FAIL {f}");
    }
    let pass = fails.is_empty();
    if pass {
        println!(
            "adb: pass ({} via AOSP adb -> adbd on 127.0.0.1:{port})",
            if args.break_auth {
                "unauthorized without adb_keys"
            } else if args.break_door {
                "no service list through the broken door"
            } else {
                "getprop + id + service list through the door"
            }
        );
    } else {
        println!("adbd log:\n{}", std::fs::read_to_string(&adbd_log)?);
        println!("{}", crate::verdict::gate("adb", &fails));
    }
    if let Some(secs) = args.serve {
        println!("adb: serving on {serial} for {secs} s");
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until
            && !std::fs::read_to_string(test.join(STATE))?
                .lines()
                .any(|l| l.starts_with(EXITED))
        {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let _ = client(&adb_client, &home, server_port, &["kill-server"]);
    unit.stop()?;
    Ok(if pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_binary_names_the_command() {
        assert_eq!(
            missing(Path::new("/o/device/adbd/adbd"), "x86_64"),
            "/o/device/adbd/adbd missing: run `cargo xtask native --host x86_64 --for adb`"
        );
    }

    /// The init namespace's map (user_namespaces(7): identity over the whole range) maps root; an unprivileged namespace (xtask's tree namespace: `1000 1000 1`) does not, nor
    /// does a map whose root row has count 0.
    #[test]
    fn host_root_mapping_reads_uid_map() {
        assert!(maps_host_root("         0          0 4294967295\n"));
        assert!(!maps_host_root("      1000       1000          1\n"));
        assert!(maps_host_root("2000 1000 1\n0 0 1\n"));
        assert!(!maps_host_root("0 0 0\n"));
        assert!(!maps_host_root(""));
    }

    /// The serial's own line: another listed device's `unauthorized` does not answer for it; an unlisted serial is None.
    #[test]
    fn device_state_matches_the_serial() {
        let devices =
            "List of devices attached\n127.0.0.1:5555\tdevice\n127.0.0.1:5556\tunauthorized\n\n";
        assert_eq!(
            device_state(devices, "127.0.0.1:5556"),
            Some("unauthorized")
        );
        assert_eq!(device_state(devices, "127.0.0.1:5555"), Some("device"));
        assert_eq!(device_state(devices, "127.0.0.1:5557"), None);
        assert_eq!(device_state(devices, "127.0.0.1"), None);
    }

    /// A PATH with only newuidmap names newgidmap; with both, none; an empty PATH names the first.
    #[test]
    fn missing_helper_searches_path() {
        let dir = std::env::temp_dir().join(format!("adb-helpers-{}", std::process::id()));
        let (one, both) = (dir.join("one"), dir.join("both"));
        for d in [&one, &both] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(one.join("newuidmap"), "").unwrap();
        for h in MAP_HELPERS {
            std::fs::write(both.join(h), "").unwrap();
        }
        assert_eq!(missing_helper(one.as_os_str()), Some("newgidmap"));
        assert_eq!(missing_helper(both.as_os_str()), None);
        assert_eq!(missing_helper(std::ffi::OsStr::new("")), Some("newuidmap"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// /proc/net/tcp rows (proc(5) layout): a 127.0.0.1:5555 listener, a 0.0.0.0:5555 listener, an established 5555 connection; only LISTEN rows count.
    #[test]
    fn listeners_read_proc_net_tcp() {
        let t = "  sl  local_address rem_address   st\n   0: 0100007F:15B3 00000000:0000 0A 0\n   1: 00000000:15B3 00000000:0000 0A 0\n   2: 0100007F:15B3 0100007F:9C40 01 0\n";
        // 5555 = 0x15B3
        assert_eq!(listeners(t, 5555), ["0100007F:15B3", "00000000:15B3"]);
        assert_eq!(loopback(5555), "0100007F:15B3");
    }

    /// proc(5) status lines as IDENTITY prints them; a missing group, an extra one or a root saved uid fail.
    #[test]
    fn shell_identity_reads_status() {
        let groups = "1004 1007 1011 1015 1028 1078 1079 3001 3002 3003 3006 3009 3011 3012";
        let ok =
            format!("Uid: 2000\t2000\t2000\t2000\nGid: 2000\t2000\t2000\t2000\nGroups: {groups}\n");
        assert!(is_shell_identity(&ok));
        assert!(!is_shell_identity(&ok.replace(" 3012", "")));
        assert!(!is_shell_identity(&ok.replace("3012", "3012 65534")));
        assert!(!is_shell_identity(
            &ok.replace("Uid: 2000\t2000\t2000", "Uid: 2000\t2000\t0")
        ));
    }

    #[test]
    fn prop_of_takes_the_last_assignment() {
        assert_eq!(
            prop_of(
                "a=1\nro.build.version.sdk = 35\nro.build.version.sdk=36\n",
                SDK_PROP
            )
            .as_deref(),
            Some("36")
        );
        assert_eq!(prop_of("a=1\n", SDK_PROP), None);
    }

    fn names(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| (*s).to_owned()).collect()
    }

    /// services.toml's rows plus `manager`, sorted whatever the input order; the health-HAL rows are not expected.
    #[test]
    fn door_names_add_manager_sorted() {
        assert_eq!(
            door_names(&names(&[
                "window",
                "batterystats",
                "activity",
                "batteryproperties"
            ])),
            names(&["activity", "manager", "window"])
        );
    }

    /// `service list` output (service.cpp): the `Found N services:` header and a line without an index are skipped; the interface after `: [` is cut.
    #[test]
    fn listed_names_read_service_list() {
        let t = "Found 3 services:\n0\tmanager: [android.os.IServiceManager]\n1\twindow: []\n10\tactivity: [android.app.IActivityManager]\nnoise\n";
        assert_eq!(listed_names(t), names(&["activity", "manager", "window"]));
        assert!(listed_names("Found 0 services:\n").is_empty());
        assert!(listed_names("service: not found\n").is_empty());
    }

    /// Only `uid 2000 sandboxed 1` rows are door peers: a host-tagged shell-uid row, another uid, a truncated row and other binderd lines are not.
    #[test]
    fn door_pids_take_sandboxed_shell_rows() {
        let log = "binderd: process 11 uid 2000 sandboxed 1\nbinderd: process 12 uid 2000 sandboxed 0\nbinderd: process 13 uid 1000 sandboxed 1\nbinderd: process 14 uid 2000\nbinderd: process \nbinderd: process 15 uid 2000 sandboxed 1\nbinderd: fault x\n";
        assert_eq!(door_pids(log), [11, 15]);
        assert!(door_pids("").is_empty());
    }

    /// Unbroken: all runs list `want` and pids are one distinct row per run. A wrong list, a missing row and a repeated pid each fail alone.
    #[test]
    fn door_fails_unbroken() {
        let want = names(&["manager", "window"]);
        let ok = vec![want.clone(); 3];
        assert!(door_fails(&want, &ok, &[5, 6, 7], false).is_empty());
        let mut bad = ok.clone();
        bad[1] = names(&["manager"]);
        let f = door_fails(&want, &bad, &[5, 6, 7], false);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("run 1"), "{f:?}");
        let f = door_fails(&want, &ok, &[5, 6], false);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("registered"), "{f:?}");
        assert_eq!(door_fails(&want, &ok, &[5, 6, 6], false).len(), 1);
    }

    /// `--break-auth` makes no `service list` run: no runs expect no door row (a shell that ran anyway shows as a row).
    #[test]
    fn door_fails_without_runs() {
        let want = names(&["manager"]);
        assert!(door_fails(&want, &[], &[], false).is_empty());
        assert_eq!(door_fails(&want, &[], &[5], false).len(), 1);
    }

    /// Broken: passes only when every run listed nothing and binderd saw no door peer; a working door under `--break-door` fails.
    #[test]
    fn door_fails_broken() {
        let want = names(&["manager"]);
        let empty = vec![Vec::new(); 3];
        assert!(door_fails(&want, &empty, &[], true).is_empty());
        assert_eq!(door_fails(&want, &empty, &[5], true).len(), 1);
        let works = vec![want.clone(); 3];
        assert_eq!(door_fails(&want, &works, &[], true).len(), 3);
    }
}
