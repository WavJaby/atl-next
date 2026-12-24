// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test host-proxy`: an app on a host with no default route whose HTTP proxy is the only way out. atld runs in a network namespace with only `lo` ([`Runtime::offline`]) and `http_proxy` / `https_proxy` in its environment;
//! the gate's own proxy ([`serve`]) joins that namespace and answers every request itself, so nothing leaves the machine.
//! The proxy starts only after atld's first refused validation, so the network's appearance also shows the retry. Then the desktop's setting (GSettings, a private keyfile backend) moves the proxy, one app step per change (testdata/host-proxy, Main.java):
//! 1. the environment's proxy; 2. mode `manual`: another port, with GNOME's default direct hosts; 3. mode `auto` (a PAC script, not supported): no proxy, so no network; 4. mode `none`: the environment's again.
//!
//! Each step checks what the process knows (`http.proxyHost`, getDefaultProxy, LinkProperties, the PROXY_CHANGE sticky, the active network) and where the loads of HttpURLConnection and of the WebView went: http by the answer's port, https by the proxy's CONNECT line.
//! `--break-no-proxy`: the same run without the proxy process; it must be red.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use atl_layout::Layout;

use crate::atld_run::{Package, Run, Runtime};
use crate::nested_wayland::{ChildGuard, NestedCompositor};
use crate::wait::{LOOP_POLL, Miss, Wait, stopped_at, until_child};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory holding ART, servicemanager and the services (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Never start the proxy process: no network may appear and every load must fail, so the gate must be red.
    #[arg(long)]
    break_no_proxy: bool,
    /// Print the logs on success too.
    #[arg(long, short)]
    verbose: bool,
}

/// The gate's proxy process ([`serve`]).
#[derive(clap::Args)]
pub struct ServeArgs {
    /// Each request's `<port> <request line>` is appended here.
    #[arg(long)]
    log: PathBuf,
}

const FIXTURE: &str = "xtask-harness/testdata/host-proxy";
const PACKAGE: &str = "com.example.atlhostproxy";
/// The environment's proxy, the desktop setting's, and a plain server (Main.java loads it from 127.0.0.1). Fixed: the namespace is the run's own.
const ENV_PORT: u16 = 3128;
const DESKTOP_PORT: u16 = 3129;
const LOCAL_PORT: u16 = 3130;
/// A cold start (ART without a boot image), as `xtask test app`'s limit, plus Main.java's FIRST_MS.
const START: Duration = Duration::from_secs(225);
/// A change to the end of its step: five loads, each bounded by Main.java (10 s connect, 30 s WebView).
const STEP: Duration = Duration::from_secs(120);
const TAIL: usize = 60;
const STEPS: [&str; 4] = [
    "host-proxy-step1",
    "host-proxy-step2",
    "host-proxy-step3",
    "host-proxy-step4",
];

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(TAIL)..].join("\n")
}

/// The desktop's proxy setting as GSettings' keyfile backend stores it.
fn desktop_setting(mode: &str) -> String {
    format!(
        "[system/proxy]\nmode='{mode}'\n\n[system/proxy/http]\nhost='127.0.0.1'\nport={DESKTOP_PORT}\n"
    )
}

/// Starts [`serve`] inside atld's network namespace. The inner setpriv: joining the user namespace gains capabilities, which clears the death signal set outside.
fn start_proxy(atld: u32, log: &Path) -> Result<ChildGuard> {
    let mut cmd = Command::new("nsenter");
    cmd.args(["-t", &atld.to_string(), "-U", "-n"])
        .args(["--preserve-credentials", "--"])
        .args(["setpriv", "--pdeathsig", "KILL", "--"])
        .arg(std::env::current_exe()?)
        .arg("host-proxy-serve")
        .arg("--log")
        .arg(log);
    ChildGuard::spawn(&mut cmd)
}

