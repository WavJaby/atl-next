// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-process PipeWire security contexts (`PipeWire:Interface:SecurityContext`, pipewire >= 1.0: the mechanism Flatpak and `pw-container` use) and atld as the permission manager of the clients arriving through them.
//! atld makes one listening socket per app process and hands it to PipeWire with `pipewire.sec.engine` / `.app-id` / `.instance-id` + `pipewire.access`; PipeWire copies those onto every client connecting through it,
//! and a client can neither set nor change them (pipewire impl-client.c `check_client_property_update`). The sandbox shows only that socket.
//! Tiers, chosen by probing (`Manager::start`): no SecurityContext global -> `Unavailable`. Else a probe client connects through a context with an access value the session manager has no rule for, then a
//! `restricted` control client; once the control client is served (proof the session manager handled the probe client: [`PROBE_LIMIT`]) atld reads both clients' default permissions ([`ProbeResult::tier`]):
//! probe empty -> `Enforced` (the session manager grants nothing, so atld's per-object grants are the whole truth); else control R without W and M -> `WriteRestricted`: contexts carry
//! `pipewire.access=restricted`, which stock WirePlumber maps to read+execute on every object (no write, no metadata), and atld grants nothing itself -- visibility and capture stay open there;
//! else (control granted W or M -- wireplumber 0.5.15 gives `restricted` full access --, no R, or unproven) -> `Unavailable`: no context restricts anything provable, so none is claimed.
//! An unknown access value on such a host is never used for apps: it means full access on wireplumber 0.5.19 (measured W 40, M 98).
//! Grants (Enforced): core RX, own client RWX, `client-node` factory RX, every Audio/Sink node + its ports R (a link needs the stream owner's R on the other node: impl-link.c `check_owner_permissions`),
//! own nodes + ports RWX, links with an own node at either end R (the PCM output checks its stream reached a sink: atl-platform-ui-linux audio.rs), Audio/Source nodes + ports R only with RECORD_AUDIO,
//! Video/Source + ports R only with CAMERA; everything else 0. Revocation sets ports too: link teardown listens on port globals.
//! A context ends when its [`AppContext`] drops: the close pipe's write end closes, PipeWire stops accepting on the listener (existing connections stay); the socket file goes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CString, c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use pipewire as pw;
use pw::client::Client;
use pw::permissions::{Permission, PermissionFlags as P};
use pw::types::ObjectType;

/// The sandbox engine name every context carries (same as the Wayland contexts: `wayland_context::SANDBOX_ENGINE`).
pub const SANDBOX_ENGINE: &str = "atl";
/// The interface the probe looks for (pipewire extensions/security-context.h `PW_TYPE_INTERFACE_SecurityContext`).
pub const SECURITY_CONTEXT_INTERFACE: &str = "PipeWire:Interface:SecurityContext";
/// The access value of Enforced-tier contexts and of the tier probe: no stock session-manager rule names it.
const ACCESS_ATL: &str = "atl";
/// WirePlumber's read+execute value (0.5.8 access-default.lua, 0.5.19 find-default-access.lua): the WriteRestricted tier.
const ACCESS_RESTRICTED: &str = "restricted";
/// The control context's instance id: a `restricted` client, connected after the probe client is registered; the session manager always serves it, and its default is the WriteRestricted tier's evidence.
const CONTROL_INSTANCE: &str = "probe-control";
/// Startup budget for the tier probe, not a correctness bound. The verdict waits on an event, never a sleep: the control client's core sync completes only once the session manager granted it
/// (a client without core R is busy: impl-client.c `update_busy`), and WirePlumber handles clients strictly in order (event-dispatcher.c `event_cmp_func`: equal priority -> push seq; an async hook
/// holds the queue; 0.5.8 + 0.5.19), so by then the probe client, registered first, has its final permissions. Past the budget the verdict is unproven -> Unavailable, the defaults logged `unproven`:
/// never a restricting tier, because neither value's grant is known -- an unknown access value means full access on wireplumber 0.5.19 (W 40, M 98 measured), `restricted` full access on 0.5.15.
/// 3 s: a session manager at login may still be starting; measured `probe_ms` is printed with the tier.
const PROBE_LIMIT: Duration = Duration::from_secs(3);

/// The tier the probe chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// the session manager grants context clients nothing: atld's allow-list is the whole truth
    Enforced,
    /// the session manager grants context clients read to everything: contexts use `pipewire.access=restricted` (no write, no metadata); capture is not restricted
    WriteRestricted,
}

impl Tier {
    /// The log word: `enforced` / `write-restricted`.
    pub fn name(self) -> &'static str {
        match self {
            Tier::Enforced => "enforced",
            Tier::WriteRestricted => "write-restricted",
        }
    }
}

