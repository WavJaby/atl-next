// SPDX-License-Identifier: AGPL-3.0-or-later
//! One HTTPS GET through libsoup (the client the WebView already loads), with the desktop's proxy and CA roots as a native program has them.
//! The request says nothing about the user or the machine: a generic user agent, no cookie jar, no referrer, no language.

use std::io;
use std::time::Duration;

use gtk4::gio;
use gtk4::gio::prelude::*;
use soup::prelude::*;

/// What the server learns of the client.
const USER_AGENT: &str = "ATL";
/// Per socket operation: a server that stalls ends the request.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The body of `url`. An error on anything but a 200 reached over HTTPS (a redirect to plain HTTP included) and on a body over `max` bytes. Blocks: call it off any thread that serves.
pub fn get(url: &str, max: usize) -> io::Result<Vec<u8>> {
    let session = soup::Session::new();
    session.set_user_agent(USER_AGENT);
    session.set_timeout(TIMEOUT.as_secs() as u32);
    let message = soup::Message::new("GET", url).map_err(|e| io::Error::other(e.to_string()))?;
    let failed = |e: gtk4::glib::Error| io::Error::other(e.to_string());
    let stream = session
        .send(&message, None::<&gio::Cancellable>)
        .map_err(failed)?;
    if message.status() != soup::Status::Ok {
        return Err(io::Error::other(format!(
            "HTTP status {:?}",
            message.status()
        )));
    }
    if message.uri().is_none_or(|u| u.scheme() != "https") {
        return Err(io::Error::other("not answered over HTTPS"));
    }
    let mut body = Vec::new();
    loop {
        let chunk = stream
            .read_bytes(64 * 1024, None::<&gio::Cancellable>)
            .map_err(failed)?;
        if chunk.is_empty() {
            return Ok(body);
        }
        if body.len() + chunk.len() > max {
            return Err(io::Error::other(format!("over {max} bytes")));
        }
        body.extend_from_slice(&chunk);
    }
}
