//! iPhones, iPads and other Apple devices, through the ios-device-lib program.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Value, json};

use super::logs::{self, Entry};
use super::simctl::{attach_debugger, detach_debugger};
use super::{Connection, Device, Host, Info, Launch, Search, UNREACHABLE};
use crate::cleanup;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::native::Platform;
use crate::packages;
use crate::proc::run;
use crate::ui;

const PACKAGE: &str = "ios-device-lib";
const VERSION: &str = "0.10.0";
const PATH_VARIABLE: &str = "NS_IOS_DEVICE_LIB_PATH";
const SHORTEST_SCAN: Duration = Duration::from_secs(2);
const LONGEST_SCAN: Duration = Duration::from_secs(6);
const NOTIFICATION_PATIENCE: u64 = 9;
const NO_SUCH_FILE: i64 = 8;

pub struct Library {
    folder: PathBuf,
    disk_image: Option<String>,
}

pub fn library(ctx: &Ctx) -> Library {
    Library {
        folder: ctx.profile_dir().join(PACKAGE).join(VERSION),
        disk_image: ctx.string("ddi").map(Into::into),
    }
}

impl Library {
    fn program(&self) -> Result<PathBuf> {
        if let Some(custom) = std::env::var_os(PATH_VARIABLE).filter(|p| !p.is_empty()) {
            return Ok(custom.into());
        }
        let program = self.folder.join("bin/darwin/ios-device-lib");
        if !program.exists() {
            let status = ui::Status { silent: false };
            let spinner = status.spin(&format!("Downloading {PACKAGE} {VERSION}"));
            let result = packages::extract(&format!("{PACKAGE}@{VERSION}"), &self.folder);
            drop(spinner);
            result?;
        }
        Ok(program)
    }
}

type OnMessage = Box<dyn Fn(Value) + Send>;

enum Waiting {
    Once(Sender<Value>),
    Always(OnMessage),
}

struct Call {
    device: String,
    waiting: Waiting,
}

#[derive(Default)]
struct State {
    calls: HashMap<String, Call>,
    devices: IndexMap<String, Value>,
    last_id: u64,
}

struct Client {
    input: Mutex<ChildStdin>,
    state: Mutex<State>,
    started: Instant,
    disk_image: Option<String>,
}

static CLIENT: LazyLock<Mutex<Option<Arc<Client>>>> = LazyLock::new(Default::default);

fn read_message(stream: &mut impl Read) -> Option<Value> {
    let mut length = [0; 4];
    stream.read_exact(&mut length).ok()?;
    let mut body = vec![0; u32::from_be_bytes(length) as usize];
    stream.read_exact(&mut body).ok()?;
    Some(serde_json::from_slice(&body).unwrap_or(Value::Null))
}

