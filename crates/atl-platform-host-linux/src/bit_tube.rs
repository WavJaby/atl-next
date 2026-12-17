// SPDX-License-Identifier: AGPL-3.0-or-later
//! The sensor event channel on Linux (atl-platform-host-api `BitTube`): AOSP's BitTube is a SOCK_SEQPACKET socket pair, non-blocking and close-on-exec, its two directions sized separately (BitTube.cpp `init` :68-85).
//! Waits are `poll(2)` on the server end: a hang-up, an error or an invalid fd all report as `hangup`; an interrupted wait reports nothing.

use std::os::fd::OwnedFd;
use std::sync::Mutex;
use std::time::Duration;

use atl_platform_host_api::{BitTube, BitTubeError, Readiness};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, socketpair, sockopt,
};

/// The server end, and the client end until it is taken.
#[derive(Debug)]
pub struct HostBitTube {
    server: OwnedFd,
    client: Mutex<Option<OwnedFd>>,
}

impl BitTube for HostBitTube {
    fn open(buffer: usize, return_buffer: usize) -> Result<Self, BitTubeError> {
        let (client, server) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )
        .map_err(bit_tube_error)?;
        sockopt::set_socket_recv_buffer_size(&client, buffer).map_err(bit_tube_error)?;
        sockopt::set_socket_send_buffer_size(&server, buffer).map_err(bit_tube_error)?;
        sockopt::set_socket_send_buffer_size(&client, return_buffer).map_err(bit_tube_error)?;
        sockopt::set_socket_recv_buffer_size(&server, return_buffer).map_err(bit_tube_error)?;
        Ok(HostBitTube {
            server,
            client: Mutex::new(Some(client)),
        })
    }

    fn take_client(&self) -> Option<OwnedFd> {
        // a poisoned lock still holds a plain fd
        self.client.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn send(&self, packet: &[u8]) -> Result<bool, BitTubeError> {
        match rustix::net::send(
            &self.server,
            packet,
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        ) {
            Ok(_) => Ok(true),
            Err(Errno::AGAIN) => Ok(false),
            Err(e) => Err(bit_tube_error(e)),
        }
    }

    fn recv(&self, buf: &mut [u8]) -> Result<Option<usize>, BitTubeError> {
        match rustix::net::recv(&self.server, buf, RecvFlags::DONTWAIT) {
            Ok((n, _)) => Ok(Some(n)),
            Err(Errno::AGAIN) => Ok(None),
            Err(e) => Err(bit_tube_error(e)),
        }
    }

    fn wait_readable(&self, timeout: Option<Duration>) -> Result<Readiness, BitTubeError> {
        self.wait(PollFlags::IN, timeout)
    }

    fn wait_writable(&self, timeout: Option<Duration>) -> Result<Readiness, BitTubeError> {
        self.wait(PollFlags::OUT, timeout)
    }
}

impl HostBitTube {
    /// One `poll` of the server end for `want`.
    fn wait(&self, want: PollFlags, timeout: Option<Duration>) -> Result<Readiness, BitTubeError> {
        let timeout = timeout.and_then(|d| Timespec::try_from(d).ok());
        let mut fds = [PollFd::new(&self.server, want)];
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(bit_tube_error(e)),
        }
        let revents = fds[0].revents();
        Ok(Readiness {
            readable: revents.contains(PollFlags::IN),
            writable: revents.contains(PollFlags::OUT),
            hangup: revents.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL),
        })
    }
}

/// The kernel's refusal as the trait's error.
fn bit_tube_error(e: impl std::fmt::Display) -> BitTubeError {
    BitTubeError(e.to_string())
}