/// The tier probe's evidence: the default permission bits of the probe client (unknown access value) and of the control client (`restricted`, the value WriteRestricted apps get) once the session
/// manager provably handled them (None: not proven within [`PROBE_LIMIT`]), and how long that took.
#[derive(Clone, Copy, Debug)]
pub struct ProbeResult {
    pub probe_default: Option<u32>,
    pub control_default: Option<u32>,
    pub waited: Duration,
}

impl ProbeResult {
    /// The tier this evidence proves, None = none (`Unavailable`). Each tier is claimed only for what apps of that tier get: Enforced apps use the probe's access value, so a proven empty probe
    /// default; WriteRestricted apps use `restricted`, so a proven control default with R and without W and M (the tier's definition: read to everything, no write, no metadata). Anything else --
    /// unproven, or `restricted` granting W/M (wireplumber 0.5.15: full access) -- restricts nothing provable.
    pub fn tier(&self) -> Option<Tier> {
        match (self.probe_default, self.control_default) {
            (Some(0), _) => Some(Tier::Enforced),
            (_, Some(c)) if c & R != 0 && c & (P::W.bits() | P::M.bits()) == 0 => {
                Some(Tier::WriteRestricted)
            }
            _ => None,
        }
    }

    /// What the probe observed, for the tier log lines: `probe_default=<octal|unproven> control_default=<octal|unproven> probe_ms=<ms>`.
    pub fn observed(&self) -> String {
        let bits = |d: Option<u32>| d.map_or("unproven".into(), |d| format!("{d:#o}"));
        format!(
            "probe_default={} control_default={} probe_ms={:.1}",
            bits(self.probe_default),
            bits(self.control_default),
            self.waited.as_secs_f64() * 1e3
        )
    }
}

/// What the probe found.
pub enum Probe {
    Available(Manager),
    /// why apps get no context: no SecurityContext global, or atld could not ask PipeWire
    Unavailable(String),
}

/// Android permission state the grants follow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub record_audio: bool,
    pub camera: bool,
}

enum Cmd {
    Create {
        app_id: Option<String>,
        instance: String,
        path: PathBuf,
        grants: Grants,
        reply: mpsc::Sender<io::Result<OwnedFd>>,
    },
    Release {
        instance: String,
    },
}

/// atld's connection to PipeWire, on its own thread (pipewire-rs objects are thread-bound); one per run.
/// Grants are fixed at [`Manager::create`] (the process's runtime permissions at spawn): ATL has no revoke path, and a runtime grant to a running process takes effect at its next start.
pub struct Manager {
    tx: pw::channel::Sender<Cmd>,
    tier: Tier,
    probe: ProbeResult,
    dir: PathBuf,
    seq: std::sync::atomic::AtomicU64,
}

impl Manager {
    /// Connects to the session's PipeWire (`remote`: the socket apps would get), looks for the SecurityContext global and runs the tier probe.
    pub fn start(remote: &Path) -> Probe {
        let Some(dir) = remote.parent().map(|d| d.join("atl")) else {
            return Probe::Unavailable("PipeWire socket has no parent dir".into());
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Probe::Unavailable(format!("{}: {e}", dir.display()));
        }
        let (tx, rx) = pw::channel::channel::<Cmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(Tier, ProbeResult), String>>();
        let remote = remote.to_owned();
        let probe_path = dir.join(format!("pipewire-{}.probe", std::process::id()));
        let control_path = dir.join(format!("pipewire-{}.control", std::process::id()));
        let spawned = std::thread::Builder::new()
            .name("atl-pw-sec".into())
            .spawn(move || {
                if let Err(e) = run(&remote, [probe_path, control_path], rx, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
            });
        if let Err(e) = spawned {
            return Probe::Unavailable(format!("thread: {e}"));
        }
        match ready_rx.recv() {
            Ok(Ok((tier, probe))) => Probe::Available(Self {
                tx,
                tier,
                probe,
                dir,
                seq: Default::default(),
            }),
            Ok(Err(e)) => Probe::Unavailable(e),
            Err(_) => Probe::Unavailable("PipeWire thread ended".into()),
        }
    }

    pub fn tier(&self) -> Tier {
        self.tier
    }

    /// The tier probe's evidence ([`ProbeResult`]).
    pub fn probe(&self) -> ProbeResult {
        self.probe
    }

    /// The dir every context socket is made in: a sandbox that shows a later context must see this dir.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A new context for one app process: `app_id` (None: a process of no package), instance id `<atld pid>.<n>`. Returns once PipeWire has taken the listener (a core sync after create).
    pub fn create(&self, app_id: Option<&str>, grants: Grants) -> io::Result<AppContext> {
        let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let instance = format!("{}.{n}", std::process::id());
        let path = self.dir.join(format!("pipewire-{instance}"));
        let (reply, got) = mpsc::channel();
        self.tx
            .send(Cmd::Create {
                app_id: app_id.map(str::to_owned),
                instance: instance.clone(),
                path: path.clone(),
                grants,
                reply,
            })
            .map_err(|_| io::Error::other("PipeWire thread ended"))?;
        let close = got
            .recv()
            .map_err(|_| io::Error::other("PipeWire thread ended"))??;
        Ok(AppContext {
            path,
            instance,
            _close: close,
            tx: self.tx.clone(),
        })
    }
}

/// One app process's context: its socket, served by PipeWire until this drops.
pub struct AppContext {
    path: PathBuf,
    instance: String,
    /// the close pipe's write end: dropping it hangs up PipeWire's close_fd
    _close: OwnedFd,
    tx: pw::channel::Sender<Cmd>,
}

impl AppContext {
    /// The listening socket the app's sandbox shows at the PipeWire socket's path.
    pub fn socket(&self) -> &Path {
        &self.path
    }
}

impl Drop for AppContext {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Release {
            instance: std::mem::take(&mut self.instance),
        });
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Clone, Debug)]
enum Kind {
    Client,
    Node { class: String, owner: Option<u32> },
    Port { node: u32 },
    Link { output: u32, input: u32 },
    Factory { name: String },
    Other,
}

