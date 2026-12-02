//! How messages reach KeePassXC: a [`Transport`] moves whole JSON
//! messages; [`Socket`] is KeePassXC's browser socket.
//!
//! On the socket a message is bare JSON, one object after the other. The
//! 4-byte length prefix of native messaging is only between a browser and
//! `keepassxc-proxy`, which strips it; this crate talks to the socket
//! directly and needs no proxy.

use std::path::{Path, PathBuf};

/// Carries whole messages to KeePassXC and back. KeePassXC may send a
/// notification (`database-locked`, …) before an answer; the provider
/// skips those, so `receive` hands out every message as it comes.
pub trait Transport: Send {
    fn send(&mut self, message: &str) -> Result<(), String>;
    fn receive(&mut self) -> Result<String, String>;
    /// Drops the connection; the next `send` opens a new one.
    fn reset(&mut self) {}
}

/// The socket's name within a directory.
pub const SOCKET_NAME: &str = "org.keepassxc.KeePassXC.BrowserServer";

/// Where KeePassXC 2.7 and later listen on Linux, under the runtime
/// directory (`$XDG_RUNTIME_DIR`). The caller picks the directory: the
/// crate reads no environment.
pub fn socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir
        .join("app/org.keepassxc.KeePassXC")
        .join(SOCKET_NAME)
}

#[cfg(unix)]
pub use socket::Socket;

#[cfg(unix)]
mod socket {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::Duration;

    use serde::de::IgnoredAny;

    use super::Transport;

    /// KeePassXC's browser socket, opened on the first message.
    pub struct Socket {
        path: PathBuf,
        timeout: Duration,
        stream: Option<UnixStream>,
        /// Bytes read past the last whole message.
        pending: Vec<u8>,
    }

    impl Socket {
        /// `timeout` bounds one read: an `associate`, or a `get-logins`
        /// that KeePassXC asks the person about, waits for a click.
        pub fn new(path: PathBuf, timeout: Duration) -> Self {
            Self {
                path,
                timeout,
                stream: None,
                pending: Vec::new(),
            }
        }

        fn stream(&mut self) -> Result<&mut UnixStream, String> {
            if self.stream.is_none() {
                let stream = UnixStream::connect(&self.path)
                    .map_err(|error| format!("cannot connect: {error}"))?;
                stream
                    .set_read_timeout(Some(self.timeout))
                    .and_then(|()| stream.set_write_timeout(Some(self.timeout)))
                    .map_err(|error| error.to_string())?;
                self.stream = Some(stream);
            }
            Ok(self.stream.as_mut().expect("just set"))
        }

        /// The first whole JSON value in `pending`, taken out.
        fn take_message(&mut self) -> Result<Option<String>, String> {
            let start = self
                .pending
                .iter()
                .position(|byte| !byte.is_ascii_whitespace());
            let Some(start) = start else {
                self.pending.clear();
                return Ok(None);
            };
            let mut values = serde_json::Deserializer::from_slice(&self.pending[start..])
                .into_iter::<IgnoredAny>();
            match values.next() {
                Some(Ok(_)) => {
                    let end = start + values.byte_offset();
                    let message = String::from_utf8(self.pending[start..end].to_vec())
                        .map_err(|_| "not UTF-8".to_owned())?;
                    self.pending.drain(..end);
                    Ok(Some(message))
                }
                Some(Err(error)) if error.is_eof() => Ok(None),
                Some(Err(error)) => {
                    self.pending.clear();
                    Err(format!("not JSON: {error}"))
                }
                None => Ok(None),
            }
        }
    }

    impl Transport for Socket {
        fn send(&mut self, message: &str) -> Result<(), String> {
            let result = self.stream().and_then(|stream| {
                stream
                    .write_all(message.as_bytes())
                    .map_err(|e| e.to_string())
            });
            if result.is_err() {
                self.reset();
            }
            result
        }

        fn receive(&mut self) -> Result<String, String> {
            let mut buffer = [0u8; 16 * 1024];
            loop {
                if let Some(message) = self.take_message()? {
                    return Ok(message);
                }
                let read = self
                    .stream()
                    .and_then(|stream| stream.read(&mut buffer).map_err(|e| e.to_string()));
                match read {
                    Ok(0) => {
                        self.reset();
                        return Err("KeePassXC closed the connection".into());
                    }
                    Ok(count) => self.pending.extend_from_slice(&buffer[..count]),
                    Err(error) => {
                        self.reset();
                        return Err(error);
                    }
                }
            }
        }

        fn reset(&mut self) {
            self.stream = None;
            self.pending.clear();
        }
    }
}