/// The proxy process: a proxy on [`ENV_PORT`] and [`DESKTOP_PORT`], a plain server on [`LOCAL_PORT`]. Every answer is its own; it opens no connection.
pub fn serve(args: &ServeArgs) -> Result<ExitCode> {
    let log = Arc::new(Mutex::new(
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(&args.log)?,
    ));
    let mut lanes = Vec::new();
    for port in [ENV_PORT, DESKTOP_PORT, LOCAL_PORT] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        let log = Arc::clone(&log);
        lanes.push(std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    // a client that hangs up has no answer to read
                    let _ = answer(stream, port, &log);
                });
            }
        }));
    }
    for lane in lanes {
        let _ = lane.join();
    }
    Ok(ExitCode::SUCCESS)
}

fn answer(stream: TcpStream, port: u16, log: &Mutex<std::fs::File>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut header = String::new();
    while reader.read_line(&mut header)? > 0 && !header.trim_end().is_empty() {
        header.clear();
    }
    let request = request.trim_end();
    if request.is_empty() {
        return Ok(());
    }
    if let Ok(mut log) = log.lock() {
        writeln!(log, "{port} {request}")?;
    }
    let mut stream = stream;
    stream.write_all(response(port, request).as_bytes())
}

/// The answer to `request` on `port`: 204 to the validation, 502 to a CONNECT, else a page whose title and first line name the port. A proxy port refuses a request that is not in proxy form.
fn response(port: u16, request: &str) -> String {
    let mut words = request.split(' ');
    let (method, target) = (
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
    );
    let (status, body) = if method == "CONNECT" {
        ("502 Bad Gateway", String::new())
    } else if port != LOCAL_PORT && !target.starts_with("http://") {
        ("400 Bad Request", String::new())
    } else if target.ends_with("/generate_204") {
        ("204 No Content", String::new())
    } else {
        ("200 OK", format!("<title>via {port}</title>\n"))
    };
    // RFC 9110 8.6: a 204 carries no Content-Length
    let length = if status.starts_with("204") {
        String::new()
    } else {
        format!(
            "Content-Type: text/html\r\nContent-Length: {}\r\n",
            body.len()
        )
    };
    format!(
        "HTTP/1.1 {status}\r\n{length}Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}"
    )
}

/// What step `n` must show with the proxy on `port`; None = no proxy, so no network. `direct`: the process's `http.nonProxyHosts`.
fn step_checks(
    n: usize,
    port: Option<u16>,
    direct: &str,
    app: &str,
    proxy: &str,
) -> Vec<(String, bool)> {
    let has = |line: String| {
        app.lines()
            .any(|l| l.ends_with(&format!("AtlProxy: step {n} {line}")))
    };
    let failed = |load: &str| app.contains(&format!("AtlProxy: step {n} {load} failed "));
    let connect = |host: &str| {
        port.is_some_and(|port| {
            proxy
                .lines()
                .any(|l| l == format!("{port} CONNECT {host}-{n}.atl.test:443 HTTP/1.1"))
        })
    };
    match port {
        Some(port) => {
            let at = format!("127.0.0.1:{port}");
            vec![
                (
                    format!(
                        "step {n}: the process, the default network and the sticky name {at}, and the network is up"
                    ),
                    has(format!(
                        "state property={at} direct={direct} default={at} link={at} sticky={at} network=true"
                    )),
                ),
                (
                    format!("step {n}: HttpURLConnection's http load went through {at}"),
                    has(format!("http 200 <title>via {port}</title>")),
                ),
                (
                    format!(
                        "step {n}: HttpURLConnection's https load asked {at} for a tunnel by name"
                    ),
                    connect("url"),
                ),
                (
                    format!("step {n}: the WebView's http load went through {at}"),
                    has(format!("web title \"via {port}\"")),
                ),
                (
                    format!("step {n}: the WebView's https load asked {at} for a tunnel by name"),
                    connect("web"),
                ),
            ]
        }
        None => vec![
            (
                format!(
                    "step {n}: no proxy: no network, the properties are gone, the sticky says none"
                ),
                app.contains(&format!("AtlProxy: step {n} state property=none "))
                    && app.contains(" default=null link=null sticky=none network=false"),
            ),
            (
                format!("step {n}: every load of a name failed"),
                ["http", "https", "web", "webs"].iter().all(|l| failed(l)),
            ),
        ],
    }
}