/// A client atld watches: every client but atld's own; `instance` once its info names one of atld's contexts (`pipewire.sec.instance-id`, set by atld, unchangeable by the client).
struct Managed {
    instance: Option<String>,
    proxy: Client,
    applied: HashMap<u32, u32>,
    _listener: pw::client::ClientListener,
}

/// A watched client's info arrived: one of atld's contexts -> it is the probe client, or an app client whose grants start now (Enforced only).
fn on_client_info(st: &Rc<RefCell<State>>, id: u32, instance: Option<&str>) {
    let mut s = st.borrow_mut();
    let Some(inst) = instance else { return };
    if s.clients.get(&id).is_none_or(|m| m.instance.is_some()) {
        return;
    }
    if inst == PROBE_INSTANCE && s.tier.is_none() {
        s.probe_client = Some(id);
    } else if inst == CONTROL_INSTANCE && s.tier.is_none() {
        s.control_client = Some(id);
    } else if !s.apps.contains_key(inst) {
        return;
    }
    if let Some(m) = s.clients.get_mut(&id) {
        m.instance = Some(inst.to_owned());
    }
    if s.tier == Some(Tier::Enforced) {
        regrant(&mut s, id);
    }
}

/// The tier probe context's instance id.
const PROBE_INSTANCE: &str = "probe";

#[derive(Default)]
struct State {
    globals: HashMap<u32, Kind>,
    apps: HashMap<String, Grants>,
    clients: HashMap<u32, Managed>,
    tier: Option<Tier>,
    probe_client: Option<u32>,
    probe_default: Option<u32>,
    control_client: Option<u32>,
    control_default: Option<u32>,
    /// links [`refused_link`] destroyed this run
    links_refused: u64,
}

const R: u32 = P::R.bits();
const RX: u32 = P::R.bits() | P::X.bits();
const RWX: u32 = P::R.bits() | P::W.bits() | P::X.bits();

/// The allow-list: what client `me` of an app with `g` may do with global `id` (module doc).
fn wanted(globals: &HashMap<u32, Kind>, me: u32, g: Grants, id: u32) -> u32 {
    let node_perm = |class: &str, owner: Option<u32>| -> u32 {
        if owner == Some(me) {
            RWX
        } else if class.starts_with("Audio/Sink")
            || (g.record_audio && class.starts_with("Audio/Source"))
            || (g.camera && class == "Video/Source")
        {
            R
        } else {
            0
        }
    };
    match globals.get(&id) {
        _ if id == 0 => RX,
        Some(Kind::Client) if id == me => RWX,
        Some(Kind::Factory { name }) if name == "client-node" => RX,
        Some(Kind::Node { class, owner }) => node_perm(class, *owner),
        Some(Kind::Port { node }) => match globals.get(node) {
            Some(Kind::Node { class, owner }) => node_perm(class, *owner),
            _ => 0,
        },
        Some(Kind::Link { output, input }) => {
            let own = |n: &u32| matches!(globals.get(n), Some(Kind::Node { owner: Some(o), .. }) if *o == me);
            if own(output) || own(input) { R } else { 0 }
        }
        _ => 0,
    }
}

/// A link the Enforced tier destroys: it feeds a node an app client owns from a node that app was not granted as a source. PipeWire checks links per node only (impl-link.c `check_permission`), so the R a stream
/// needs on its sink also lets a capture stream be linked from that sink's monitor ports (measured: a target-less pw-record through a context with sources=0 captured the WSL sink's monitor) -- Android lets no
/// app record other apps' output (CAPTURE_AUDIO_OUTPUT is a system permission). Window: the link exists from its creation until atld's destroy, one registry round trip; counted in `links_refused`.
fn refused_link(st: &State, output: u32, input: u32) -> bool {
    refused_link_of(
        &st.globals,
        |c| {
            st.clients
                .get(&c)
                .and_then(|m| m.instance.as_ref())
                .and_then(|i| st.apps.get(i))
                .copied()
        },
        output,
        input,
    )
}

