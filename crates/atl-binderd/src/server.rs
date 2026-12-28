// SPDX-License-Identifier: AGPL-3.0-or-later
//! binderd's socket server: the core state machine behind `atl_binder_wire::proto` connections, one thread, one epoll set (level-triggered) over every connection.
//!
//! Processes are registered over the admin connection (the broker's; in tests the harness): `register` message = tag + whether it may be the context manager, with the process's control connection as its one fd. binderd exits when the admin connection closes.
//! Connection EOF: a thread connection = `BINDER_THREAD_EXIT`; the control connection = process death (`Binderd::process_exit`), its thread connections dropped.
//! Every request binderd refuses at the protocol level is counted (`Fault`), as the core counts its rejections.
//!
//! Every peer is untrusted, so no socket call blocks: fragments are received and sent with `MSG_DONTWAIT`, each connection has its own reassembly buffer (`proto::Assembler`, at most `MAX_MESSAGE`) and output queue (at most `MAX_QUEUED` messages).
//! Each connection is registered once (IN); OUT is armed only while its output queue holds a message (`Server::sync_out`), so an idle connection costs nothing per wait.
//! Per wait round each ready connection first flushes what its socket takes, then reads up to one whole message, which runs through the core synchronously; a connection stopped mid-message or not reading only holds its own buffers.
//! A wait returns at most `WAIT_EVENTS` events and no connection is starved by a flooding one: epoll's ready list is FIFO and requeues each level-triggered connection it returned behind the ones still waiting,
//! so a flood gets one message per turn and a connection beyond the buffer is returned by the next wait.
//! A connection past its output bound is counted (`Fault::Overflow`) and its process dropped, as if it had crashed (`Server::kill`); so is one whose epoll registration the kernel refuses (`Fault::Watch`).

use std::collections::{BTreeMap, VecDeque};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

pub use atl_binder_wire::proto::DOOR;
use atl_binder_wire::proto::{self, Assembler, Reply, Request, VERSION, WriteReadReply};
use atl_binder_wire::uapi::BINDER_CURRENT_PROTOCOL_VERSION;
use rustix::event::epoll::{self, CreateFlags, Event, EventData, EventFlags};
use rustix::io::Errno as SysErrno;
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

use crate::{
    Binderd, Errno, Outcome, PidNs, ProcId, ProcSpec, Read, ReadOut, Tag, ThreadId, WriteRead,
};

/// Messages a connection may have queued beyond its socket buffer. A peer has at most one request outstanding (a driver call waits for its reply; the control connection is held under a lock per call; the broker's `register` waits too), so a legitimate backlog is: a stale `Wake` not yet flushed + the reply to its current request + the one `Wake` that request re-arms = 3. More means the peer sends requests without reading replies.
pub const MAX_QUEUED: usize = 3;

/// Events one epoll wait returns; the ready list keeps the rest for the next wait (module doc).
pub const WAIT_EVENTS: usize = 64;
const NO_EVENT: Event = Event {
    flags: EventFlags::empty(),
    data: EventData::new_u64(0),
};

/// Protocol-level refusals, counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fault {
    /// A message or fragment that does not decode, or an unexpected socket error on receive (a dead peer's EOF / ECONNRESET is none).
    Malformed,
    /// Hello with another protocol version.
    BadVersion,
    /// A request before the handshake, or a second Hello.
    BadHandshake,
    /// A control request on a thread connection or the reverse.
    WrongConnection,
    /// An ioctl the driver does not implement (`Request::Unsupported`), by request code: the log names which.
    UnsupportedIoctl(u32),
    /// A malformed admin registration.
    BadRegistration,
    /// More than `MAX_QUEUED` replies waiting for a peer that does not read: its process is dropped.
    Overflow,
    /// The kernel refuses a connection's epoll registration (ENOSPC: max_user_watches; ENOMEM) on add or change: its process is dropped.
    Watch,
}

/// One process as the admin side registers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub uid: u32,
    pub host_pid: i32,
    /// It lives in a sandbox pid namespace of its own: see [`Server::register`].
    pub sandboxed: bool,
    pub context_manager: bool,
    /// Its SELinux context (`user:role:type:level`): non-empty, no NUL.
    pub context: String,
}

