//! The protocol the Android runtime takes files and refreshes over.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use md5::{Digest, Md5};

use super::files::unix;
use crate::fsx;
use crate::packages::semver;
use crate::ui;

const DELETE: u8 = b'7';
const CREATE: u8 = b'8';
const SYNC: u8 = b'9';
const FAILED: u8 = 1;
const REFRESHED: u8 = 2;
const NOT_REFRESHED: u8 = 3;
const ID_LENGTH: usize = 32;
const SYNC_PATIENCE: Duration = Duration::from_secs(60);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const LASTING_CONNECTION: &str = "0.2.0";

#[derive(Debug, PartialEq)]
enum Reply {
    Done { id: String, refreshed: bool },
    Failed(String),
}

fn replies(mut data: &[u8]) -> Vec<Reply> {
    let mut found = vec![];
    while let Some((kind, rest)) = data.split_first() {
        match *kind {
            REFRESHED | NOT_REFRESHED => {
                let (id, rest) = rest.split_at(rest.len().min(ID_LENGTH));
                found.push(Reply::Done {
                    id: String::from_utf8_lossy(id).into_owned(),
                    refreshed: *kind == REFRESHED,
                });
                data = rest;
            }
            FAILED => {
                found.push(Reply::Failed(String::from_utf8_lossy(rest).into_owned()));
                break;
            }
            _ => break,
        }
    }
    found
}

fn sized(message: &mut Vec<u8>, length: u64) {
    let digits = length.to_string();
    message.push(digits.len() as u8);
    message.extend(digits.bytes());
}

fn named(operation: u8, name: &str) -> Vec<u8> {
    let mut message = vec![operation];
    sized(&mut message, name.len() as u64);
    message.extend(name.bytes());
    message
}