/// [`refused_link`] over the globals and `grants_of(client)` (None: not an app client of a live context).
fn refused_link_of(
    globals: &HashMap<u32, Kind>,
    grants_of: impl Fn(u32) -> Option<Grants>,
    output: u32,
    input: u32,
) -> bool {
    let owner = |n: u32| match globals.get(&n) {
        Some(Kind::Node { owner, .. }) => *owner,
        _ => None,
    };
    let me = owner(input);
    let Some(g) = me.and_then(&grants_of) else {
        return false;
    };
    let granted = match globals.get(&output) {
        Some(Kind::Node { owner, .. }) if *owner == me => true,
        Some(Kind::Node { class, .. }) => {
            (g.record_audio && class.starts_with("Audio/Source"))
                || (g.camera && class == "Video/Source")
        }
        _ => false,
    };
    !granted
}

/// Sends the difference between what `client` has and what the allow-list says; core last, so a fresh client leaves its busy state with every other grant in place.
fn regrant(st: &mut State, client: u32) {
    let State {
        globals,
        apps,
        clients,
        ..
    } = st;
    let Some(m) = clients.get_mut(&client) else {
        return;
    };
    let Some(g) = m.instance.as_ref().and_then(|i| apps.get(i)).copied() else {
        return;
    };
    let mut ids: Vec<u32> = globals
        .keys()
        .copied()
        .chain(m.applied.keys().copied())
        .collect();
    ids.sort_unstable_by_key(|&id| (id == 0, id));
    ids.dedup();
    let mut out = Vec::new();
    for id in ids {
        let want = if globals.contains_key(&id) || id == 0 {
            wanted(globals, client, g, id)
        } else {
            0
        };
        if m.applied.get(&id).copied().unwrap_or(0) != want {
            out.push(Permission::new(id, P::from_bits_truncate(want)));
            if globals.contains_key(&id) || id == 0 {
                m.applied.insert(id, want);
            } else {
                m.applied.remove(&id);
            }
        }
    }
    if !out.is_empty() {
        m.proxy.update_permissions(&out);
    }
}

fn kind_of(g: &pw::registry::GlobalObject<&pw::spa::utils::dict::DictRef>) -> Kind {
    let prop = |k: &str| g.props.and_then(|p| p.get(k)).map(str::to_owned);
    match &g.type_ {
        ObjectType::Client => Kind::Client,
        ObjectType::Node => Kind::Node {
            class: prop("media.class").unwrap_or_default(),
            owner: prop("client.id").and_then(|s| s.parse().ok()),
        },
        ObjectType::Port => match prop("node.id").and_then(|s| s.parse().ok()) {
            Some(node) => Kind::Port { node },
            None => Kind::Other,
        },
        ObjectType::Link => {
            let node = |k: &str| prop(k).and_then(|s| s.parse().ok());
            match (node("link.output.node"), node("link.input.node")) {
                (Some(output), Some(input)) => Kind::Link { output, input },
                _ => Kind::Other,
            }
        }
        ObjectType::Factory => Kind::Factory {
            name: prop("factory.name").unwrap_or_default(),
        },
        _ => Kind::Other,
    }
}

/// The SecurityContext extension's method table, generated from the installed header (build.rs; same header in pipewire 1.4.2 and 1.6.11): the struct is the header's, so a reordered table changes
/// the binding, and a changed `create` prototype fails the call below to compile. The asserts pin what this module was written against: `create` is method 1 of methods version 0.
#[allow(non_camel_case_types, non_upper_case_globals, dead_code, unsafe_code)]
mod sys {
    include!(concat!(env!("OUT_DIR"), "/security_context.rs"));
}
const _: () = assert!(sys::PW_SECURITY_CONTEXT_METHOD_CREATE == 1);
const _: () = assert!(sys::PW_VERSION_SECURITY_CONTEXT_METHODS == 0);