impl Client {
    fn get(library: &Library) -> Result<Arc<Self>> {
        let mut client = CLIENT.lock().unwrap();
        if let Some(client) = &*client {
            return Ok(client.clone());
        }
        let mut child = run(library.program()?)
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        cleanup::kill(child.id());
        let mut output = std::io::BufReader::new(child.stdout.take().expect("stdout is piped"));
        let new = Arc::new(Self {
            input: Mutex::new(child.stdin.take().expect("stdin is piped")),
            state: Default::default(),
            started: Instant::now(),
            disk_image: library.disk_image.clone(),
        });
        let reader = new.clone();
        std::thread::spawn(move || {
            while let Some(message) = read_message(&mut output) {
                reader.receive(message);
            }
            let _ = child.wait();
            cleanup::keep(child.id());
            reader.state().calls.clear();
            CLIENT.lock().unwrap().take();
        });
        *client = Some(new.clone());
        Ok(new)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn receive(&self, message: Value) {
        let mut state = self.state();
        let Some(event) = message["event"].as_str() else {
            let id = message["id"].as_str().unwrap_or_default();
            match state.calls.remove(id) {
                Some(Call { waiting: Waiting::Once(answer), .. }) => drop(answer.send(message)),
                Some(call @ Call { waiting: Waiting::Always(_), .. }) => {
                    let Waiting::Always(each) = &call.waiting else { return };
                    each(message.clone());
                    state.calls.insert(id.into(), call);
                }
                None => {}
            }
            return;
        };
        let device = message["deviceId"].as_str().unwrap_or_default().to_string();
        match event {
            "deviceFound" | "deviceUpdated" | "deviceTrusted" => {
                state.devices.insert(device, message);
            }
            "deviceLost" => {
                state.devices.shift_remove(&device);
                state.calls.retain(|_, call| call.device != device);
            }
            _ => {}
        }
    }

    fn send(&self, device: &str, method: &str, args: Value, waiting: Waiting) -> Result<()> {
        let mut state = self.state();
        state.last_id += 1;
        let id = format!("{}-{}", std::process::id(), state.last_id);
        let call = json!({"methods": [{"id": id, "name": method, "args": args}]});
        state.calls.insert(id, Call { device: device.into(), waiting });
        drop(state);
        let mut input = self.input.lock().unwrap();
        input.write_all(format!("{call}\n").as_bytes())?;
        Ok(input.flush()?)
    }

    fn call(&self, device: &str, method: &str, args: Value) -> Result<Value, Failure> {
        let (answer, answers) = channel();
        self.send(device, method, args, Waiting::Once(answer))
            .map_err(|e| Failure { code: 0, message: format!("{e:#}") })?;
        let message = answers.recv().map_err(|_| Failure {
            code: 0,
            message: format!("Device {device} lost during operation {method}"),
        })?;
        match &message["error"] {
            Value::Null => Ok(message),
            error => Err(Failure {
                code: error["code"].as_i64().unwrap_or_default(),
                message: error["message"].as_str().unwrap_or("Unknown error").into(),
            }),
        }
    }
}

#[derive(Debug)]
struct Failure {
    code: i64,
    message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// The attached devices seen so far, without starting to look for them.
pub fn present() -> Vec<String> {
    let client = CLIENT.lock().unwrap().clone();
    client.map(|c| c.state().devices.keys().cloned().collect()).unwrap_or_default()
}

/// Looks for a while, or until `found_elsewhere` says the wanted device is another kind of device.
pub fn devices(
    library: &Library,
    search: &Search,
    found_elsewhere: &AtomicBool,
) -> Result<Vec<Device>> {
    if !cfg!(target_os = "macos") {
        return Ok(vec![]);
    }
    let client = Client::get(library)?;
    let wanted = search.device.as_deref().filter(|d| d.parse::<usize>().is_err());
    loop {
        let waited = client.started.elapsed();
        let found = {
            let state = client.state();
            match wanted {
                Some(wanted) => state.devices.values().any(|d| describe(d).is_called(wanted)),
                None => {
                    !state.devices.is_empty() && !search.everything && waited >= SHORTEST_SCAN
                }
            }
        };
        if found || waited >= LONGEST_SCAN || found_elsewhere.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let state = client.state();
    Ok(state
        .devices
        .values()
        .map(|found| {
            let info = describe(found);
            let id = info.identifier.clone().unwrap_or_default();
            let host = Arc::new(Attached { id, client: client.clone() });
            Device { info, emulator: false, host }
        })
        .collect())
}

fn architecture(product: &str) -> Option<String> {
    let product = product.trim().to_lowercase();
    let major: u32 =
        Regex::new(r"(\d+),\d+").unwrap().captures(&product)?[1].parse().unwrap_or_default();
    let modern = match product.as_str() {
        p if p.starts_with("iphone") => major >= 6,
        p if p.starts_with("ipad") => major >= 4,
        p if p.starts_with("ipod") => major >= 7,
        p => p.starts_with("realitydevice") || p.starts_with("appletv"),
    };
    Some(if modern { "arm64" } else { "armv7" }.into())
}

fn product_name(product: &str) -> Option<&'static str> {
    include_str!("../../assets/apple-products.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(id, _)| *id == product)
        .map(|(_, name)| name)
}

fn describe(device: &Value) -> Info {
    let text = |name: &str| device[name].as_str().map(String::from);
    let id = text("deviceId").unwrap_or_default();
    let product = text("productType").unwrap_or_default();
    let status = text("status").unwrap_or_else(|| UNREACHABLE.into());
    let name = text("deviceName").unwrap_or_default();
    let lower = product.to_lowercase();
    let connections = [
        ("isUSBConnected", Connection::Usb),
        ("isWiFiConnected", Connection::Wifi),
    ];
    let is_set = |value: &Value| value.as_bool().unwrap_or_else(|| value.as_i64() == Some(1));
    Info {
        name: product_name(&name).map(Into::into).unwrap_or(name),
        model: product_name(&product).unwrap_or_default().into(),
        version: text("productVersion"),
        vendor: "Apple".into(),
        platform: match () {
            _ if lower.starts_with("realitydevice") => Platform::Visionos,
            _ if lower.starts_with("appletv") => Platform::Tvos,
            _ => Platform::Ios,
        },
        error_help: (status == UNREACHABLE).then(|| format!("Device {id} is {UNREACHABLE}")),
        status,
        identifier: Some(id),
        image: None,
        tablet: lower.contains("ipad"),
        kind: "Device",
        connections: connections
            .iter()
            .filter(|(key, _)| is_set(&device[key]))
            .map(|(_, connection)| *connection)
            .collect(),
        color: text("deviceColor"),
        architecture: architecture(&product),
    }
}

struct Attached {
    id: String,
    client: Arc<Client>,
}

impl Attached {
    fn call(&self, method: &str, args: Value) -> Result<Value, Failure> {
        self.client.call(&self.id, method, args)
    }

    fn debugger_key(&self, app: &str) -> String {
        format!("{} {app}", self.id)
    }

    fn follow_syslog(client: &Client, id: &str) -> Result<()> {
        let device = id.to_string();
        let print = move |message: Value| {
            for line in message["message"].as_str().unwrap_or_default().lines() {
                logs::syslog(&device, line);
            }
        };
        client.send(id, "log", json!([id]), Waiting::Always(Box::new(print)))
    }

    fn launch(&self, launch: &Launch) -> Result<()> {
        let app = &launch.app;
        detach_debugger(&self.debugger_key(app));
        let answer = self.call(
            "start",
            json!([{
                "deviceId": self.id,
                "appId": app,
                "ddi": self.client.disk_image,
                "waitForDebugger": launch.wait_for_debugger.to_string(),
            }]),
        )?;
        let pid = &answer["pid"];
        let pid = pid.as_i64().or_else(|| pid.as_str()?.parse().ok()).filter(|pid| *pid > 0);
        if let Some(pid) = pid.filter(|_| launch.wait_for_debugger) {
            let script = format!(
                "device select {}\ndevice process attach -p {pid}\nprocess continue\n",
                self.id
            );
            attach_debugger(self.debugger_key(app), run("xcrun").arg("lldb").command(), &script)?;
        }
        Ok(())
    }

    fn notify(&self, name: &str, command: &str) -> Result<Value, Failure> {
        let answer = self.call(
            "postNotification",
            json!([{"deviceId": self.id, "commandType": command, "notificationName": name}]),
        )?;
        Ok(answer["response"].clone())
    }
}

impl Attached {
    /// Posts a request to the app and waits until it confirms.
    fn ask(&self, app: &str, request: &str, confirmation: &str) -> Result<()> {
        let named = |name: &str| format!("{app}:NativeScript.Debug.{name}");
        let ask = || -> Result<(), Failure> {
            let socket = self.notify(&named(confirmation), "ObserveNotification")?;
            let socket = socket.as_i64().or_else(|| socket.as_str()?.parse().ok());
            let (answer, answers) = channel();
            let args = json!([{
                "deviceId": self.id,
                "socket": socket,
                "timeout": NOTIFICATION_PATIENCE,
                "responseCommandType": "RelayNotification",
                "responsePropertyName": "Name",
            }]);
            let lost = |message: String| Failure { code: 0, message };
            self.client
                .send(&self.id, "awaitNotificationResponse", args, Waiting::Once(answer))
                .map_err(|e| lost(format!("{e:#}")))?;
            self.notify(&named(request), "PostNotification")?;
            let message = answers.recv().map_err(|_| lost("The device is gone.".into()))?;
            match message["error"].is_null() {
                true => Ok(()),
                false => Err(lost(message["error"]["message"].to_string())),
            }
        };
        ask().map_err(|error| {
            ui::trace(error.to_string());
            fail(format!(
                "The application {app} does not appear to be running on {} or is not built with debugging enabled. Try starting the application manually.",
                self.id
            ))
        })
    }
}

static FOLLOWED: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Default::default);

impl Host for Attached {
    fn apps(&self) -> Result<Vec<String>> {
        let answer = self.call("apps", json!([self.id]))?;
        let mut apps: Vec<String> = answer["response"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|app| Some(app["CFBundleIdentifier"].as_str()?.to_string()))
            .collect();
        apps.sort_by_key(|app| app.to_lowercase());
        Ok(apps)
    }

