//! Lets debugger clients on this machine reach the debugger inside an app.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, Role};
use tungstenite::{Message, WebSocket};

use super::inspector::{self, Inspector};
use crate::devices::{Device, Launch, adb};
use crate::ui;

const FIRST_PORT: u16 = 41000;
const REPLACED: &str = "Replaced by a newer debugger client";
const HOSTED_FRONTEND: &str = "https://chrome-devtools-frontend.appspot.com";

fn is_allowed(origin: Option<&str>) -> bool {
    let Some(origin) = origin.filter(|o| !o.is_empty()) else {
        return true;
    };
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    let host = match host.strip_prefix('[').and_then(|h| h.split_once(']')) {
        Some((address, _)) => address,
        None => host.split(':').next().unwrap_or_default(),
    };
    ["devtools", "chrome-devtools"].contains(&scheme)
        || origin == HOSTED_FRONTEND
        || ["localhost", "127.0.0.1", "::1"].contains(&host)
}

/// Reads frames without answering them itself; answers go through the one writer.
struct ReadHalf(TcpStream);

impl Read for ReadHalf {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for ReadHalf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Client = Arc<Mutex<WebSocket<TcpStream>>>;

fn close(client: &Client, reason: &'static str) {
    let frame = CloseFrame { code: CloseCode::Normal, reason: reason.into() };
    let mut client = client.lock().unwrap();
    let _ = client.close(Some(frame)).and_then(|()| client.flush());
}

struct Session {
    inspector: Arc<Inspector>,
    client: Option<Client>,
}

struct Proxy {
    device: Device,
    launch: Launch,
    /// Without a watcher, there is nothing left to do once the client is gone.
    exit_with_client: bool,
    current: Mutex<Option<Session>>,
}

fn exit() -> ! {
    crate::shortcuts::leave_raw_mode();
    crate::cleanup::run_all();
    std::process::exit(0)
}

impl Proxy {
    fn connect(&self) -> Result<Arc<Inspector>> {
        let mut current = self.current.lock().unwrap();
        if let Some(previous) = current.take() {
            if let Some(client) = &previous.client {
                close(client, REPLACED);
            }
            inspector::close(&self.device, &self.launch.app);
        }
        let inspector = inspector::open(&self.device, &self.launch, false)?;
        ui::info("Backend socket created.");
        *current = Some(Session { inspector: inspector.clone(), client: None });
        Ok(inspector)
    }

    fn is_current(&self, inspector: &Arc<Inspector>) -> bool {
        let current = self.current.lock().unwrap();
        current.as_ref().is_some_and(|s| Arc::ptr_eq(&s.inspector, inspector))
    }

    fn serve(self: Arc<Self>, stream: TcpStream) {
        let mut connected = None;
        #[allow(clippy::result_large_err)]
        let admit = |request: &Request, response: Response| {
            let origin = request.headers().get("origin").and_then(|o| o.to_str().ok());
            let refuse = |status: u16, reason: &str| {
                let mut refusal = ErrorResponse::new(Some(reason.to_string()));
                *refusal.status_mut() = status.try_into().unwrap_or_default();
                Err(refusal)
            };
            if !is_allowed(origin) {
                ui::warn(format!(
                    "Rejected a debugger connection from origin '{}'.",
                    origin.unwrap_or_default()
                ));
                return refuse(403, "Origin not allowed");
            }
            ui::info("Frontend client connected.");
            match self.connect() {
                Ok(inspector) => connected = Some(inspector),
                Err(error) => {
                    ui::warn(format!(
                        "Cannot connect to device socket. The error message is '{error:#}'."
                    ));
                    return refuse(401, "Unauthorized");
                }
            }
            Ok(response)
        };
        let Ok(reader) = stream.try_clone() else { return };
        let accepted = tungstenite::accept_hdr(stream, admit).ok();
        let (Some(writer), Some(inspector)) = (accepted, connected) else {
            return;
        };
        let client: Client = Arc::new(Mutex::new(writer));
        {
            let mut current = self.current.lock().unwrap();
            match current.as_mut().filter(|s| Arc::ptr_eq(&s.inspector, &inspector)) {
                Some(session) if inspector.is_open() => session.client = Some(client.clone()),
                _ => {
                    drop(current);
                    return close(&client, REPLACED);
                }
            }
        }
        let (messages, to_client) = (inspector.listen(), client.clone());
        std::thread::spawn(move || {
            for message in messages {
                if to_client.lock().unwrap().send(Message::text(message)).is_err() {
                    return;
                }
            }
            close(&to_client, "");
        });
        let mut reader = WebSocket::from_raw_socket(ReadHalf(reader), Role::Server, None);
        loop {
            match reader.read() {
                Ok(Message::Text(text)) => {
                    if inspector.send(&text).is_err() {
                        break;
                    }
                }
                Ok(Message::Ping(data)) => {
                    let _ = client.lock().unwrap().send(Message::Pong(data));
                }
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        close(&client, "");
        if self.is_current(&inspector) {
            self.current.lock().unwrap().take();
            inspector::close(&self.device, &self.launch.app);
            if self.exit_with_client {
                exit();
            }
        }
    }
}

/// Listens on the first free port, on IPv6 as well where there is any.
fn listen() -> Result<(u16, Vec<TcpListener>)> {
    let mut port = FIRST_PORT;
    loop {
        port = adb::free_port_from(port)?;
        let bind = |host: IpAddr| TcpListener::bind((host, port));
        let first = bind(Ipv4Addr::LOCALHOST.into());
        let second = bind(Ipv6Addr::LOCALHOST.into());
        let taken = [&first, &second]
            .iter()
            .any(|l| l.as_ref().is_err_and(|e| e.kind() == ErrorKind::AddrInUse));
        if taken {
            port += 1;
            continue;
        }
        return Ok((port, std::iter::once(first?).chain(second.ok()).collect()));
    }
}

static PROXIES: Mutex<Option<HashMap<(String, String), u16>>> = Mutex::new(None);

/// The port of the app's debugger proxy, for clients that speak WebSocket.
pub fn web(device: &Device, launch: &Launch, exit_with_client: bool) -> Result<u16> {
    let key = (device.id().to_string(), launch.app.clone());
    let mut proxies = PROXIES.lock().unwrap();
    let proxies = proxies.get_or_insert_default();
    let port = match proxies.get(&key) {
        Some(port) => *port,
        None => {
            ui::info("\nSetting up debugger proxy...\nPress Ctrl + C to terminate, or disconnect.\n");
            let (port, listeners) = listen()?;
            let proxy = Arc::new(Proxy {
                device: device.clone(),
                launch: launch.clone(),
                exit_with_client,
                current: Mutex::new(None),
            });
            for listener in listeners {
                let proxy = proxy.clone();
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let proxy = proxy.clone();
                        std::thread::spawn(move || proxy.serve(stream));
                    }
                });
            }
            proxies.insert(key, port);
            port
        }
    };
    ui::info(format!("Opened localhost {port}"));
    Ok(port)
}