/// Binds the SecurityContext global `id` and sends one `create` with `listen` / `close` and `props`; the proxy is destroyed after the request is queued (the request is in the stream already).
#[allow(unsafe_code)]
fn security_context_create(
    registry: &pw::registry::RegistryRc,
    id: u32,
    version: u32,
    listen: c_int,
    close: c_int,
    props: &pw::properties::PropertiesBox,
) -> io::Result<()> {
    let ty = CString::new(SECURITY_CONTEXT_INTERFACE).map_err(io::Error::other)?;
    // SAFETY: registry is a live pw_registry proxy owned by this thread; pw_registry_methods.bind is the C API's own method table (pipewire-sys binding); ty outlives the call.
    let proxy: *mut c_void = unsafe {
        pw::spa::spa_interface_call_method!(
            registry.as_raw_ptr(),
            pw::sys::pw_registry_methods,
            bind,
            id,
            ty.as_ptr(),
            version,
            0usize
        )
    };
    if proxy.is_null() {
        return Err(io::Error::other("bind SecurityContext failed"));
    }
    // SAFETY: proxy is the pw_proxy bind returned for a SecurityContext global, whose first member is its spa_interface; pw_proxy_get_type names the interface its marshal serves (checked below);
    // the method table layout is the header's (build.rs static asserts); props' dict and the fds stay valid for the call, which marshals them into the outgoing message.
    let res = unsafe {
        let mut v = 0u32;
        let t = pw::sys::pw_proxy_get_type(proxy.cast(), &mut v);
        let iface: *mut pw::spa::sys::spa_interface = proxy.cast();
        let funcs: *const sys::pw_security_context_methods = (*iface).cb.funcs.cast();
        let r = if t.is_null() || std::ffi::CStr::from_ptr(t) != ty.as_c_str() || funcs.is_null() {
            -libc_enosys()
        } else {
            match (*funcs).create {
                Some(f) => f((*iface).cb.data, listen, close, props.dict().as_raw_ptr()),
                None => -libc_enosys(),
            }
        };
        pw::sys::pw_proxy_destroy(proxy.cast());
        r
    };
    if res < 0 {
        Err(io::Error::from_raw_os_error(-res))
    } else {
        Ok(())
    }
}

fn libc_enosys() -> c_int {
    rustix::io::Errno::NOSYS.raw_os_error()
}

/// One context: listener at `path` + close pipe, registered with PipeWire; returns the close pipe's write end and our copies of listen_fd / close_fd, which the caller drops after a core sync
/// (the message carrying them is flushed by then; PipeWire holds its own copies).
fn make_context(
    registry: &pw::registry::RegistryRc,
    sc: (u32, u32),
    path: &Path,
    props: &pw::properties::PropertiesBox,
) -> io::Result<(OwnedFd, (UnixListener, OwnedFd))> {
    // a stale file of an earlier atld with the same pid (crash) would make bind fail
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    let (close_r, close_w) = std::io::pipe()?;
    let (close_r, close_w) = (OwnedFd::from(close_r), OwnedFd::from(close_w));
    if let Err(e) = security_context_create(
        registry,
        sc.0,
        sc.1,
        listener.as_raw_fd(),
        close_r.as_raw_fd(),
        props,
    ) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok((close_w, (listener, close_r)))
}

fn context_props(
    engine_app: Option<&str>,
    instance: &str,
    access: &str,
) -> pw::properties::PropertiesBox {
    let mut p = pw::properties::PropertiesBox::new();
    p.insert("pipewire.sec.engine", SANDBOX_ENGINE);
    if let Some(a) = engine_app {
        p.insert("pipewire.sec.app-id", a);
    }
    p.insert("pipewire.sec.instance-id", instance);
    p.insert("pipewire.access", access);
    p
}