    fn install(&self, _: &Ctx, package: &Path, _: &str) -> Result<()> {
        self.call("install", json!([package, [self.id]])).map(drop).map_err(|error| {
            fail(format!(
                "Failed to install {} on device with identifier {}. Error is: {error}",
                package.display(),
                self.id
            ))
        })
    }

    fn uninstall(&self, app: &str) -> Result<()> {
        if self.call("uninstall", json!([app, [self.id]])).is_err() {
            ui::warn(format!("Failed to uninstall {app} on device with identifier {}", self.id));
        }
        Ok(())
    }

    fn follow(&self, launch: &Launch) -> Result<()> {
        logs::set_app(&self.id, &launch.app, launch.project.as_deref(), launch.sources.clone());
        if launch.only_launch { Ok(()) } else { self.open_log() }
    }

    fn start(&self, launch: &Launch) -> Result<()> {
        let app = &launch.app;
        let installed = self.apps()?;
        if !installed.contains(app) {
            return Err(fail(format!(
                "Invalid application id: {app}. All available application ids are: \n{} ",
                installed.join("\n")
            )));
        }
        self.follow(launch)?;
        self.launch(launch)?;
        ui::info(format!("Successfully run application {app} on device with ID {}.", self.id));
        Ok(())
    }

    fn stop(&self, app: &str, _: Option<&str>) -> Result<()> {
        detach_debugger(&self.debugger_key(app));
        let args = 
            json!([{"deviceId": self.id, "appId": app, "ddi": self.client.disk_image}]);
        if self.call("stop", args.clone()).is_err() {
            self.call("stop", args)?;
        }
        Ok(())
    }

