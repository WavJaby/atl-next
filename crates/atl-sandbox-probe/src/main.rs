// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-sandbox-probe: what an app process can reach, as `probe: <check>=<outcome>` on stdout, for `xtask test sandbox` to judge.
//! Usage: `atl-sandbox-probe HOME_FILE HOME_NEW OUTSIDE OWN_FILE PORT SOCKET OTHER_SOCKET FONTCONF FONTCONF_SIBLING SYSFS SYS_OTHER RESOLV`:
//! HOME_FILE an existing file in the real $HOME, HOME_NEW a name in it that does not exist, OUTSIDE a file the app's grants do not cover for writing, OWN_FILE a path in the app's own data dir, PORT a loopback TCP port the gate listens on;
//! SOCKET the granted compositor socket and OTHER_SOCKET a host socket beside it, FONTCONF the granted fontconfig file and FONTCONF_SIBLING a file beside it, SYSFS a file in the granted DRM device's sysfs and SYS_OTHER a sysfs file outside it, RESOLV the resolver configuration (/etc/resolv.conf).
//! Checks: `home-read`, `home-create`, `outside-write`, `own-write` + `own-read`, `net-connect`, `socket-inet` / `socket-inet6` / `socket-unix` (socket(2) creation alone), then `socket` / `socket-other` (unix connect), `fontconf` / `fontconf-sibling`, `drm-sysfs` / `sys-other` (reads),
//! `resolv` (`ok:<first nameserver, or none>` when RESOLV reads). An outcome is `ok` or `err:<errno>`. Last, `env=<names>`: the names of its whole environment, sorted, comma-joined, no values. Exits 0 once every check ran; the gate judges the outcomes.
//! Second form `atl-sandbox-probe wayland SOCKET NAME INTERFACE VERSION`: the Wayland interfaces the compositor offers through SOCKET and a bind attempt of one global (fn `wayland`); a raw wire client, so no libwayland in the sandbox's way.
//! Third form `atl-sandbox-probe pipewire REMOTE SINK SOURCE PULSE`: the PipeWire graph as the app's client sees it through REMOTE, a capture attempt from SOURCE and silence played into SINK (module `pipewire`), and a connect to PULSE (the host's pulse socket path: must not be shown).
//! Fourth form `atl-sandbox-probe read PATH...`: `probe: read <PATH>=<outcome> ...`, each file read whole.
//! Fifth form `atl-sandbox-probe connect PATH...`: `probe: connect path:<PATH>=<outcome> abstract:<PATH>=<outcome> ...`, a unix connect to each path, and to the abstract name of the same text.
//! Built on std and rustix's socket(2) (no unsafe), stays inside the app seccomp filter (the INTERNET rule, the thread priority rule) and the stub's Landlock domain: no probe of its own beyond the file and socket calls.
#![forbid(unsafe_code)]

mod pipewire;

use rustix::net::{AddressFamily, SocketType};
use std::fs;
use std::io::{self, Write};
use std::net::TcpStream;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::Path;
use std::process::ExitCode;

/// `ok`, or `err:<raw OS error>`: EACCES (Landlock or a mode bit), ENOENT (a path the sandbox does not show), EROFS (a read-only mount).
fn outcome(r: io::Result<()>) -> String {
    match r {
        Ok(()) => "ok".to_owned(),
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(0)),
    }
}

fn read(p: &Path) -> String {
    outcome(fs::read(p).map(drop))
}

fn create(p: &Path) -> String {
    outcome(fs::File::create_new(p).map(drop))
}

fn write(p: &Path) -> String {
    outcome(fs::write(p, b"probe"))
}

fn connect(p: &Path) -> String {
    outcome(UnixStream::connect(p).map(drop))
}

fn connect_abstract(name: &str) -> String {
    outcome(
        SocketAddr::from_abstract_name(name)
            .and_then(|a| UnixStream::connect_addr(&a))
            .map(drop),
    )
}

/// A TCP connect to the gate's loopback listener: `ok`, or the errno of its socket's creation (EPERM without the INTERNET right: the seccomp rule refuses AF_INET before any address exists).
fn net(port: &str) -> String {
    match port.parse::<u16>() {
        Ok(p) => outcome(TcpStream::connect(("127.0.0.1", p)).map(drop)),
        Err(_) => format!("bad-port:{port}"),
    }
}

/// socket(domain, kind) alone, closed at once: `ok`, or the errno of the creation.
fn open_socket(domain: AddressFamily, kind: SocketType) -> String {
    outcome(
        rustix::net::socket(domain, kind, None)
            .map(drop)
            .map_err(io::Error::from),
    )
}

