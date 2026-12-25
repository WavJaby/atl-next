// SPDX-License-Identifier: AGPL-3.0-or-later
//! The desktop's HTTP proxy as a native Linux program finds it, in the form Android can say ([`HostProxy`]), and the request that proves it reaches the Internet.
//! Source: GSettings `org.gnome.system.proxy` when it is on (mode `manual` or `auto`), else `https_proxy` / `http_proxy` / `no_proxy` of this process's environment.
//! Mode `none` leaves the environment to decide: the schema is installed on nearly every GTK host with that default, so its presence says nothing.
//! ProxyInfo holds one HTTP proxy for http and https: the https one, else the http one. SOCKS, a PAC script (mode `auto`), a TLS connection to the proxy and an IPv6 literal have no form there: no proxy, said in the log.
//! Credentials have none either: dropped, said without their value; such a proxy answers 407.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::Sender;
use std::time::Duration;

use atl_platform_host_api::{Connectivity, HostProxy, NetworkError};
use gtk4::gio;
use gtk4::gio::prelude::*;
use gtk4::glib;

const SCHEMA: &str = "org.gnome.system.proxy";
/// NetworkStack res/values/config.xml default_captive_portal_http_url: what NetworkMonitor's HTTP probe asks for; 204 = the Internet, any other success or a redirect = a portal.
const PROBE_HOST: &str = "connectivitycheck.gstatic.com";
const PROBE_PATH: &str = "/generate_204";
/// NetworkMonitor.SOCKET_TIMEOUT_MS: connect and read, each.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// More than any status line; the rest of the answer is not read.
const STATUS_LINE_MAX: usize = 1024;

/// What a source says, before the mapping. URLs as the environment writes them (`[http://][user:pass@]host[:port][/]`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Setting {
    https: Option<String>,
    http: Option<String>,
    direct: Vec<String>,
}

/// The proxy in force now.
pub(crate) fn current() -> Option<HostProxy> {
    let setting = match from_gsettings() {
        Some(on) => on,
        None => from_env(|name| std::env::var(name).ok()),
    };
    map(&setting)
}

fn schema_settings() -> Option<gio::Settings> {
    // Settings::new aborts the process on a missing schema
    gio::SettingsSchemaSource::default()?.lookup(SCHEMA, true)?;
    Some(gio::Settings::new(SCHEMA))
}

/// `None` = the desktop's setting is off or absent.
fn from_gsettings() -> Option<Setting> {
    let s = schema_settings()?;
    match s.string("mode").as_str() {
        "manual" => {}
        "auto" => {
            tracing::warn!("proxy: a PAC script (mode auto) is not supported; no proxy");
            return Some(Setting::default());
        }
        _ => return None,
    }
    let url = |scheme: &str| {
        let c = s.child(scheme);
        let (host, port) = (c.string("host"), c.int("port"));
        (!host.is_empty() && port > 0).then(|| format!("{host}:{port}"))
    };
    Some(Setting {
        https: url("https"),
        http: url("http"),
        direct: s
            .strv("ignore-hosts")
            .iter()
            .map(|h| h.to_string())
            .collect(),
    })
}