    fn restart(&self, launch: &Launch) -> Result<()> {
        self.follow(launch)?;
        let restarted = self.stop(&launch.app, None).and_then(|()| self.launch(launch));
        if restarted.is_err() {
            self.post(&format!("{}:NativeScript.LiveSync.RestartApplication", launch.app))?;
        }
        restarted
    }

    fn open_log(&self) -> Result<()> {
        let mut followed = FOLLOWED.lock().unwrap();
        if followed.contains(&self.id) {
            return Ok(());
        }
        followed.push(self.id.clone());
        let Some(process) = logs::project_of(&self.id) else {
            return Self::follow_syslog(&self.client, &self.id);
        };
        let (client, id) = (self.client.clone(), self.id.clone());
        let failed = Mutex::new(false);
        let print = move |message: Value| {
            let mut failed = failed.lock().unwrap();
            if *failed {
                return;
            }
            if !message["error"].is_null() {
                *failed = true;
                let (client, id) = (client.clone(), id.clone());
                std::thread::spawn(move || Self::follow_syslog(&client, &id));
                return;
            }
            logs::entry(&id, entry(&message["entry"]));
        };
        self.client.send(
            &self.id,
            "logStream",
            json!([{"deviceId": self.id, "processName": process}]),
            Waiting::Always(Box::new(print)),
        )
    }

    fn list_files(&self, path: &str, app: &str) -> Result<Vec<String>> {
        let path = if path.is_empty() { "." } else { path };
        let args = json!([{"deviceId": self.id, "path": path, "appId": app}]);
        let answer = self.call("list", args)?;
        let entries = answer["response"].as_array().into_iter().flatten();
        Ok(entries.filter_map(|e| Some(e.as_str()?.to_string())).collect())
    }