/// The resolver file as the sandbox shows it: `ok:<first nameserver>` (`ok:none` without one), or the read's errno (ENOENT: a link that dangles in the sandbox).
fn nameserver(p: &Path) -> String {
    match fs::read_to_string(p) {
        Ok(text) => format!("ok:{}", first_nameserver(&text).unwrap_or("none")),
        Err(e) => outcome(Err(e)),
    }
}

/// resolv.conf's first `nameserver` value (resolv_conf.c: keyword, whitespace, address).
fn first_nameserver(text: &str) -> Option<&str> {
    text.lines().find_map(|l| {
        let mut w = l.split_whitespace();
        (w.next() == Some("nameserver")).then(|| w.next()).flatten()
    })
}

/// Wayland wire (wayland.xml; connection.c): header = object id, `size << 16 | opcode`, native endian; a string = u32 length with the NUL, bytes, padding to 4.
mod wire {
    use std::io::{self, Read};

    pub const DISPLAY: u32 = 1;
    /// wl_display requests sync 0, get_registry 1; events error 0, delete_id 1. wl_registry request bind 0; event global 0. wl_callback event done 0.
    pub const SYNC: u16 = 0;
    pub const GET_REGISTRY: u16 = 1;
    pub const ERROR: u16 = 0;
    pub const BIND: u16 = 0;
    pub const GLOBAL: u16 = 0;
    pub const DONE: u16 = 0;

    pub fn word(v: u32, out: &mut Vec<u8>) {
        out.extend_from_slice(&v.to_ne_bytes());
    }

    pub fn string(s: &str, out: &mut Vec<u8>) {
        let len = s.len() + 1;
        word(len as u32, out);
        out.extend_from_slice(s.as_bytes());
        out.resize(out.len() + (len.div_ceil(4) * 4 - s.len()), 0);
    }

    /// Appends one message to `out`: a caller writes each round's messages in one write (see `wayland_session`).
    pub fn message(object: u32, opcode: u16, body: &[u8], out: &mut Vec<u8>) {
        word(object, out);
        word((((8 + body.len()) as u32) << 16) | u32::from(opcode), out);
        out.extend_from_slice(body);
    }

    pub fn read_word(b: &[u8], at: usize) -> Option<u32> {
        b.get(at..at + 4)
            .map(|w| u32::from_ne_bytes([w[0], w[1], w[2], w[3]]))
    }

    pub fn read_string(b: &[u8], at: usize) -> Option<String> {
        let len = read_word(b, at)? as usize;
        let t = b.get(at + 4..at + 4 + len)?;
        Some(String::from_utf8_lossy(t.strip_suffix(&[0]).unwrap_or(t)).into_owned())
    }

    /// The next whole message: (object, opcode, body); None at end of stream.
    pub fn next(s: &mut impl Read) -> io::Result<Option<(u32, u16, Vec<u8>)>> {
        let mut h = [0u8; 8];
        match s.read_exact(&mut h) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            r => r?,
        }
        let object = u32::from_ne_bytes([h[0], h[1], h[2], h[3]]);
        let second = u32::from_ne_bytes([h[4], h[5], h[6], h[7]]);
        let mut body = vec![0u8; ((second >> 16) as usize).saturating_sub(8)];
        s.read_exact(&mut body)?;
        Ok(Some((object, (second & 0xffff) as u16, body)))
    }
}

/// What a sync on `callback` ends in: `ok` (its done), `err:protocol:<interface error code>` (wl_display.error first), `err:closed` (the compositor hung up).
/// `global` sees every wl_registry.global on the way.
fn until_done(
    s: &mut impl io::Read,
    registry: u32,
    callback: u32,
    mut global: impl FnMut(String),
) -> io::Result<String> {
    while let Some((object, opcode, body)) = wire::next(s)? {
        if object == wire::DISPLAY && opcode == wire::ERROR {
            return Ok(format!(
                "err:protocol:{}",
                wire::read_word(&body, 4).unwrap_or(0)
            ));
        }
        if object == registry
            && opcode == wire::GLOBAL
            && let Some(i) = wire::read_string(&body, 4)
        {
            global(i);
        }
        if object == callback && opcode == wire::DONE {
            return Ok("ok".to_owned());
        }
    }
    Ok("err:closed".to_owned())
}