fn checks(app: &str, proxy: &str, atld: &str) -> Vec<(String, bool)> {
    let mut all = vec![
        (
            "atld's validation was refused before the proxy ran, and tried again".to_owned(),
            atld.contains(&refused()),
        ),
        (
            "the first request through the proxy is the validation".to_owned(),
            proxy.lines().next()
                == Some("3128 GET http://connectivitycheck.gstatic.com/generate_204 HTTP/1.1"),
        ),
    ];
    all.extend(step_checks(1, Some(ENV_PORT), "", app, proxy));
    // org.gnome.system.proxy ignore-hosts' default: localhost, 127.0.0.0/8, ::1 (which ProxyInfo cannot say)
    all.extend(step_checks(
        2,
        Some(DESKTOP_PORT),
        "localhost|127.*",
        app,
        proxy,
    ));
    all.push((
        "step 2: a direct host (127.0.0.1) is reached without the proxy".to_owned(),
        app.contains("AtlProxy: step 2 local 200 <title>via 3130</title>")
            && !proxy.contains("3129 GET http://127.0.0.1"),
    ));
    all.extend(step_checks(3, None, "", app, proxy));
    all.extend(step_checks(4, Some(ENV_PORT), "", app, proxy));
    all
}

/// The head of atld's line for a validation the proxy's port refused.
fn refused() -> String {
    format!("proxy 127.0.0.1:{ENV_PORT}: Connection refused")
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    // its own work dir, so the red run may run beside the green one
    let key = if args.break_no_proxy {
        "host-proxy-break"
    } else {
        "host-proxy"
    };
    let rt = Runtime::new(
        root,
        "host-proxy",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        key,
        args.verbose,
    )?
    .with_gralloc(root)?
    .with_gl_driver(root)?;
    let work = rt.out.join(key);
    let nested = NestedCompositor::start(&work.join("nested"))?;
    let config = work.join("config");
    let keyfile = config.join("glib-2.0/settings/keyfile");
    std::fs::create_dir_all(keyfile.parent().context("the keyfile's dir")?)?;
    std::fs::write(&keyfile, desktop_setting("none"))?;
    let url = format!("http://127.0.0.1:{ENV_PORT}");
    let env = [
        ("http_proxy", url.clone()),
        ("https_proxy", url),
        // the caller's own must not leak in
        ("no_proxy", String::new()),
        ("NO_PROXY", String::new()),
        ("GSETTINGS_BACKEND", "keyfile".to_owned()),
        ("XDG_CONFIG_HOME", config.display().to_string()),
    ]
    .map(|(k, v)| (k.to_owned(), v));
    let rt = rt
        .with_ui("gtk")
        .with_wayland(&nested.socket)
        .with_monitor(nested.display().to_arg())
        .with_desktop_env(&env)
        .offline();
    let apk = rt
        .apk
        .build(&root.join(FIXTURE), &work.join("app"), &[], None, None)?;
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(PACKAGE.to_owned()),
        packages: vec![Package::base(apk)],
        shell: None,
        log_tags: "*:i".into(),
    };
    let proxy_log = work.join("proxy.log");
    std::fs::write(&proxy_log, "")?;
    let start = Instant::now();
    let mut atld = rt.start_atld(&run)?;
    let app_log = run.log(PACKAGE);
    let atld_log = run.atld_log();
    let refused = refused();
    let mut proxy = None;
    // the first miss ends the run
    let outcome = (|| -> Result<Result<(), Miss>> {
        let tried = |t: &str| t.contains(&refused);
        let first = Wait::log(
            "host-proxy-refused",
            "atld never asked the proxy",
            START,
            &atld_log,
            &tried,
        )
        .every(LOOP_POLL);
        if let Err(miss) = until_child(&first, &mut atld) {
            return Ok(Err(miss));
        }
        if !args.break_no_proxy {
            proxy = Some(start_proxy(atld.id(), &proxy_log)?);
        }
        for (i, name) in STEPS.into_iter().enumerate() {
            match i {
                1 => std::fs::write(&keyfile, desktop_setting("manual"))?,
                2 => std::fs::write(&keyfile, desktop_setting("auto"))?,
                3 => std::fs::write(&keyfile, desktop_setting("none"))?,
                _ => {}
            }
            let line = format!("AtlProxy: step {} done", i + 1);
            let done = |t: &str| t.contains(&line);
            let wait = Wait::log(
                name,
                format!("no {line:?} line"),
                if i == 0 { START } else { STEP },
                &app_log,
                &done,
            )
            .every(LOOP_POLL);
            if let Err(miss) = until_child(&wait, &mut atld) {
                return Ok(Err(miss));
            }
            if args.break_no_proxy {
                break;
            }
        }
        Ok(Ok(()))
    })();
    let ended = matches!(outcome, Ok(Err(Miss::Exited { .. })));
    if !ended {
        let _ = atld.kill();
        atld.wait()?;
    }
    drop(proxy);
    let outcome = outcome?;
    let read = atl_diag::logfiles::read;
    let (app, atld_text) = (read(&app_log), read(&atld_log));
    let services = read(&run.log("services"));
    let requests = read(&proxy_log);
    let checks = checks(&app, &requests, &atld_text);
    let named: Vec<(&str, bool)> = checks.iter().map(|(w, ok)| (w.as_str(), *ok)).collect();
    let whys = match &outcome {
        Err(late @ Miss::Late { .. }) => stopped_at("host-proxy", &named, late),
        _ => {
            for (what, ok) in &named {
                println!("host-proxy: {} {what}", if *ok { "pass" } else { "FAIL" });
            }
            let died = outcome.as_ref().err().map(Miss::text);
            died.into_iter()
                .chain(
                    named
                        .iter()
                        .filter(|(_, ok)| !ok)
                        .map(|(what, _)| (*what).to_owned()),
                )
                .collect()
        }
    };
    if args.verbose || !whys.is_empty() {
        println!("---- proxy requests\n{requests}");
        let said: Vec<&str> = app.lines().filter(|l| l.contains("AtlProxy: ")).collect();
        println!("---- app lines\n{}", said.join("\n"));
    }
    if whys.is_empty() {
        println!(
            "host-proxy: pass ({} checks in {:.1?})",
            named.len(),
            start.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    // the starvation rule (starvation.rs); a run whose atld exited is never excused
    if !ended {
        let faults: Vec<Miss> = match &outcome {
            Err(late @ Miss::Late { .. }) => vec![late.clone()],
            _ => whys.iter().cloned().map(Miss::Wrong).collect(),
        };
        if let Some(code) =
            crate::starvation::judge_row("host-proxy", &faults, &services, &atld_text)
        {
            return Ok(code);
        }
    }
    println!("---- atld log (last {TAIL})\n{}", tail(&atld_text));
    println!("---- services log (last {TAIL})\n{}", tail(&services));
    println!("---- app log (last {TAIL})\n{}", tail(&app));
    println!("{}", crate::verdict::gate("host-proxy", &whys));
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proxy_answers_everything_itself() {
        let status = |port, request| {
            response(port, request)
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned()
        };
        assert_eq!(
            status(
                ENV_PORT,
                "GET http://connectivitycheck.gstatic.com/generate_204 HTTP/1.1"
            ),
            "HTTP/1.1 204 No Content"
        );
        assert_eq!(
            status(ENV_PORT, "CONNECT url-1.atl.test:443 HTTP/1.1"),
            "HTTP/1.1 502 Bad Gateway"
        );
        // a client that took the proxy for the origin server
        assert_eq!(
            status(DESKTOP_PORT, "GET /page HTTP/1.1"),
            "HTTP/1.1 400 Bad Request"
        );
        assert!(
            response(DESKTOP_PORT, "GET http://url-2.atl.test/page HTTP/1.1")
                .ends_with("\r\n\r\n<title>via 3129</title>\n")
        );
    }

    /// The lines of a run without a proxy process: Main.java's step 1 after its wait, every load failed.
    #[test]
    fn a_run_without_the_proxy_is_red() {
        let app = "I AtlProxy: step 1 state property=none direct=null default=null link=null sticky=null network=false\n\
                   I AtlProxy: step 1 http failed UnknownHostException\nI AtlProxy: step 1 web failed -2\n";
        assert!(
            step_checks(1, Some(ENV_PORT), "", app, "")
                .iter()
                .all(|(_, ok)| !ok)
        );
    }
}