fn run(
    remote: &Path,
    [probe_path, control_path]: [PathBuf; 2],
    rx: pw::channel::Receiver<Cmd>,
    ready: &mpsc::Sender<Result<(Tier, ProbeResult), String>>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("main loop: {e}"))?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("context: {e}"))?;
    let mut cp = pw::properties::PropertiesBox::new();
    cp.insert("remote.name", remote.to_string_lossy().as_ref());
    cp.insert("application.name", "atld");
    let core = context
        .connect_rc(Some(cp))
        .map_err(|e| format!("connect {}: {e}", remote.display()))?;
    let registry = core
        .get_registry_rc()
        .map_err(|e| format!("registry: {e}"))?;
    let st = Rc::new(RefCell::new(State::default()));
    let sc: Rc<RefCell<Option<(u32, u32)>>> = Rc::default();

    let _reg_listener = registry
        .add_listener_local()
        .global({
            let (st, sc, registry) = (st.clone(), sc.clone(), registry.clone());
            move |g| {
                if let ObjectType::Other(t) = &g.type_
                    && t == SECURITY_CONTEXT_INTERFACE
                {
                    *sc.borrow_mut() = Some((g.id, g.version));
                }
                let kind = kind_of(g);
                let mut s = st.borrow_mut();
                s.globals.insert(g.id, kind.clone());
                if s.tier == Some(Tier::Enforced)
                    && let Kind::Link { output, input } = kind
                    && refused_link(&s, output, input)
                {
                    s.links_refused += 1;
                    tracing::info!(link = g.id, refused = s.links_refused, "pipewire: link into an app's input from a node it was not granted destroyed");
                    registry.destroy_global(g.id);
                }
                // a client global carries only access / app name (impl-client.c `global_keys`): its sec props come with the bound proxy's info
                if matches!(kind, Kind::Client)
                    && g.props.and_then(|p| p.get("application.name")) != Some("atld")
                    && let Ok(proxy) = registry.bind::<Client, _>(g)
                {
                    let id = g.id;
                    let listener = proxy
                        .add_listener_local()
                        .info({
                            let st = st.clone();
                            move |info| {
                                on_client_info(
                                    &st,
                                    id,
                                    info.props().and_then(|p| p.get("pipewire.sec.instance-id")),
                                )
                            }
                        })
                        .permissions({
                            let st = st.clone();
                            move |index, perms| {
                                let mut s = st.borrow_mut();
                                if index == 0
                                    && let Some(d) = perms.first()
                                {
                                    let bits = Some(d.permission_flags().bits());
                                    if s.probe_client == Some(id) {
                                        s.probe_default = bits;
                                    } else if s.control_client == Some(id) {
                                        s.control_default = bits;
                                    }
                                }
                            }
                        })
                        .register();
                    s.clients.insert(
                        id,
                        Managed {
                            instance: None,
                            proxy,
                            applied: HashMap::new(),
                            _listener: listener,
                        },
                    );
                }
                if s.tier == Some(Tier::Enforced) {
                    let ids: Vec<u32> = s.clients.keys().copied().collect();
                    for c in ids {
                        regrant(&mut s, c);
                    }
                }
            }
        })
        .global_remove({
            let st = st.clone();
            move |id| {
                let mut s = st.borrow_mut();
                s.globals.remove(&id);
                s.clients.remove(&id);
                for m in s.clients.values_mut() {
                    m.applied.remove(&id);
                }
                if s.tier == Some(Tier::Enforced) {
                    let ids: Vec<u32> = s.clients.keys().copied().collect();
                    for c in ids {
                        regrant(&mut s, c);
                    }
                }
            }
        })
        .register();

    // initial registry contents
    sync(&mainloop, &core).map_err(|e| format!("sync: {e}"))?;
    let Some(sc_id) = *sc.borrow() else {
        return Err(format!("PipeWire offers no {SECURITY_CONTEXT_INTERFACE}"));
    };

    // tier probe (PROBE_LIMIT): a client through a context with an access value no stock rule names, then a `restricted` control client the session manager always grants
    let mut contexts = Vec::new();
    for (path, instance, access) in [
        (&probe_path, PROBE_INSTANCE, ACCESS_ATL),
        (&control_path, CONTROL_INSTANCE, ACCESS_RESTRICTED),
    ] {
        let (close, ours) = make_context(
            &registry,
            sc_id,
            path,
            &context_props(None, instance, access),
        )
        .map_err(|e| format!("probe context: {e}"))?;
        contexts.push((close, ours));
    }
    sync(&mainloop, &core).map_err(|e| format!("sync: {e}"))?;
    let connect = |path: &Path, name: &str| {
        let mut p = pw::properties::PropertiesBox::new();
        p.insert("remote.name", path.to_string_lossy().as_ref());
        p.insert("application.name", name);
        context
            .connect_rc(Some(p))
            .map_err(|e| format!("probe connect: {e}"))
    };
    let start = std::time::Instant::now();
    let deadline = start + PROBE_LIMIT;
    let wait = |until: &dyn Fn() -> bool| {
        while !until() {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            iterate(&mainloop, left.min(Duration::from_millis(50)));
        }
        true
    };
    let probe_core = connect(&probe_path, "atld-tier-probe")?;
    // the session manager handles clients in registration order: the control client connects only once the probe client is registered (atld saw its global + info)
    let registered = wait(&|| st.borrow().probe_client.is_some());
    let mut control = None;
    let handled = registered && {
        let core = connect(&control_path, "atld-tier-control")?;
        let done = Rc::new(std::cell::Cell::new(false));
        let seq = core.sync(0).map_err(|e| format!("probe sync: {e}"))?;
        let listener = core
            .add_listener_local()
            .done({
                let done = done.clone();
                move |id, s| {
                    if id == pw::core::PW_ID_CORE && s == seq {
                        done.set(true);
                    }
                }
            })
            .register();
        control = Some((core, listener));
        wait(&|| done.get())
    };
    // the control client's own sync done = the session manager served it; atld reads its default once atld's registry knows it (its info names the control instance)
    let (probe_default, control_default) = if handled {
        wait(&|| st.borrow().control_client.is_some());
        {
            let s = st.borrow();
            for c in [s.probe_client, s.control_client].into_iter().flatten() {
                if let Some(m) = s.clients.get(&c) {
                    m.proxy.get_permissions(0, 1);
                }
            }
        }
        sync(&mainloop, &core).map_err(|e| format!("sync: {e}"))?;
        let s = st.borrow();
        (s.probe_default, s.control_default)
    } else {
        (None, None)
    };
    let probe = ProbeResult {
        probe_default,
        control_default,
        waited: start.elapsed(),
    };
    drop(control);
    drop(probe_core);
    drop(contexts);
    let _ = std::fs::remove_file(&probe_path);
    let _ = std::fs::remove_file(&control_path);
    let Some(tier) = probe.tier() else {
        return Err(format!(
            "tier probe proved no restriction: {} (unknown access not empty, restricted not read-only without write/metadata)",
            probe.observed()
        ));
    };
    {
        let mut s = st.borrow_mut();
        s.tier = Some(tier);
        for c in [s.probe_client.take(), s.control_client.take()]
            .into_iter()
            .flatten()
        {
            s.clients.remove(&c);
        }
    }
    let _ = ready.send(Ok((tier, probe)));

    let access = if tier == Tier::Enforced {
        ACCESS_ATL
    } else {
        ACCESS_RESTRICTED
    };
    // creates answered at their core sync's `done` (no nested loop iteration inside a loop callback)
    type Pending = (
        mpsc::Sender<io::Result<OwnedFd>>,
        OwnedFd,
        (UnixListener, OwnedFd),
    );
    let pending: Rc<RefCell<HashMap<i32, Pending>>> = Rc::default();
    let _done = core
        .add_listener_local()
        .done({
            let pending = pending.clone();
            move |id, seq| {
                if id == pw::core::PW_ID_CORE
                    && let Some((reply, close, ours)) = pending.borrow_mut().remove(&seq.seq())
                {
                    drop(ours);
                    let _ = reply.send(Ok(close));
                }
            }
        })
        .register();
    let _rx = rx.attach(mainloop.loop_(), {
        let (st, registry, core) = (st.clone(), registry.clone(), core.clone());
        move |cmd| match cmd {
            Cmd::Create {
                app_id,
                instance,
                path,
                grants,
                reply,
            } => {
                st.borrow_mut().apps.insert(instance.clone(), grants);
                match make_context(
                    &registry,
                    sc_id,
                    &path,
                    &context_props(app_id.as_deref(), &instance, access),
                ) {
                    Ok((close, ours)) => match core.sync(0) {
                        Ok(seq) => {
                            pending.borrow_mut().insert(seq.seq(), (reply, close, ours));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(io::Error::other(e)));
                        }
                    },
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Cmd::Release { instance } => {
                let mut s = st.borrow_mut();
                s.apps.remove(&instance);
                s.clients
                    .retain(|_, m| m.instance.as_deref() != Some(instance.as_str()));
            }
        }
    });
    mainloop.run();
    Ok(())
}

