//! The connection to the debugger inside an app on an Apple device, one per app.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::json;

use crate::devices::{Device, Launch, logs};
use crate::errors::fail;
use crate::ui;

const REPEAT_REQUEST: Duration = Duration::from_secs(5);
const CONNECT_PATIENCE: Duration = Duration::from_secs(30);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

type Key = (String, String);

static OPEN: Mutex<Option<HashMap<Key, Arc<Mutex<Option<Arc<Inspector>>>>>>> = Mutex::new(None);

pub struct Inspector {
    stream: Mutex<TcpStream>,
    open: AtomicBool,
    listener: Mutex<Option<Sender<String>>>,
}

pub(super) fn read_message(stream: &mut impl Read) -> Option<String> {
    let mut length = [0; 4];
    stream.read_exact(&mut length).ok()?;
    let mut data = vec![0; u32::from_be_bytes(length) as usize];
    stream.read_exact(&mut data).ok()?;
    let units: Vec<u16> =
        data.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
    Some(String::from_utf16_lossy(&units))
}

pub(super) fn framed(message: &str) -> Vec<u8> {
    let text: Vec<u8> = message.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut data = (text.len() as u32).to_be_bytes().to_vec();
    data.extend(text);
    data
}

impl Inspector {
    fn new(stream: TcpStream) -> Result<Arc<Self>> {
        let mut reader = stream.try_clone()?;
        let inspector = Arc::new(Self {
            stream: Mutex::new(stream),
            open: AtomicBool::new(true),
            listener: Mutex::new(None),
        });
        let this = inspector.clone();
        std::thread::spawn(move || {
            while let Some(message) = read_message(&mut reader) {
                if let Some(listener) = &*this.listener.lock().unwrap() {
                    let _ = listener.send(message);
                }
            }
            this.open.store(false, Ordering::Relaxed);
            this.listener.lock().unwrap().take();
        });
        Ok(inspector)
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    pub fn send(&self, message: &str) -> Result<()> {
        Ok(self.stream.lock().unwrap().write_all(&framed(message))?)
    }

    /// Everything the app says from now on, until the connection ends or someone else listens.
    pub fn listen(&self) -> Receiver<String> {
        let (sender, messages) = channel();
        let mut listener = self.listener.lock().unwrap();
        if self.is_open() {
            *listener = Some(sender);
        }
        messages
    }

    pub fn reload_page(&self) -> Result<()> {
        static REQUEST: AtomicU32 = AtomicU32::new(1);
        let request = json!({
            "method": "Page.reload",
            "params": {"ignoreCache": false},
            "id": REQUEST.fetch_add(1, Ordering::Relaxed),
        });
        self.send(&request.to_string()).inspect_err(|_| self.end())
    }

    fn end(&self) {
        self.open.store(false, Ordering::Relaxed);
        let _ = self.stream.lock().unwrap().shutdown(Shutdown::Both);
    }
}

fn slot(device: &Device, app: &str) -> Arc<Mutex<Option<Arc<Inspector>>>> {
    let key = (device.id().to_string(), app.to_string());
    OPEN.lock().unwrap().get_or_insert_default().entry(key).or_default().clone()
}

pub fn close(device: &Device, app: &str) {
    if let Some(inspector) = slot(device, app).lock().unwrap().take() {
        inspector.end();
    }
}

fn wait_for_port(device: &Device, app: &str) -> Result<u16> {
    logs::forget_port(device.id(), app);
    device.host.request_debugger(app)?;
    let found = Arc::new(AtomicBool::new(false));
    if device.emulator {
        let (found, host, app) = (found.clone(), device.host.clone(), app.to_string());
        std::thread::spawn(move || {
            let mut asked = Instant::now();
            while !found.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                if asked.elapsed() >= REPEAT_REQUEST {
                    asked = Instant::now();
                    if let Err(error) = host.request_debugger(&app) {
                        ui::trace(format!("{error:#}"));
                    }
                }
            }
        });
    }
    let port = logs::debugger_port(device.id(), app);
    found.store(true, Ordering::Relaxed);
    match port {
        Some(Ok(port)) => Ok(port),
        Some(Err(())) => Err(fail("The application has been terminated.")),
        None => Err(fail("Device socket port cannot be found.")),
    }
}

/// The app's debugger, connecting to it when that has not happened yet.
pub fn open(device: &Device, launch: &Launch, start: bool) -> Result<Arc<Inspector>> {
    let app = &launch.app;
    let slot = slot(device, app);
    let mut current = slot.lock().unwrap();
    if let Some(inspector) = current.as_ref().filter(|i| i.is_open()) {
        return Ok(inspector.clone());
    }
    let launch = Launch {
        wait_for_debugger: false,
        only_launch: false,
        ..launch.clone()
    };
    device.host.follow(&launch)?;
    if start && let Err(error) = device.host.start(&launch) {
        ui::trace(format!("{error:#}"));
    }
    let port = wait_for_port(device, app)?;
    let deadline = Instant::now() + CONNECT_PATIENCE;
    let stream = loop {
        match device.host.connect(port) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => std::thread::sleep(RETRY_INTERVAL),
        }
    };
    let inspector = Inspector::new(stream)?;
    *current = Some(inspector.clone());
    Ok(inspector)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_length_prefixed_utf16() {
        let data = framed("né");
        assert_eq!(data, [0, 0, 0, 4, b'n', 0, 0xe9, 0]);
        assert_eq!(read_message(&mut &data[..]).as_deref(), Some("né"));
        assert_eq!(read_message(&mut &data[..5]), None);
    }
}