/// curl's names: `HTTP_PROXY` in capitals is not read (a CGI request header could set it).
fn from_env(var: impl Fn(&str) -> Option<String>) -> Setting {
    let get = |names: &[&str]| names.iter().find_map(|n| var(n).filter(|v| !v.is_empty()));
    Setting {
        https: get(&["https_proxy", "HTTPS_PROXY"]),
        http: get(&["http_proxy"]),
        direct: get(&["no_proxy", "NO_PROXY"])
            .map(|v| {
                v.split([',', ' '])
                    .filter(|h| !h.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn map(s: &Setting) -> Option<HostProxy> {
    // no_proxy=*: everything goes direct
    if s.direct.iter().any(|h| h == "*") {
        return None;
    }
    let (host, port) = authority(s.https.as_ref().or(s.http.as_ref())?)?;
    let mut exclusions: Vec<String> = Vec::new();
    for e in s.direct.iter().flat_map(|h| exclusion(h)) {
        if !exclusions.contains(&e) {
            exclusions.push(e);
        }
    }
    Some(HostProxy {
        host,
        port,
        exclusions,
    })
}

/// Host and port of an HTTP proxy URL; `None` (logged, credentials never) for what ProxyInfo cannot say.
fn authority(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    if !scheme.eq_ignore_ascii_case("http") {
        tracing::warn!("proxy: a {scheme} proxy has no Android form; no proxy");
        return None;
    }
    let rest = rest.split('/').next().unwrap_or_default();
    let addr = match rest.rsplit_once('@') {
        Some((_, addr)) => {
            tracing::warn!("proxy: its credentials have no Android form; dropped");
            addr
        }
        None => rest,
    };
    // no port: the http scheme's
    let (host, port) = match addr.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok().filter(|p| *p != 0)),
        None => (addr, Some(80)),
    };
    match port {
        Some(port) if labels_ok(host, false) => Some((host.to_owned(), port)),
        _ => {
            tracing::warn!("proxy: {addr:?} is no host[:port] ProxyInfo accepts; no proxy");
            None
        }
    }
}

/// ProxyUtils NAME_IP_REGEX (EXCL_REGEX with `star`): labels of letters and digits (and `*`) joined by single `.` or `-`. One entry outside it makes the whole ProxyInfo invalid, and ProxyTracker then ignores the proxy.
fn labels_ok(s: &str, star: bool) -> bool {
    s.split(['.', '-']).all(|l| {
        !l.is_empty()
            && l.chars()
                .all(|c| c.is_ascii_alphanumeric() || (star && c == '*'))
    })
}

/// A direct host in ProxyInfo's syntax. A name means itself and its subdomains (GSimpleProxyResolver, curl), so it becomes two entries; a network on an octet boundary becomes `a.b.*`.
/// What has no form there (other networks, IPv6, a port) is left out, logged: those hosts go through the proxy.
fn exclusion(entry: &str) -> Vec<String> {
    let entry = entry.trim().to_ascii_lowercase();
    if let Some((net, bits)) = entry.split_once('/')
        && let (Ok(IpAddr::V4(net)), Ok(bits @ (8 | 16 | 24 | 32))) =
            (net.parse(), bits.parse::<usize>())
    {
        let octets = net.octets().map(|o| o.to_string());
        let kept = octets[..bits / 8].join(".");
        return vec![if bits == 32 {
            kept
        } else {
            format!("{kept}.*")
        }];
    }
    let name = entry.strip_prefix('*').unwrap_or(&entry);
    let name = name.strip_prefix('.').unwrap_or(name);
    if !labels_ok(name, true) {
        // DefaultProxySelector always adds ::1 to a non-empty list
        if name != "::1" {
            tracing::warn!("proxy: the direct host {entry:?} has no Android form; left out");
        }
        return Vec::new();
    }
    if name.parse::<IpAddr>().is_ok() || name == "localhost" {
        return vec![name.to_owned()];
    }
    vec![name.to_owned(), format!("*.{name}")]
}

/// Asks for NetworkMonitor's HTTP probe URL through `proxy`: the verdict and this side's address of the connection; `Err` = no answer that shows the Internet.
pub(crate) fn probe(proxy: &HostProxy) -> std::io::Result<(Connectivity, IpAddr)> {
    let mut last = std::io::Error::other("the proxy's name has no address");
    for addr in (proxy.host.as_str(), proxy.port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, PROBE_TIMEOUT) {
            Ok(stream) => return ask(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn ask(mut stream: TcpStream) -> std::io::Result<(Connectivity, IpAddr)> {
    stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
    // one write: write! on the stream sends a segment per fragment, and a proxy may judge the first
    let request = format!(
        "GET http://{PROBE_HOST}{PROBE_PATH} HTTP/1.1\r\nHost: {PROBE_HOST}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    let mut head = Vec::new();
    let mut buf = [0u8; 256];
    while !head.contains(&b'\n') && head.len() < STATUS_LINE_MAX {
        match stream.read(&mut buf)? {
            0 => break,
            n => head.extend_from_slice(&buf[..n]),
        }
    }
    let line = String::from_utf8_lossy(&head);
    let line = line.lines().next().unwrap_or_default();
    let verdict =
        verdict(line).ok_or_else(|| std::io::Error::other(format!("answered {line:?}")))?;
    Ok((verdict, stream.local_addr().map(|a: SocketAddr| a.ip())?))
}

/// NetworkMonitor's reading of the HTTP probe: 204 = success, 200..=399 = a portal, the rest failed.
fn verdict(status_line: &str) -> Option<Connectivity> {
    let code: u16 = status_line
        .strip_prefix("HTTP/")?
        .split(' ')
        .nth(1)?
        .parse()
        .ok()?;
    match code {
        204 => Some(Connectivity::Full),
        200..=399 => Some(Connectivity::Portal),
        _ => None,
    }
}

/// Reports each change of the desktop's setting on `changed`, from a thread with its own main context (a GSettings object signals on the context it was made in). No schema: nothing to watch.
/// Returns once the signals are armed, so a read after it misses no change.
pub(crate) fn watch(changed: Sender<()>) -> Result<(), NetworkError> {
    let (armed_tx, armed) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("proxy-watch".into())
        .spawn(move || {
            let ctx = glib::MainContext::new();
            let ran = ctx.with_thread_default(|| {
                let Some(top) = schema_settings() else {
                    return;
                };
                let watched = [top.child("http"), top.child("https"), top];
                for s in &watched {
                    let changed = changed.clone();
                    s.connect_changed(None, move |s, key| {
                        // the read is what arms the next signal of a key (g_settings_changed doc)
                        let _ = s.value(key);
                        let _ = changed.send(());
                    });
                    for key in s.settings_schema().iter().flat_map(|c| c.list_keys()) {
                        let _ = s.value(&key);
                    }
                }
                let _ = armed_tx.send(());
                glib::MainLoop::new(Some(&ctx), false).run();
            });
            if let Err(e) = ran {
                tracing::warn!("proxy: the desktop's setting is not watched: {e}");
            }
        })
        .map_err(|e| NetworkError(format!("proxy-watch thread: {e}")))?;
    // an error = the thread ended without a watch (no schema, or said so in the log)
    let _ = armed.recv();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Option<HostProxy> {
        map(&from_env(|n| {
            vars.iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| (*v).to_owned())
        }))
    }

    fn proxy(host: &str, port: u16, exclusions: &[&str]) -> Option<HostProxy> {
        Some(HostProxy {
            host: host.into(),
            port,
            exclusions: exclusions.iter().map(|e| (*e).to_owned()).collect(),
        })
    }

    #[test]
    fn no_setting_is_no_proxy() {
        assert_eq!(env(&[]), None);
        assert_eq!(env(&[("http_proxy", "")]), None);
        assert_eq!(env(&[("no_proxy", "localhost")]), None);
        assert_eq!(
            env(&[("http_proxy", "http://127.0.0.1:3128"), ("no_proxy", "*")]),
            None
        );
    }

    #[test]
    fn the_https_proxy_wins_and_the_http_one_serves_both() {
        assert_eq!(
            env(&[("http_proxy", "http://127.0.0.1:3128/")]),
            proxy("127.0.0.1", 3128, &[])
        );
        assert_eq!(
            env(&[
                ("http_proxy", "a.example:1"),
                ("https_proxy", "b.example:2")
            ]),
            proxy("b.example", 2, &[])
        );
        // the http scheme's port
        assert_eq!(
            env(&[("http_proxy", "http://gate")]),
            proxy("gate", 80, &[])
        );
    }

    #[test]
    fn credentials_are_dropped_and_other_kinds_refused() {
        assert_eq!(
            env(&[("http_proxy", "http://me:p@ss@gate:8080")]),
            proxy("gate", 8080, &[])
        );
        for url in [
            "socks5://gate:1080",
            "https://gate:443",
            "http://[::1]:3128",
            "gate:0",
            "gate:x",
            "my_gate:80",
        ] {
            assert_eq!(env(&[("http_proxy", url)]), None, "{url}");
        }
    }

    /// GNOME's default list, then curl's forms. `10.1.0.0/12` crosses an octet; `::1` and it have no form in EXCL_REGEX.
    #[test]
    fn direct_hosts_in_proxy_info_syntax() {
        let s = Setting {
            http: Some("gate:1".into()),
            https: None,
            direct: [
                "localhost",
                "127.0.0.0/8",
                "::1",
                "10.1.0.0/12",
                "192.168.7.0/24",
                "10.0.0.5",
                ".Corp.example",
                "*.lan",
                "corp.example",
            ]
            .map(str::to_owned)
            .to_vec(),
        };
        assert_eq!(
            map(&s),
            proxy(
                "gate",
                1,
                &[
                    "localhost",
                    "127.*",
                    "192.168.7.*",
                    "10.0.0.5",
                    "corp.example",
                    "*.corp.example",
                    "lan",
                    "*.lan"
                ]
            )
        );
    }

    #[test]
    fn only_a_204_is_the_internet() {
        assert_eq!(verdict("HTTP/1.1 204 No Content"), Some(Connectivity::Full));
        assert_eq!(verdict("HTTP/1.0 302 Found"), Some(Connectivity::Portal));
        for failed in ["HTTP/1.1 407 Auth", "HTTP/1.1 502 Bad Gateway", "", "junk"] {
            assert_eq!(verdict(failed), None, "{failed:?}");
        }
    }

    /// A proxy that answers, and a closed port. The request is absolute-form (RFC 9112 3.2.2), which is what makes it a proxy request.
    #[test]
    fn the_probe_goes_through_the_proxy() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        let at = proxy("127.0.0.1", port, &[]).expect("proxy");
        let server = std::thread::spawn(move || {
            let (mut c, _) = l.accept().expect("accept");
            let mut buf = [0u8; 512];
            let n = c.read(&mut buf).expect("request");
            c.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .expect("answer");
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let (verdict, from) = probe(&at).expect("answered");
        assert_eq!(verdict, Connectivity::Full);
        assert!(from.is_loopback());
        let request = server.join().expect("server");
        assert!(
            request.starts_with("GET http://connectivitycheck.gstatic.com/generate_204 HTTP/1.1"),
            "{request}"
        );
        // the listener is gone with the thread
        assert!(probe(&at).is_err());
    }
}