/// `wayland SOCKET NAME INTERFACE VERSION`: the interfaces the compositor at SOCKET offers this client, then a `wl_registry.bind` of global NAME as INTERFACE at VERSION (a global the gate saw offered outside the sandbox).
/// Prints `probe: wayland interfaces=<sorted, comma-joined> bind=<outcome>`; bind is `ok`, `err:protocol:<code>` or `err:closed` (until_done), an I/O failure `err:<errno>` for its own round (a connect failure: both).
fn wayland(socket: &str, name: &str, interface: &str, version: &str) -> String {
    let (interfaces, bind) = match UnixStream::connect(socket) {
        Ok(mut s) => wayland_session(&mut s, name, interface, version),
        Err(e) => {
            let o = outcome(Err(e));
            (o.clone(), o)
        }
    };
    format!("wayland interfaces={interfaces} bind={bind}")
}

/// [`wayland`]'s two rounds on a connected stream: (interfaces, bind outcome). Each round's requests go out in ONE write: after a refused bind the compositor posts wl_display.error and hangs up
/// (libwayland), so a sync written after the bind races that hang-up and fails with EPIPE (labwc, 2026-12-05 strace: the bind answered "invalid global", close, then the probe's separate sync write: EPIPE).
fn wayland_session(
    s: &mut (impl io::Read + Write),
    name: &str,
    interface: &str,
    version: &str,
) -> (String, String) {
    let (registry, sync1, bound, sync2) = (2u32, 3u32, 4u32, 5u32);
    let mut out = Vec::new();
    wire::message(
        wire::DISPLAY,
        wire::GET_REGISTRY,
        &registry.to_ne_bytes(),
        &mut out,
    );
    wire::message(wire::DISPLAY, wire::SYNC, &sync1.to_ne_bytes(), &mut out);
    let mut interfaces = Vec::new();
    let listed = s
        .write_all(&out)
        .and_then(|()| until_done(s, registry, sync1, |i| interfaces.push(i)));
    interfaces.sort();
    interfaces.dedup();
    let listed = match listed {
        Ok(l) => l,
        Err(e) => {
            let o = outcome(Err(e));
            return (o.clone(), o);
        }
    };
    let joined = interfaces.join(",");
    if listed != "ok" {
        return (joined, format!("not-tried:{listed}"));
    }
    let mut b = Vec::new();
    wire::word(name.parse().unwrap_or(0), &mut b);
    wire::string(interface, &mut b);
    wire::word(version.parse().unwrap_or(1), &mut b);
    wire::word(bound, &mut b);
    out.clear();
    wire::message(registry, wire::BIND, &b, &mut out);
    wire::message(wire::DISPLAY, wire::SYNC, &sync2.to_ne_bytes(), &mut out);
    let bind = s
        .write_all(&out)
        .and_then(|()| until_done(s, registry, sync2, drop))
        .unwrap_or_else(|e| outcome(Err(e)));
    (joined, bind)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(("read", paths)) = args.split_first().map(|(f, rest)| (f.as_str(), rest)) {
        let reads: Vec<String> = paths
            .iter()
            .map(|p| format!("{p}={}", read(Path::new(p))))
            .collect();
        let _ = writeln!(io::stdout(), "probe: read {}", reads.join(" "));
        return ExitCode::SUCCESS;
    }
    if let Some(("connect", paths)) = args.split_first().map(|(f, rest)| (f.as_str(), rest)) {
        let tried: Vec<String> = paths
            .iter()
            .map(|p| {
                format!(
                    "path:{p}={} abstract:{p}={}",
                    connect(Path::new(p)),
                    connect_abstract(p)
                )
            })
            .collect();
        let _ = writeln!(io::stdout(), "probe: connect {}", tried.join(" "));
        return ExitCode::SUCCESS;
    }
    if args.first().map(String::as_str) == Some("pipewire") {
        let [_, remote, sink, source, pulse] = args.as_slice() else {
            let _ = writeln!(
                io::stderr(),
                "probe: usage: pipewire REMOTE SINK SOURCE PULSE"
            );
            return ExitCode::from(2);
        };
        let _ = writeln!(
            io::stdout(),
            "probe: pipewire {} pulse={}",
            pipewire::probe(remote, sink, source),
            connect(Path::new(pulse))
        );
        return ExitCode::SUCCESS;
    }
    if args.first().map(String::as_str) == Some("wayland") {
        let [_, socket, name, interface, version] = args.as_slice() else {
            let _ = writeln!(
                io::stderr(),
                "probe: usage: wayland SOCKET NAME INTERFACE VERSION"
            );
            return ExitCode::from(2);
        };
        let _ = writeln!(
            io::stdout(),
            "probe: {}",
            wayland(socket, name, interface, version)
        );
        return ExitCode::SUCCESS;
    }
    let [
        home_file,
        home_new,
        outside,
        own,
        port,
        socket,
        other_socket,
        fontconf,
        fontconf_sibling,
        sysfs,
        sys_other,
        resolv,
    ] = args.as_slice()
    else {
        let _ = writeln!(
            io::stderr(),
            "probe: usage: HOME_FILE HOME_NEW OUTSIDE OWN_FILE PORT SOCKET OTHER_SOCKET FONTCONF FONTCONF_SIBLING SYSFS SYS_OTHER RESOLV"
        );
        return ExitCode::from(2);
    };
    let p = Path::new;
    let checks = [
        ("home-read", read(p(home_file))),
        ("home-create", create(p(home_new))),
        ("outside-write", write(p(outside))),
        ("own-write", write(p(own))),
        ("own-read", read(p(own))),
        ("net-connect", net(port)),
        (
            "socket-inet",
            open_socket(AddressFamily::INET, SocketType::STREAM),
        ),
        (
            "socket-inet6",
            open_socket(AddressFamily::INET6, SocketType::DGRAM),
        ),
        (
            "socket-unix",
            open_socket(AddressFamily::UNIX, SocketType::STREAM),
        ),
        ("socket", connect(p(socket))),
        ("socket-other", connect(p(other_socket))),
        ("fontconf", read(p(fontconf))),
        ("fontconf-sibling", read(p(fontconf_sibling))),
        ("drm-sysfs", read(p(sysfs))),
        ("sys-other", read(p(sys_other))),
        ("resolv", nameserver(p(resolv))),
        // HOME else getpwuid_r, the order p11-kit expands `~` in (common/path.c expand_homedir)
        (
            "home-lookup",
            std::env::home_dir()
                .map_or_else(|| "none".to_owned(), |h| h.to_string_lossy().into_owned()),
        ),
    ];
    let mut line: Vec<String> = checks.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut names: Vec<String> = std::env::vars_os()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    names.sort();
    line.push(format!("env={}", names.join(",")));
    let _ = writeln!(io::stdout(), "probe: {}", line.join(" "));
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compositor that refuses a bind as libwayland does: wl_display.error, then hang-up. A write after the one carrying the bind fails with EPIPE, as on a closed socket.
    #[derive(Default)]
    struct RefusingPeer {
        reply: Vec<u8>,
        closed: bool,
    }

    impl Write for RefusingPeer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.closed {
                return Err(io::Error::from_raw_os_error(32));
            }
            let mut at = 0;
            while let (Some(object), Some(second)) =
                (wire::read_word(buf, at), wire::read_word(buf, at + 4))
            {
                let (opcode, body) = ((second & 0xffff) as u16, wire::read_word(buf, at + 8));
                match (object, opcode) {
                    // the listing's sync (callback 3): one global, then its done
                    (wire::DISPLAY, wire::SYNC) if body == Some(3) => {
                        let mut g = Vec::new();
                        wire::word(1, &mut g);
                        wire::string("wl_compositor", &mut g);
                        wire::word(6, &mut g);
                        wire::message(2, wire::GLOBAL, &g, &mut self.reply);
                        wire::message(3, wire::DONE, &0u32.to_ne_bytes(), &mut self.reply);
                    }
                    // the bind: invalid_object (0) on wl_display, then the hang-up
                    (2, wire::BIND) => {
                        let mut e = Vec::new();
                        wire::word(wire::DISPLAY, &mut e);
                        wire::word(0, &mut e);
                        wire::string("invalid global", &mut e);
                        wire::message(wire::DISPLAY, wire::ERROR, &e, &mut self.reply);
                        self.closed = true;
                    }
                    _ => {}
                }
                at += (second >> 16) as usize;
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl io::Read for RefusingPeer {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.reply.len());
            buf[..n].copy_from_slice(&self.reply[..n]);
            self.reply.drain(..n);
            Ok(n)
        }
    }

    /// The hang-up after a refused bind reads as the refusal, never as an I/O error that also loses the listing (gate sandbox, wayland row: `interfaces=err:32`).
    #[test]
    fn refused_bind_reads_as_protocol_error_with_the_listing_kept() {
        let mut peer = RefusingPeer::default();
        let (interfaces, bind) = wayland_session(&mut peer, "9", "zwlr_screencopy_manager_v1", "3");
        assert_eq!(interfaces, "wl_compositor");
        assert_eq!(bind, "err:protocol:0");
    }
}