/// Admin registration: uid, host pid, sandboxed flag, context-manager flag (4 bytes each), then the context's bytes; the control connection is its fd.
pub fn encode_register(r: &Registration) -> Vec<u8> {
    let mut v = r.uid.to_ne_bytes().to_vec();
    v.extend_from_slice(&r.host_pid.to_ne_bytes());
    v.extend_from_slice(&u32::from(r.sandboxed).to_ne_bytes());
    v.extend_from_slice(&u32::from(r.context_manager).to_ne_bytes());
    v.extend_from_slice(r.context.as_bytes());
    v
}

/// The admin side (broker, test harness): registers the process whose control connection is `control` and waits for binderd's answer.
pub fn register(
    admin: BorrowedFd<'_>,
    control: BorrowedFd<'_>,
    r: &Registration,
) -> Result<(), SysErrno> {
    proto::send(admin, &encode_register(r), &[control])?;
    let (msg, _) = proto::recv(admin)?.ok_or(SysErrno::PIPE)?;
    match Reply::decode(&msg) {
        Ok(Reply::Status(0)) => Ok(()),
        Ok(Reply::Status(e)) if e < 0 => Err(SysErrno::from_raw_os_error(-e)),
        _ => Err(SysErrno::PROTO),
    }
}

/// A registration without a context, or one holding a NUL or non-UTF-8 bytes, is malformed.
fn decode_register(b: &[u8]) -> Option<Registration> {
    let (head, context) = b.split_at_checked(16)?;
    let context = std::str::from_utf8(context).ok()?;
    if context.is_empty() || context.contains('\0') {
        return None;
    }
    let u = |o: usize| u32::from_ne_bytes(head[o..o + 4].try_into().expect("4 bytes"));
    Some(Registration {
        uid: u(0),
        host_pid: u(4) as i32,
        sandboxed: u(8) != 0,
        context_manager: u(12) != 0,
        context: context.to_owned(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ConnId(u64);

enum Kind {
    Admin,
    Control {
        proc: ProcId,
        hello: bool,
    },
    Thread {
        proc: ProcId,
        thread: ThreadId,
        poll: bool,
        wake_outstanding: bool,
        /// write_consumed of a read now blocked, for its reply.
        pending: Option<u64>,
    },
}

/// A message being sent: its fragments not yet taken by the socket; its fds ride on the first.
struct Outgoing {
    frags: VecDeque<Vec<u8>>,
    fds: Vec<OwnedFd>,
}

struct Conn {
    fd: OwnedFd,
    kind: Kind,
    rx: Assembler,
    tx: VecDeque<Outgoing>,
    /// OUT is in the epoll interest (`tx` non-empty, as of the last `sync_out`).
    out_armed: bool,
}

pub struct Server {
    epoll: OwnedFd,
    core: Binderd<OwnedFd>,
    admin: Option<ConnId>,
    conns: BTreeMap<ConnId, Conn>,
    by_thread: BTreeMap<ThreadId, ConnId>,
    next: u64,
    faults: BTreeMap<Fault, u64>,
    /// Every registered process, in order: (host pid, uid, sandboxed). A process has one control connection, so a pid listed twice is two connections for one process (or a reused pid).
    registered: Vec<(i32, u32, bool)>,
}

fn errno_of(e: Errno) -> i32 {
    -match e {
        Errno::Inval => SysErrno::INVAL,
        Errno::Perm => SysErrno::PERM,
        Errno::Busy => SysErrno::BUSY,
        Errno::Fault => SysErrno::FAULT,
    }
    .raw_os_error()
}

impl Server {
    /// Fails when the kernel refuses the epoll set or the admin connection's registration: the start ends with that error.
    pub fn new(admin: OwnedFd) -> Result<Self, SysErrno> {
        let mut s = Self {
            epoll: epoll::create(CreateFlags::CLOEXEC)?,
            core: Binderd::new(),
            admin: None,
            conns: BTreeMap::new(),
            by_thread: BTreeMap::new(),
            next: 0,
            faults: BTreeMap::new(),
            registered: Vec::new(),
        };
        s.admin = Some(s.add_conn(admin, Kind::Admin)?);
        Ok(s)
    }

    pub fn core(&self) -> &Binderd<OwnedFd> {
        &self.core
    }

    pub fn faults(&self) -> &BTreeMap<Fault, u64> {
        &self.faults
    }

    /// The processes registered so far, as (host pid, uid, sandboxed), one entry per control connection.
    pub fn registered(&self) -> &[(i32, u32, bool)] {
        &self.registered
    }

    fn fault(&mut self, f: Fault) {
        *self.faults.entry(f).or_default() += 1;
    }

    /// Registers `fd` with epoll (IN, data = its ConnId) and inserts it. ConnIds are never reused, a refused registration too. Nothing is inserted on error.
    fn add_conn(&mut self, fd: OwnedFd, kind: Kind) -> Result<ConnId, SysErrno> {
        self.next += 1;
        let id = ConnId(self.next);
        epoll::add(&self.epoll, &fd, EventData::new_u64(id.0), EventFlags::IN)?;
        if let Kind::Thread { thread, .. } = kind {
            self.by_thread.insert(thread, id);
        }
        self.conns.insert(
            id,
            Conn {
                fd,
                kind,
                rx: Assembler::default(),
                tx: VecDeque::new(),
                out_armed: false,
            },
        );
        Ok(id)
    }

    /// Removes `id` from the table and from epoll before its fd closes (a dup of the fd would keep the registration). The DEL result is ignored: the fd is closed next, and the kernel drops its registration with it.
    fn remove_conn(&mut self, id: ConnId) -> Option<Conn> {
        let c = self.conns.remove(&id)?;
        let _ = epoll::delete(&self.epoll, &c.fd);
        Some(c)
    }

    /// Runs until the admin connection closes.
    pub fn run(&mut self) -> Result<(), SysErrno> {
        let mut events = [NO_EVENT; WAIT_EVENTS];
        while self.admin.is_some() {
            let n = loop {
                match epoll::wait(&self.epoll, &mut events[..], None) {
                    Ok(n) => break n,
                    Err(SysErrno::INTR) => continue,
                    Err(e) => return Err(e),
                }
            };
            for ev in &events[..n] {
                // copies: Event is packed on x86_64, its fields are not referenceable
                let flags = ev.flags;
                let id = ConnId(ev.data.u64());
                if flags.intersects(EventFlags::OUT | EventFlags::ERR | EventFlags::HUP) {
                    self.flush(id);
                }
                if flags.intersects(EventFlags::IN | EventFlags::ERR | EventFlags::HUP) {
                    self.receive(id);
                }
            }
        }
        Ok(())
    }

    /// Reads fragments until one message is whole (then handles it) or none is queued. A dead peer drops the connection silently, a socket / framing error with a fault.
    /// Dead peer = EOF, or ECONNRESET (a SEQPACKET peer closed with our replies unread, e.g. killed mid-call), also mid-message: the kernel binder driver releases a dying process without complaint.
    fn receive(&mut self, id: ConnId) {
        loop {
            let Some(c) = self.conns.get_mut(&id) else {
                return;
            };
            let got = match proto::recv_fragment(c.fd.as_fd(), true) {
                Err(SysErrno::AGAIN) => return,
                Ok(None) | Err(SysErrno::CONNRESET) => return self.drop_conn(id),
                Err(_) => Err(()),
                Ok(Some((frag, fds))) => c.rx.push(&frag, fds).map_err(|_| ()),
            };
            match got {
                Err(()) => {
                    self.fault(Fault::Malformed);
                    return self.drop_conn(id);
                }
                Ok(None) => continue,
                Ok(Some((msg, fds))) => return self.message(id, &msg, fds),
            }
        }
    }

    fn message(&mut self, id: ConnId, msg: &[u8], fds: Vec<OwnedFd>) {
        if matches!(self.conns[&id].kind, Kind::Admin) {
            return self.admin_message(id, msg, fds);
        }
        let Ok(req) = Request::decode(msg) else {
            self.fault(Fault::Malformed);
            return self.send(id, &Reply::Status(-SysErrno::PROTO.raw_os_error()), vec![]);
        };
        match self.conns[&id].kind {
            Kind::Control { proc, hello } => self.control(id, proc, hello, req),
            Kind::Thread { thread, .. } => self.thread(id, thread, req, fds),
            Kind::Admin => {}
        }
        self.finish();
    }

    fn admin_message(&mut self, id: ConnId, msg: &[u8], mut fds: Vec<OwnedFd>) {
        let status = match (decode_register(msg), fds.len()) {
            (Some(r), 1) => match self.register(fds.remove(0), r) {
                Ok(()) => 0,
                Err(e) => -e.raw_os_error(),
            },
            _ => {
                self.fault(Fault::BadRegistration);
                -SysErrno::INVAL.raw_os_error()
            }
        };
        self.send(id, &Reply::Status(status), vec![]);
    }

    /// A process whose control connection is `control`. `sandboxed`: it lives in a pid namespace of its own (an app sandbox; the namespace is keyed by `host_pid`, its first process), so its binder
    /// peers outside it read its calling pid as 0 and it reads theirs as 0, as the kernel's task_tgid_nr_ns gives between sibling namespaces; else it is tagged with the host's namespace, seeing and
    /// seen by every host pid (atld's system processes: system_server shares the apps' namespace on a device). The pid inside the sandbox is 0: one process per sandbox, and libbinder never
    /// transacts to a node of its own process, so no peer shares its namespace.
    /// A refused epoll registration of the control connection is `Fault::Watch` and the error for the admin's answer: the process never existed.
    pub fn register(&mut self, control: OwnedFd, r: Registration) -> Result<(), SysErrno> {
        let pid_ns = if r.sandboxed {
            PidNs::Sandbox {
                id: r.host_pid as u64,
                pid: 0,
            }
        } else {
            PidNs::Host
        };
        let proc = self.core.add_proc(ProcSpec {
            tag: Tag {
                uid: r.uid,
                host_pid: r.host_pid,
                pid_ns,
                context: r.context.into(),
            },
            may_be_context_manager: r.context_manager,
        });
        if let Err(e) = self.add_conn(control, Kind::Control { proc, hello: false }) {
            self.core.process_exit(proc);
            self.fault(Fault::Watch);
            return Err(e);
        }
        self.registered.push((r.host_pid, r.uid, r.sandboxed));
        Ok(())
    }

    /// Queues `reply` and sends what the socket takes now; past `MAX_QUEUED` the connection is dropped.
    fn send(&mut self, id: ConnId, reply: &Reply, fds: Vec<OwnedFd>) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        c.tx.push_back(Outgoing {
            frags: proto::fragments(&reply.encode()).into(),
            fds,
        });
        self.flush(id);
        if self.conns.get(&id).is_some_and(|c| c.tx.len() > MAX_QUEUED) {
            self.fault(Fault::Overflow);
            self.kill(id);
        }
    }

    /// Drops the process `id` belongs to, via its control connection (a thread connection alone would only be `BINDER_THREAD_EXIT`); the admin connection: binderd stops.
    fn kill(&mut self, id: ConnId) {
        let control = match self.conns.get(&id).map(|c| &c.kind) {
            Some(Kind::Thread { proc, .. }) => self
                .conns
                .iter()
                .find(|(_, c)| matches!(c.kind, Kind::Control { proc: p, .. } if p == *proc))
                .map(|(cid, _)| *cid),
            _ => None,
        };
        self.drop_conn(control.unwrap_or(id));
        self.drop_conn(id);
    }

    /// Sends queued fragments until the socket buffer is full, then syncs the OUT interest; a send error drops the connection.
    fn flush(&mut self, id: ConnId) {
        self.drain(id);
        self.sync_out(id);
    }

    /// The one place where the output queue meets epoll's OUT interest: armed while `tx` holds a message, disarmed when it drains. A syscall only on a change; a refused change is `Fault::Watch` and drops the process.
    fn sync_out(&mut self, id: ConnId) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        let armed = !c.tx.is_empty();
        if armed == c.out_armed {
            return;
        }
        let flags = if armed {
            EventFlags::IN | EventFlags::OUT
        } else {
            EventFlags::IN
        };
        if epoll::modify(&self.epoll, &c.fd, EventData::new_u64(id.0), flags).is_err() {
            self.fault(Fault::Watch);
            return self.kill(id);
        }
        c.out_armed = armed;
    }

    /// The send loop behind `flush`.
    fn drain(&mut self, id: ConnId) {
        loop {
            let Some(Conn { fd, tx, .. }) = self.conns.get_mut(&id) else {
                return;
            };
            let Some(out) = tx.front_mut() else {
                return;
            };
            let Some(frag) = out.frags.front() else {
                tx.pop_front();
                continue;
            };
            let fds: Vec<BorrowedFd<'_>> = out.fds.iter().map(AsFd::as_fd).collect();
            match proto::send_fragment(fd.as_fd(), frag, &fds, true) {
                Ok(()) => {
                    out.frags.pop_front();
                    out.fds.clear();
                }
                Err(SysErrno::AGAIN) => return,
                Err(_) => return self.drop_conn(id),
            }
        }
    }

    fn control(&mut self, id: ConnId, proc: ProcId, hello: bool, req: Request) {
        let st = |r: Result<(), Errno>| Reply::Status(r.map_or_else(errno_of, |()| 0));
        let reply = match (hello, req) {
            (false, Request::Hello { version }) if version == VERSION => {
                if let Some(Conn {
                    kind: Kind::Control { hello, .. },
                    ..
                }) = self.conns.get_mut(&id)
                {
                    *hello = true;
                }
                Reply::Hello {
                    version: VERSION,
                    binder_version: BINDER_CURRENT_PROTOCOL_VERSION,
                }
            }
            (false, Request::Hello { .. }) => {
                self.fault(Fault::BadVersion);
                Reply::Status(-SysErrno::PROTONOSUPPORT.raw_os_error())
            }
            (true, Request::Hello { .. }) | (false, _) => {
                self.fault(Fault::BadHandshake);
                Reply::Status(-SysErrno::PROTO.raw_os_error())
            }
            (true, Request::Mmap { size }) => st(self.core.map_region(proc, size)),
            (true, Request::SetMaxThreads(n)) => st(self.core.set_max_threads(proc, n)),
            (true, Request::SetContextMgr { ptr, cookie, flags }) => {
                st(self.core.set_context_manager(proc, ptr, cookie, flags))
            }
            (true, Request::Unsupported { ioctl }) => {
                self.fault(Fault::UnsupportedIoctl(ioctl));
                Reply::Status(-SysErrno::INVAL.raw_os_error())
            }
            (true, Request::NewThread) => {
                let pair = socketpair(
                    AddressFamily::UNIX,
                    SocketType::SEQPACKET,
                    SocketFlags::CLOEXEC,
                    None,
                );
                match (pair, self.core.add_thread(proc)) {
                    (Ok((ours, theirs)), Some(thread)) => {
                        let kind = Kind::Thread {
                            proc,
                            thread,
                            poll: false,
                            wake_outstanding: false,
                            pending: None,
                        };
                        if self.add_conn(ours, kind).is_err() {
                            // the thread never reaches its process: its control connection's process is dropped
                            self.core.thread_exit(thread);
                            self.fault(Fault::Watch);
                            return self.kill(id);
                        }
                        return self.send(id, &Reply::Status(0), vec![theirs]);
                    }
                    (Err(e), _) => Reply::Status(-e.raw_os_error()),
                    (_, None) => Reply::Status(-SysErrno::INVAL.raw_os_error()),
                }
            }
            (true, Request::WriteRead { .. } | Request::Poll) => {
                self.fault(Fault::WrongConnection);
                Reply::Status(-SysErrno::INVAL.raw_os_error())
            }
        };
        self.send(id, &reply, vec![]);
    }

    fn thread(&mut self, id: ConnId, thread: ThreadId, req: Request, fds: Vec<OwnedFd>) {
        if let Some(Conn {
            kind: Kind::Thread {
                wake_outstanding, ..
            },
            ..
        }) = self.conns.get_mut(&id)
        {
            *wake_outstanding = false;
        }
        match req {
            Request::WriteRead {
                read_size,
                commands,
                payload,
            } => {
                let out = self.core.write_read(
                    thread,
                    WriteRead {
                        commands: &commands,
                        payload: &payload,
                        read_size: usize::try_from(read_size).unwrap_or(usize::MAX),
                        fds,
                    },
                );
                match out {
                    Err(e) => {
                        let r = WriteReadReply {
                            status: errno_of(e.errno),
                            write_consumed: e.write_consumed as u64,
                            ..Default::default()
                        };
                        self.send(id, &Reply::WriteRead(r), vec![]);
                    }
                    Ok(Outcome {
                        write_consumed,
                        read,
                    }) => match read {
                        Read::Skipped => self.send_read(id, write_consumed as u64, None),
                        Read::Done(out) => self.send_read(id, write_consumed as u64, Some(out)),
                        Read::Blocked => {
                            if let Some(Conn {
                                kind: Kind::Thread { pending, .. },
                                ..
                            }) = self.conns.get_mut(&id)
                            {
                                *pending = Some(write_consumed as u64);
                            }
                        }
                    },
                }
            }
            Request::Poll => {
                if let Some(Conn {
                    kind: Kind::Thread { poll, .. },
                    ..
                }) = self.conns.get_mut(&id)
                {
                    *poll = true;
                }
                self.send(id, &Reply::Status(0), vec![]);
            }
            _ => {
                self.fault(Fault::WrongConnection);
                self.send(id, &Reply::Status(-SysErrno::INVAL.raw_os_error()), vec![]);
            }
        }
    }

    fn send_read(&mut self, id: ConnId, write_consumed: u64, out: Option<ReadOut<OwnedFd>>) {
        let mut r = WriteReadReply {
            write_consumed,
            ..Default::default()
        };
        let mut fds = Vec::new();
        if let Some(out) = out {
            r.returns = out.returns;
            r.copies = out
                .copies
                .into_iter()
                .map(|c| (c.offset, c.bytes))
                .collect();
            for f in out.fds {
                r.fd_offsets.push(f.offset);
                fds.push(f.fd);
            }
        }
        self.send(id, &Reply::WriteRead(r), fds);
    }

    /// After every event: replies for reads that completed, then poll wakeups (proto module doc).
    fn finish(&mut self) {
        for (thread, out) in self.core.take_completed() {
            let Some(&id) = self.by_thread.get(&thread) else {
                continue;
            };
            let wc = match self.conns.get_mut(&id) {
                Some(Conn {
                    kind: Kind::Thread { pending, .. },
                    ..
                }) => pending.take().unwrap_or(0),
                _ => continue,
            };
            self.send_read(id, wc, Some(out));
        }
        let wake: Vec<ConnId> = self
            .conns
            .iter()
            .filter_map(|(id, c)| match c.kind {
                Kind::Thread {
                    thread,
                    poll: true,
                    wake_outstanding: false,
                    ..
                } if self.core.has_work(thread) => Some(*id),
                _ => None,
            })
            .collect();
        for id in wake {
            if let Some(Conn {
                kind: Kind::Thread {
                    wake_outstanding, ..
                },
                ..
            }) = self.conns.get_mut(&id)
            {
                *wake_outstanding = true;
            }
            self.send(id, &Reply::Wake, vec![]);
        }
    }

    fn drop_conn(&mut self, id: ConnId) {
        let Some(c) = self.remove_conn(id) else {
            return;
        };
        match c.kind {
            Kind::Admin => self.admin = None,
            Kind::Thread { thread, .. } => {
                self.by_thread.remove(&thread);
                self.core.thread_exit(thread);
            }
            Kind::Control { proc, .. } => {
                let threads: Vec<ConnId> = self
                    .conns
                    .iter()
                    .filter(|(_, c)| matches!(c.kind, Kind::Thread { proc: p, .. } if p == proc))
                    .map(|(id, _)| *id)
                    .collect();
                for t in threads {
                    if let Some(Conn {
                        kind: Kind::Thread { thread, .. },
                        ..
                    }) = self.remove_conn(t)
                    {
                        self.by_thread.remove(&thread);
                    }
                }
                self.core.process_exit(proc);
            }
        }
        self.finish();
    }
}
