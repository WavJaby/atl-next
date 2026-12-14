// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/core/java/android/os/FileBridge.java.
//! The server end of AOSP's FileBridge (frameworks/base core/java/android/os/FileBridge.java), which `PackageInstaller.Session.openWrite` speaks while `fw.revocable_fd` is off: the client writes
//! `{command, length}` messages (two big-endian ints) on a stream socket, this end writes the data into the file and echoes a message to confirm FSYNC and CLOSE.
//! The client never holds the file's descriptor, so a closed bridge writes nothing more: a commit requires every bridge closed.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const MSG_LENGTH: usize = 8;
const CMD_WRITE: i32 = 1;
const CMD_FSYNC: i32 = 2;
const CMD_CLOSE: i32 = 3;

/// One bridge as its session holds it.
pub struct FileBridge {
    closed: Arc<AtomicBool>,
    server: UnixStream,
}

impl FileBridge {
    /// A bridge writing into `target` at its current offset, served on a thread of its own until CLOSE or the client's end; the descriptor is the client's socket.
    pub fn open(target: File) -> io::Result<(FileBridge, OwnedFd)> {
        let (server, client) = UnixStream::pair()?;
        let closed = Arc::new(AtomicBool::new(false));
        let (stream, done) = (server.try_clone()?, Arc::clone(&closed));
        std::thread::Builder::new()
            .name("file-bridge".into())
            .spawn(move || {
                if let Err(e) = serve(&stream, target, &done) {
                    atl_diag::answered("FileBridge", &format!("failed during bridge: {e}"));
                }
                done.store(true, Ordering::Release);
                let _ = stream.shutdown(Shutdown::Both);
            })?;
        Ok((FileBridge { closed, server }, OwnedFd::from(client)))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// forceClose: the socket goes, so the serving thread ends and drops the file.
    pub fn force_close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.server.shutdown(Shutdown::Both);
    }
}

/// FileBridge.run. `closed` is set before CLOSE is confirmed: the client commits right after.
fn serve(mut stream: &UnixStream, mut target: File, closed: &AtomicBool) -> io::Result<()> {
    let mut message = [0; MSG_LENGTH];
    let mut buffer = [0; 8192];
    loop {
        match stream.read_exact(&mut message) {
            Ok(()) => {}
            // the client went away, or forceClose
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let [c0, c1, c2, c3, l0, l1, l2, l3] = message;
        match i32::from_be_bytes([c0, c1, c2, c3]) {
            CMD_WRITE => {
                let mut left = usize::try_from(i32::from_be_bytes([l0, l1, l2, l3])).unwrap_or(0);
                while left > 0 {
                    let n = stream.read(&mut buffer[..left.min(8192)])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!("still expected {left} bytes"),
                        ));
                    }
                    target.write_all(&buffer[..n])?;
                    left -= n;
                }
            }
            CMD_FSYNC => {
                target.sync_all()?;
                stream.write_all(&message)?;
            }
            CMD_CLOSE => {
                target.sync_all()?;
                drop(target);
                closed.store(true, Ordering::Release);
                stream.write_all(&message)?;
                return Ok(());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes FileBridgeOutputStream writes, by hand: two writes, fsync, close; each confirmation echoes its command.
    #[test]
    fn the_client_protocol_writes_the_file_and_confirms() {
        let path = std::env::temp_dir().join(format!("atl-file-bridge-{}", std::process::id()));
        let (bridge, client) =
            FileBridge::open(File::create(&path).expect("file")).expect("bridge");
        let mut client = UnixStream::from(client);
        for data in [&b"abc"[..], b"de"] {
            client.write_all(&[0, 0, 0, 1, 0, 0, 0]).expect("header");
            client
                .write_all(&[u8::try_from(data.len()).expect("len")])
                .expect("length");
            client.write_all(data).expect("data");
        }
        assert!(!bridge.is_closed());
        for command in [2_u8, 3] {
            let message = [0, 0, 0, command, 0, 0, 0, 0];
            client.write_all(&message).expect("command");
            let mut echo = [0; 8];
            client.read_exact(&mut echo).expect("echo");
            assert_eq!(echo, message);
        }
        assert!(bridge.is_closed());
        assert_eq!(std::fs::read(&path).expect("read"), b"abcde");
        std::fs::remove_file(&path).expect("remove");
    }
}