    fn read_file(&self, path: &str, app: &str) -> Result<String> {
        let args = json!([{"deviceId": self.id, "path": path, "appId": app}]);
        let answer = self.call("read", args)?;
        Ok(answer["response"].as_str().unwrap_or_default().into())
    }

    fn get_file(&self, path: &str, app: &str, to: &Path) -> Result<()> {
        let args =
            json!([{"deviceId": self.id, "source": path, "destination": to, "appId": app}]);
        Ok(self.call("download", args).map(drop)?)
    }

    fn put_files(&self, files: &[(PathBuf, String)], app: &str) -> Result<()> {
        let files: Vec<Value> = files
            .iter()
            .map(|(local, remote)| json!({"source": local, "destination": remote}))
            .collect();
        let args = json!([{"deviceId": self.id, "appId": app, "files": files}]);
        Ok(self.call("upload", args).map(drop)?)
    }

    fn delete_file(&self, path: &str, app: &str) -> Result<()> {
        let args = json!([{"deviceId": self.id, "destination": path, "appId": app}]);
        if let Err(error) = self.call("delete", args)
            && error.code != NO_SUCH_FILE
        {
            ui::warn(format!("Cannot delete file: {path}. Reason: {error}"));
        }
        Ok(())
    }

    fn post(&self, notification: &str) -> Result<()> {
        Ok(self.notify(notification, "PostNotification").map(drop)?)
    }

    fn request_debugger(&self, app: &str) -> Result<()> {
        self.ask(app, "AttachRequest", "ReadyForAttach")
    }

    fn refresh(&self, app: &str) -> Result<()> {
        self.ask(app, "RefreshRequest", "AppRefreshStarted")
    }

    fn connect(&self, port: u16) -> Result<TcpStream> {
        let answer = self.call("connectToPort", json!([{"deviceId": self.id, "port": port}]))?;
        let host = answer["host"].as_str().unwrap_or("127.0.0.1").to_string();
        let port = &answer["port"];
        let port = port
            .as_u64()
            .or_else(|| port.as_str()?.parse().ok())
            .ok_or_else(|| anyhow!("Unable to connect to port {port} of the device."))?;
        Ok(TcpStream::connect((host.as_str(), port as u16))?)
    }
}

fn entry(value: &Value) -> Entry {
    let text = |name: &str| value[name].as_str().unwrap_or_default().to_string();
    Entry {
        pid: value["pid"].as_u64().unwrap_or_default(),
        process: text("process"),
        image: text("image"),
        level: text("level"),
        message: text("message"),
        subsystem: text("subsystem"),
        category: text("category"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::CONNECTED;

    #[test]
    fn messages_carry_their_length() {
        let mut stream = &b"\0\0\0\x08{\"a\": 1}\0\0\0\x02{}\0\0"[..];
        assert_eq!(read_message(&mut stream), Some(json!({"a": 1})));
        assert_eq!(read_message(&mut stream), Some(json!({})));
        assert_eq!(read_message(&mut stream), None);
    }

    #[test]
    fn devices_are_described_by_their_product() {
        let info = describe(&json!({
            "deviceId": "1f",
            "productType": "iPad4,1",
            "deviceName": "Work",
            "productVersion": "12.5",
            "status": CONNECTED,
            "isUSBConnected": 1,
            "isWiFiConnected": false,
        }));
        assert_eq!((info.name.as_str(), info.model.as_str()), ("Work", "iPad Air (Wi-Fi)"));
        assert_eq!(info.connections, [Connection::Usb]);
        assert_eq!(info.architecture.as_deref(), Some("arm64"));
        assert!(info.tablet && info.error_help.is_none());
        let info = describe(&json!({"deviceId": "2", "productType": "AppleTV11,1"}));
        assert_eq!(info.platform, Platform::Tvos);
        assert_eq!(info.error_help.as_deref(), Some("Device 2 is Unreachable"));
    }
}