/// A proxy for clients that speak the app's own protocol, over a socket file.
/// Gives nothing when it is running already.
#[cfg(target_os = "macos")]
pub fn file(
    device: &Device,
    launch: &Launch,
    has_client: bool,
    exit_with_client: bool,
) -> Result<Option<std::path::PathBuf>> {
    use std::os::unix::net::UnixListener;

    static RUNNING: Mutex<Vec<(String, String)>> = Mutex::new(vec![]);
    let key = (device.id().to_string(), launch.app.clone());
    if RUNNING.lock().unwrap().contains(&key) {
        return Ok(None);
    }
    ui::info("\nSetting up proxy...\nPress Ctrl + C to terminate, or disconnect.\n");
    let dir = tempfile::Builder::new().prefix("ns-debug").tempdir()?.keep();
    let path = dir.join("inspector.sock");
    let listener = UnixListener::bind(&path)?;
    crate::cleanup::command("rm".into(), &["-rf", &dir.to_string_lossy()]);
    if !has_client {
        ui::info(format!("socket-file-location: {}", path.display()));
    }
    RUNNING.lock().unwrap().push(key.clone());
    let (device, launch) = (device.clone(), launch.clone());
    std::thread::spawn(move || {
        for mut frontend in listener.incoming().flatten() {
            ui::info("Frontend client connected.");
            let inspector = match inspector::open(&device, &launch, false) {
                Ok(inspector) => inspector,
                Err(error) => {
                    ui::warn(format!("{error:#}"));
                    continue;
                }
            };
            ui::info("Backend socket created.");
            let messages = inspector.listen();
            if let Ok(mut writer) = frontend.try_clone() {
                std::thread::spawn(move || {
                    for message in messages {
                        if writer.write_all(&inspector::framed(&message)).is_err() {
                            break;
                        }
                    }
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                });
            }
            while let Some(message) = inspector::read_message(&mut frontend) {
                if inspector.send(&message).is_err() {
                    break;
                }
            }
            let app_ended = !inspector.is_open();
            ui::info(if app_ended { "Backend socket closed" } else { "Frontend socket closed" });
            inspector::close(&device, &launch.app);
            if exit_with_client {
                exit();
            }
            if app_ended {
                break;
            }
        }
        RUNNING.lock().unwrap().retain(|k| *k != key);
    });
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_debugger_frontends_are_let_in() {
        for origin in [
            None,
            Some(""),
            Some("devtools://devtools"),
            Some("https://chrome-devtools-frontend.appspot.com"),
            Some("http://localhost:8080"),
            Some("http://[::1]:9000"),
        ] {
            assert!(is_allowed(origin), "{origin:?}");
        }
        for origin in ["https://evil.example", "null", "http://localhost.evil.example"] {
            assert!(!is_allowed(Some(origin)), "{origin}");
        }
    }
}