/// Runs the loop until PipeWire answered a core sync: every request sent before it is processed.
fn sync(mainloop: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> Result<(), pw::Error> {
    let done = Rc::new(std::cell::Cell::new(false));
    let pending = core.sync(0)?;
    let _l = core
        .add_listener_local()
        .done({
            let done = done.clone();
            move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    done.set(true);
                }
            }
        })
        .register();
    while !done.get() {
        iterate(mainloop, Duration::from_millis(50));
    }
    Ok(())
}

fn iterate(mainloop: &pw::main_loop::MainLoopRc, d: Duration) {
    mainloop.loop_().iterate(pw::loop_::Timeout::Finite(d));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// By hand on a test desktop whose sinks a run must not touch (`<test binary> --ignored --nocapture host_tier`, atl-sandbox-probe copied beside the test binary): the tier this host's session
    /// manager yields, then what one app context's client sees (atl-sandbox-probe `pipewire` with SINK `-`: no playback; SOURCE `-`: a default-source capture attempt, bytes counted and dropped).
    #[test]
    #[ignore = "needs a desktop PipeWire session; run by hand"]
    #[expect(
        clippy::disallowed_types,
        reason = "a by-hand host test: runs the probe binary on the context socket, no sandbox"
    )]
    fn host_tier() {
        use std::io::Write;
        let socket = crate::app_access::pipewire_socket().expect("a PipeWire socket");
        let Probe::Available(m) = Manager::start(&socket) else {
            panic!("no SecurityContext on this host");
        };
        let _ = writeln!(
            io::stdout(),
            "host: pipewire tier={} {}",
            m.tier().name(),
            m.probe().observed()
        );
        let ctx = m
            .create(Some("atl.host.tier"), Grants::default())
            .expect("a context");
        let exe = std::env::current_exe().expect("the test binary's path");
        let probe = exe.with_file_name("atl-sandbox-probe");
        let status = std::process::Command::new(&probe)
            .arg("pipewire")
            .arg(ctx.socket())
            .args(["-", "-", "/nonexistent-pulse"])
            .status()
            .expect("running atl-sandbox-probe beside the test binary");
        assert!(status.success());
    }

    /// The decision table, one row per observed (probe, control) combination; each expected tier follows from the tier definitions in [`ProbeResult::tier`], not from the code.
    /// Grant values: PW_PERM_ALL = RWXM (pipewire permission.h); RX = stock `restricted` (wireplumber 0.4.17-0.5.14, 0.5.16+); unknown access value: nothing on 0.4.x-0.5.14, ALL on 0.5.15+.
    #[test]
    fn tier_only_for_a_proven_restriction() {
        let all = RWX | P::M.bits();
        let r = |probe, control| {
            ProbeResult {
                probe_default: probe,
                control_default: control,
                waited: Duration::ZERO,
            }
            .tier()
        };
        // wireplumber 0.5.0-0.5.14 (probe nothing, restricted RX), or any version with the ATL fragment: apps' access value gets nothing
        assert_eq!(r(Some(0), Some(RX)), Some(Tier::Enforced));
        // 0.5.15 with the fragment: Enforced apps never use `restricted`, so its ALL does not matter
        assert_eq!(r(Some(0), Some(all)), Some(Tier::Enforced));
        // 0.5.16+ without the fragment: unknown ALL, restricted RX -> apps use restricted: no write, no metadata
        assert_eq!(r(Some(all), Some(RX)), Some(Tier::WriteRestricted));
        // R without X still has no write or metadata
        assert_eq!(r(Some(all), Some(R)), Some(Tier::WriteRestricted));
        // 0.5.15 without the fragment: restricted ALL (the scoping bug) -> nothing restricts
        assert_eq!(r(Some(all), Some(all)), None);
        // restricted with write but not metadata, or metadata but not write: either breaks the tier's definition
        assert_eq!(r(Some(all), Some(RWX)), None);
        assert_eq!(r(Some(all), Some(RX | P::M.bits())), None);
        // restricted granted nothing: not the tier (read to everything); apps would see no sink
        assert_eq!(r(Some(all), Some(0)), None);
        // the control client served but atld did not see its default in time: unproven
        assert_eq!(r(Some(all), None), None);
        // the session manager never provably handled the probe (PROBE_LIMIT): nothing proven
        assert_eq!(r(None, None), None);
        // probe unproven alone cannot be Enforced; a proven read-only control still proves WriteRestricted
        assert_eq!(r(None, Some(RX)), Some(Tier::WriteRestricted));
    }

    #[test]
    fn allow_list() {
        let me = 40;
        let globals: HashMap<u32, Kind> = [
            (me, Kind::Client),
            (41, Kind::Client),
            (
                2,
                Kind::Factory {
                    name: "client-node".into(),
                },
            ),
            (
                3,
                Kind::Factory {
                    name: "link-factory".into(),
                },
            ),
            (
                10,
                Kind::Node {
                    class: "Audio/Sink".into(),
                    owner: None,
                },
            ),
            (11, Kind::Port { node: 10 }),
            (
                20,
                Kind::Node {
                    class: "Audio/Source".into(),
                    owner: None,
                },
            ),
            (21, Kind::Port { node: 20 }),
            (
                30,
                Kind::Node {
                    class: "Video/Source".into(),
                    owner: None,
                },
            ),
            (
                50,
                Kind::Node {
                    class: "Stream/Output/Audio".into(),
                    owner: Some(me),
                },
            ),
            (
                51,
                Kind::Node {
                    class: "Stream/Output/Audio".into(),
                    owner: Some(41),
                },
            ),
            (60, Kind::Other),
            (
                70,
                Kind::Link {
                    output: 50,
                    input: 10,
                },
            ),
            (
                71,
                Kind::Link {
                    output: 51,
                    input: 10,
                },
            ),
        ]
        .into_iter()
        .collect();
        let none = Grants::default();
        let mic = Grants {
            record_audio: true,
            camera: false,
        };
        let cam = Grants {
            record_audio: false,
            camera: true,
        };
        let w = |g, id| wanted(&globals, me, g, id);
        // the module doc's allow-list, row by row
        assert_eq!(w(none, 0), RX);
        assert_eq!(w(none, me), RWX);
        assert_eq!(w(none, 41), 0);
        assert_eq!(w(none, 2), RX);
        assert_eq!(w(none, 3), 0);
        assert_eq!((w(none, 10), w(none, 11)), (R, R));
        assert_eq!((w(none, 20), w(none, 21), w(none, 30)), (0, 0, 0));
        assert_eq!((w(mic, 20), w(mic, 21), w(mic, 30)), (R, R, 0));
        assert_eq!((w(cam, 20), w(cam, 30)), (0, R));
        assert_eq!((w(none, 50), w(none, 51), w(none, 60)), (RWX, 0, 0));
        // own stream -> sink visible, another client's stream -> sink not
        assert_eq!((w(none, 70), w(none, 71)), (R, 0));
        // links into the app's own capture node 52: from a sink's monitor never, from a source only with RECORD_AUDIO; playback (own node -> sink) and other clients' links untouched
        let mut globals = globals;
        globals.insert(
            52,
            Kind::Node {
                class: "Stream/Input/Audio".into(),
                owner: Some(me),
            },
        );
        let refused = |g: Grants, output, input| {
            refused_link_of(&globals, |c| (c == me).then_some(g), output, input)
        };
        assert!(refused(mic, 10, 52));
        assert!(refused(none, 20, 52));
        assert!(!refused(mic, 20, 52));
        assert!(refused(mic, 30, 52));
        assert!(!refused(cam, 30, 52));
        assert!(!refused(none, 50, 10));
        assert!(!refused(none, 20, 51));
    }
}