pub struct Socket {
    stream: TcpStream,
    root: PathBuf,
    lasting: bool,
    replies: Receiver<Reply>,
    open: Arc<AtomicBool>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

fn try_connect(port: u16, patience: Duration) -> Result<(TcpStream, String)> {
    let host =
        std::env::var("NATIVESCRIPT_LIVESYNC_ADDRESS").unwrap_or_else(|_| "127.0.0.1".into());
    let mut stream = TcpStream::connect((host.as_str(), port))?;
    stream.set_read_timeout(Some(patience.max(Duration::from_millis(1))))?;
    let mut greeting = [0; 1024];
    let length = stream.read(&mut greeting)?;
    if length == 0 {
        bail!("Socket closed due to error");
    }
    let version = greeting[1..length].iter().take(greeting[0] as usize).copied().collect();
    stream.set_read_timeout(None)?;
    Ok((stream, String::from_utf8(version)?))
}

impl Socket {
    /// Waits for the app on the other side of `port` to say hello.
    pub fn connect(port: u16, root: &Path, patience: Duration) -> Result<Self> {
        let deadline = Instant::now() + patience;
        let (stream, version) = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match try_connect(port, left) {
                Ok(connected) => break connected,
                Err(error) if Instant::now() + RETRY_INTERVAL >= deadline => return Err(error),
                Err(_) => std::thread::sleep(RETRY_INTERVAL),
            }
        };
        let open = Arc::new(AtomicBool::new(true));
        let (sender, replies_) = channel();
        let (mut reader, still_open) = (stream.try_clone()?, open.clone());
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            let last = loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break "Socket closed from server before operation end.".to_string(),
                    Ok(read) => {
                        for reply in replies(&buffer[..read]) {
                            let _ = sender.send(reply);
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => break format!("Socket Error:\n{error}"),
                }
            };
            still_open.store(false, Ordering::Relaxed);
            let _ = sender.send(Reply::Failed(last));
        });
        Ok(Self {
            stream,
            root: root.into(),
            lasting: semver::coerced_gte(&version, LASTING_CONNECTION),
            replies: replies_,
            open,
        })
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    /// Whether the connection survives a sync.
    pub fn is_lasting(&self) -> bool {
        self.lasting
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.stream.write_all(data).map_err(|error| match self.replies.try_recv() {
            Ok(Reply::Failed(message)) => anyhow!(message),
            _ => anyhow!("Socket Error:\n{error}"),
        })
    }

    fn write_signed(&mut self, data: &[u8]) -> Result<()> {
        self.write(data)?;
        self.write(&Md5::digest(data))
    }

    fn relative(&self, path: &Path) -> String {
        unix(&fsx::relative(&self.root, path))
    }

    pub fn send(&mut self, name: &str, content: &[u8]) -> Result<()> {
        let mut header = named(CREATE, name);
        sized(&mut header, content.len() as u64);
        self.write_signed(&header)?;
        self.write_signed(content)
    }

    pub fn send_file(&mut self, path: &Path) -> Result<()> {
        self.send(&self.relative(path), &std::fs::read(path)?)
    }

    pub fn remove(&mut self, path: &Path) -> Result<()> {
        self.write_signed(&named(DELETE, &self.relative(path)))
    }

    /// Makes the app take what was sent. Says whether it also refreshed.
    pub fn sync(&mut self, refresh: bool) -> Result<bool> {
        let mut bytes = [0u8; ID_LENGTH / 2];
        getrandom::fill(&mut bytes).map_err(|e| anyhow!("{e}"))?;
        let operation = fsx::hex(&bytes);
        let mut message = vec![SYNC];
        message.extend(operation.bytes());
        message.push(refresh as u8);
        self.write_signed(&message)?;
        let started = Instant::now();
        loop {
            match self.replies.recv_timeout(PROGRESS_INTERVAL) {
                Ok(Reply::Done { id, refreshed }) if id == operation => return Ok(refreshed),
                Ok(Reply::Done { .. }) => {}
                Ok(Reply::Failed(message)) => bail!(message),
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("Socket connection ended before sync operation is complete.")
                }
                Err(RecvTimeoutError::Timeout) if started.elapsed() >= SYNC_PATIENCE => {
                    bail!("Sync operation is taking too long")
                }
                Err(RecvTimeoutError::Timeout) => ui::info("Sync operation in progress..."),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn read(stream: &mut TcpStream, length: usize) -> Vec<u8> {
        let mut data = vec![0; length];
        stream.read_exact(&mut data).unwrap();
        data
    }

    fn read_signed(stream: &mut TcpStream, length: usize) -> Vec<u8> {
        let data = read(stream, length);
        assert_eq!(read(stream, 16), Md5::digest(&data).to_vec());
        data
    }

    #[test]
    fn files_and_syncs_are_signed_and_answered() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"\x050.2.0org.app").unwrap();
            assert_eq!(read_signed(&mut stream, 13), b"8\x018a/bundle\x012");
            assert_eq!(read_signed(&mut stream, 2), b"hi");
            assert_eq!(read_signed(&mut stream, 7), b"7\x014x.js");
            let request = read_signed(&mut stream, 34);
            assert_eq!((request[0], request[33]), (b'9', 1));
            stream.write_all(&[&[NOT_REFRESHED], &request[1..33]].concat()).unwrap();
        });
        let mut socket =
            Socket::connect(port, Path::new("/app"), Duration::from_secs(5)).unwrap();
        assert!(socket.is_lasting());
        socket.send("a/bundle", b"hi").unwrap();
        socket.remove(Path::new("/app/x.js")).unwrap();
        assert!(!socket.sync(true).unwrap());
        app.join().unwrap();
        assert!(socket.sync(true).is_err());
        assert!(!socket.is_open());
    }

    #[test]
    fn replies_can_arrive_together() {
        let id = "a".repeat(32);
        let data = [&[REFRESHED], id.as_bytes(), &[FAILED], b"no"].concat();
        assert_eq!(
            replies(&data),
            [Reply::Done { id, refreshed: true }, Reply::Failed("no".into())]
        );
    }
}
