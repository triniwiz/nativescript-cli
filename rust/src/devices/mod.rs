pub mod adb;
pub mod android;
pub mod avd;
pub mod genymotion;
pub mod logs;
pub mod mac;
pub mod simctl;
pub mod sourcemap;
pub mod stream;
pub mod usb;

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::ctx::Ctx;
use crate::errors::fail;
use crate::native::{Event, Job, Platform};
use crate::ui;

const NONE_FOUND: &str = "Cannot find connected devices. Reconnect any connected devices, verify that your system recognizes them, and run this command again.";
const NOT_ON_PLATFORM: &str = "Cannot resolve the specified connected device. The provided platform does not match the provided index or identifier. To list currently connected devices and verify that the specified pair of platform and index or identifier exists, run 'device'.";
const NO_SIMULATOR_HERE: &str = "You can use iOS simulator only on OS X.";
const NONE_FOUND_NO_SIMULATOR: &str =
    "Cannot find connected devices and cannot start iOS simulator on this OS.";
const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub const CONNECTED: &str = "Connected";
pub const UNREACHABLE: &str = "Unreachable";
pub const RUNNING: &str = "Running";
pub const NOT_RUNNING: &str = "Not running";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Connection {
    Usb = 1,
    Wifi = 2,
    Local = 10,
}

impl Connection {
    pub fn name(self) -> &'static str {
        match self {
            Self::Usb => "USB",
            Self::Wifi => "Wifi",
            Self::Local => "Local",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Info {
    pub identifier: Option<String>,
    pub image: Option<String>,
    pub name: String,
    pub model: String,
    pub version: Option<String>,
    pub vendor: String,
    pub platform: Platform,
    pub status: String,
    pub error_help: Option<String>,
    pub tablet: bool,
    /// How it is listed: "Device" or "Emulator".
    pub kind: &'static str,
    pub connections: Vec<Connection>,
    pub color: Option<String>,
    pub architecture: Option<String>,
}

impl Info {
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "identifier": self.identifier,
            "imageIdentifier": self.image,
            "displayName": self.name,
            "model": self.model,
            "version": self.version,
            "vendor": self.vendor,
            "platform": self.platform.title(),
            "status": self.status,
            "errorHelp": self.error_help,
            "isTablet": self.tablet,
            "type": self.kind,
            "connectionTypes": self.connections.iter().map(|c| *c as u8).collect::<Vec<_>>(),
            "color": self.color,
            "activeArchitecture": self.architecture,
        });
        let known = value.as_object_mut().unwrap();
        known.retain(|key, value| {
            !value.is_null() || matches!(key.as_str(), "identifier" | "errorHelp")
        });
        value
    }

    fn is_called(&self, name: &str) -> bool {
        self.identifier.as_deref() == Some(name) || self.name == name || self.image.as_deref() == Some(name)
    }

    pub fn is_running(&self) -> bool {
        self.status == RUNNING
    }
}

/// An app to start, and what to know about it.
#[derive(Clone, Default)]
pub struct Launch {
    pub app: String,
    pub project: Option<String>,
    pub sources: Option<Arc<sourcemap::Sources>>,
    pub wait_for_debugger: bool,
    /// Start it and leave, without following its output.
    pub only_launch: bool,
}

pub trait Host: Send + Sync {
    fn apps(&self) -> Result<Vec<String>>;
    fn install(&self, ctx: &Ctx, package: &Path, app: &str) -> Result<()>;
    fn uninstall(&self, app: &str) -> Result<()>;
    fn start(&self, launch: &Launch) -> Result<()>;
    fn stop(&self, app: &str, project: Option<&str>) -> Result<()>;
    fn restart(&self, launch: &Launch) -> Result<()> {
        self.stop(&launch.app, launch.project.as_deref())?;
        self.start(launch)
    }
    fn open_log(&self) -> Result<()>;
    fn list_files(&self, path: &str, app: &str) -> Result<Vec<String>>;
    fn read_file(&self, path: &str, app: &str) -> Result<String>;
    fn get_file(&self, path: &str, app: &str, to: &Path) -> Result<()>;
    fn put_files(&self, files: &[(PathBuf, String)], app: &str) -> Result<()>;
    fn delete_file(&self, path: &str, app: &str) -> Result<()>;
    /// Posts a Darwin notification.
    fn post(&self, _notification: &str) -> Result<()> {
        Ok(())
    }
    /// Asks the app to open its debugger's port.
    fn request_debugger(&self, app: &str) -> Result<()> {
        self.post(&format!("{app}:NativeScript.Debug.AttachRequest"))
    }
    /// Has the app reload what it shows.
    fn refresh(&self, app: &str) -> Result<()> {
        self.post(&format!("{app}:NativeScript.Debug.RefreshRequest"))
    }
    /// Shows what an app that is already running prints.
    fn follow(&self, launch: &Launch) -> Result<()>;
    fn connect(&self, port: u16) -> Result<TcpStream> {
        Ok(TcpStream::connect(("127.0.0.1", port))?)
    }
    fn adb(&self) -> Option<&adb::Adb> {
        None
    }
    /// The installed app's folder, when it is on this machine.
    fn bundle(&self, _app: &str) -> Option<PathBuf> {
        None
    }
}

#[derive(Clone)]
pub struct Device {
    pub info: Info,
    /// Runs on this machine: an emulator, a simulator or the Mac itself.
    pub emulator: bool,
    pub host: Arc<dyn Host>,
}

impl Device {
    pub fn id(&self) -> &str {
        self.info.identifier.as_deref().unwrap_or_default()
    }

    pub fn platform(&self) -> Platform {
        self.info.platform
    }

    pub fn is_connected(&self) -> bool {
        self.info.status == CONNECTED
    }

    pub fn is_mac(&self) -> bool {
        self.info.image.as_deref() == Some(mac::ALIAS)
    }

    pub fn install(&self, ctx: &Ctx, package: &Path, app: &str, job: Option<&Job>) -> Result<()> {
        let mut args = json!({ "packageFilePath": package });
        if self.platform() == Platform::Android {
            args["appIdentifier"] = app.into();
            args["buildData"] = job.map(Job::data).into();
        }
        let dir = job.map(|job| job.project.dir.as_path());
        ctx.hooked("install", dir, args, || self.host.install(ctx, package, app))
    }

    pub fn only_wifi(&self) -> bool {
        self.info.connections.iter().all(|c| *c == Connection::Wifi)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Search {
    pub platform: Option<Platform>,
    pub device: Option<String>,
    pub emulator: bool,
    /// Start an emulator when nothing suitable is attached.
    pub start_emulator: bool,
    /// Without a platform, insist on all devices being of the same one.
    pub one_platform: bool,
    /// Include what is slow to look for.
    pub everything: bool,
    pub sdk: Option<String>,
    pub timeout: Option<u64>,
}

impl Search {
    pub fn by_options(ctx: &Ctx) -> Self {
        Self {
            device: ctx.loose("device").filter(|d| !d.is_empty()),
            emulator: ctx.flag("emulator"),
            sdk: ctx.loose("sdk"),
            timeout: ctx.loose("timeout").and_then(|t| t.parse().ok()),
            ..Default::default()
        }
    }

    fn index(&self) -> Option<usize> {
        self.device.as_ref()?.parse().ok()
    }

    fn wanted(&self) -> Option<&str> {
        self.device.as_deref().filter(|_| self.index().is_none())
    }
}

pub struct Devices {
    pub search: Search,
    pub platform: Option<Platform>,
    pub all: Vec<Device>,
    /// The one asked for with `--device`.
    pub chosen: Option<String>,
}

fn scan(ctx: &Ctx, search: &Search) -> Vec<Device> {
    let wants = |apple: bool| search.platform.is_none_or(|p| p.is_apple() == apple);
    let mac = mac::location(ctx.project().ok());
    let library = usb::library(ctx);
    let settled = AtomicBool::new(false);
    let notice = |found: Result<Vec<Device>>| {
        if let (Ok(devices), Some(wanted)) = (&found, search.wanted())
            && devices.iter().any(|d| d.info.is_called(wanted))
        {
            settled.store(true, Ordering::Relaxed);
        }
        found
    };
    let nothing = || Ok(vec![]);
    let found = std::thread::scope(|scope| {
        let usb = scope.spawn(|| {
            let wanted = wants(true) && !(search.platform.is_some() && search.emulator);
            if wanted { usb::devices(&library, search, &settled) } else { nothing() }
        });
        let android =
            scope.spawn(|| notice(if wants(false) { android::devices() } else { nothing() }));
        let simulators =
            scope.spawn(|| notice(if wants(true) { simctl::running() } else { nothing() }));
        let mac = scope.spawn(|| {
            let ios = search.platform.is_none_or(|p| p == Platform::Ios);
            notice(if ios && !search.emulator { mac::device(search, mac) } else { nothing() })
        });
        [usb, android, simulators, mac].map(|scan| scan.join())
    });
    let mut devices = vec![];
    for found in found.into_iter().flatten() {
        match found {
            Ok(found) => devices.extend(found),
            Err(error) => ui::trace(format!("Error while checking for devices. {error:#}")),
        }
    }
    devices
}

impl Devices {
    pub fn find(ctx: &Ctx, search: Search) -> Result<Self> {
        if !ctx.flag("json") {
            ui::info("Searching for devices...");
        }
        if search.start_emulator && search.device.is_some() && search.emulator {
            return Err(fail(
                "--device and --emulator are incompatible options.\n\t\t\tIf you are trying to run on specific emulator, use \"ns run --device <DeviceID>",
            ));
        }
        let mut devices = Self {
            platform: search.platform,
            all: scan(ctx, &search),
            chosen: None,
            search,
        };
        if let Some(platform) = devices.platform.filter(|_| devices.search.start_emulator) {
            if devices.search.device.is_none()
                && devices.all.is_empty()
                && platform.is_apple()
                && !cfg!(target_os = "macos")
            {
                return Err(fail(NONE_FOUND_NO_SIMULATOR));
            }
            if devices.needs_emulator(platform) {
                start_emulator(ctx, platform, &devices.search)
                    .map_err(|error| start_failure(&error, platform))?;
                devices.all = scan(ctx, &devices.search);
            }
        }
        devices.settle()?;
        Ok(devices)
    }

    /// The attached device with this identifier, looked for in silence.
    pub fn attached(ctx: &Ctx, platform: Option<Platform>, id: &str) -> Result<Device> {
        let search = Search {
            platform,
            device: Some(id.into()),
            ..Default::default()
        };
        let all = scan(ctx, &search);
        let devices = Self { search, platform, all, chosen: None };
        devices.get(id).cloned()
    }

    fn needs_emulator(&self, platform: Platform) -> bool {
        if let Some(wanted) = self.search.wanted() {
            return !self.all.iter().any(|d| d.info.is_called(wanted));
        }
        if self.search.device.is_some() {
            return false;
        }
        self.all.is_empty()
            || (matches!(platform, Platform::Visionos | Platform::Tvos)
                && !self.all.iter().any(|d| d.platform() == platform))
            || (self.search.emulator && !self.all.iter().any(|d| d.emulator))
    }

    fn settle(&mut self) -> Result<()> {
        if let Some(wanted) = &self.search.device {
            let device = self.get(wanted)?.clone();
            match self.platform {
                Some(platform) if device.platform() != platform => {
                    return Err(fail(NOT_ON_PLATFORM));
                }
                Some(_) => ui::warn(
                    "Your application will be deployed only on the device specified by the provided index or identifier.",
                ),
                None => self.platform = Some(device.platform()),
            }
            self.chosen = Some(device.id().into());
        } else if self.platform.is_none() && self.search.one_platform {
            let mut platforms: Vec<Platform> = vec![];
            for device in &self.all {
                if !platforms.contains(&device.platform()) {
                    platforms.push(device.platform());
                }
            }
            match platforms[..] {
                [] => return Err(fail(NONE_FOUND)),
                [only] => self.platform = Some(only),
                _ => {
                    let names: Vec<_> = platforms.iter().map(|p| p.title()).collect();
                    return Err(fail(format!(
                        "Multiple device platforms detected ({}). Specify platform or device on command line.",
                        ui::list_of_names(&names, "and")
                    )));
                }
            }
        }
        if !cfg!(target_os = "macos") && self.platform == Some(Platform::Ios) && self.search.emulator {
            return Err(fail(NO_SIMULATOR_HERE));
        }
        Ok(())
    }

    pub fn get(&self, wanted: &str) -> Result<&Device> {
        if let Some(device) = self.all.iter().find(|d| d.info.is_called(wanted)) {
            return Ok(device);
        }
        if let Ok(index) = wanted.parse::<usize>() {
            return index
                .checked_sub(1)
                .and_then(|i| self.all.get(i))
                .ok_or_else(|| {
                    fail(format!(
                        "Could not find device by specified index {index}. To list currently connected devices and verify that the specified index exists, run 'ns device'."
                    ))
                });
        }
        Err(fail(format!(
            "Could not find device by specified identifier '{wanted}'. To list currently connected devices and verify that the specified identifier exists, run 'ns device'."
        )))
    }

    pub fn count(&self) -> usize {
        if self.chosen.is_some() { 1 } else { self.all.len() }
    }

    /// The devices a command acts on, grouped by platform.
    pub fn targets(&self) -> Vec<Device> {
        if let Some(chosen) = &self.chosen {
            return self.all.iter().filter(|d| d.id() == chosen).cloned().collect();
        }
        let mut targets: Vec<Device> = self
            .all
            .iter()
            .filter(|d| !self.search.emulator || d.emulator)
            .filter(|d| self.platform.is_none_or(|p| p == d.platform()))
            .cloned()
            .collect();
        targets.sort_by_key(|d| d.platform().title());
        targets
    }

    /// Runs on every target, and reports all failures together.
    pub fn each(&self, mut action: impl FnMut(&Device) -> Result<()>) -> Result<()> {
        let failures: Vec<String> = self
            .targets()
            .iter()
            .filter_map(|device| Some(format!("{:#}", action(device).err()?)))
            .collect();
        match &failures[..] {
            [] => Ok(()),
            [only] => Err(fail(only)),
            all => Err(fail(format!("Multiple errors were thrown:\n{}", all.join("\n")))),
        }
    }

    /// Looks again; the devices that stayed keep their connections. Gives what came and what went.
    pub fn refresh(&mut self, ctx: &Ctx) -> (Vec<Device>, Vec<Device>) {
        let now = scan(ctx, &self.search);
        let same = |a: &Device, b: &Device| a.id() == b.id() && a.info.status == b.info.status;
        let (kept, lost): (Vec<_>, Vec<_>) = std::mem::take(&mut self.all)
            .into_iter()
            .partition(|old| now.iter().any(|new| same(old, new)));
        let found: Vec<Device> =
            now.into_iter().filter(|new| !kept.iter().any(|old| same(old, new))).collect();
        self.all = kept.into_iter().chain(found.iter().cloned()).collect();
        (found, lost)
    }

    /// The device to debug on, asking when there is a choice.
    pub fn pick(&self, only_devices: bool, only_emulators: bool) -> Result<Device> {
        if only_devices && only_emulators {
            return Err(fail(
                "The options --for-device and --emulator cannot be used simultaneously. Please use only one of them.",
            ));
        }
        if let Some(chosen) = &self.chosen {
            return self.get(chosen).cloned();
        }
        let mut suitable: Vec<&Device> = self
            .all
            .iter()
            .filter(|d| d.is_connected() && self.platform.is_none_or(|p| p == d.platform()))
            .filter(|d| if only_emulators { d.emulator } else { !(only_devices && d.emulator) })
            .collect();
        match suitable[..] {
            [] => Err(fail("Unable to find device or emulator for specified options.")),
            [only] => Ok(only.clone()),
            _ if ui::is_interactive() => {
                let names: Vec<String> =
                    suitable.iter().map(|d| format!("{} - {}", d.id(), d.info.name)).collect();
                Ok(suitable[ui::select("Select device for debugging", &names)?].clone())
            }
            _ => {
                suitable.sort_by(|a, b| (a.emulator, &a.info.version).cmp(&(b.emulator, &b.info.version)));
                let device = suitable[suitable.len() - 1];
                ui::warn(format!(
                    "Multiple devices/emulators found. Starting debugger on {}. If you want to debug on specific device/emulator, you can specify it with --device option.",
                    device.id()
                ));
                Ok(device.clone())
            }
        }
    }
}

/// Reports whenever the set of attached devices changes.
pub fn watch(platform: Option<Platform>, events: Sender<Event>) {
    let attached = move || {
        let mut now: Vec<(String, String)> = vec![];
        if platform.is_none_or(|p| p == Platform::Android) {
            now.extend(adb::attached().unwrap_or_default());
        }
        if platform.is_none_or(Platform::is_apple) {
            now.extend(simctl::booted().into_iter().map(|id| (id, String::new())));
            now.extend(usb::present().into_iter().map(|id| (id, String::new())));
        }
        now.sort();
        now
    };
    std::thread::spawn(move || {
        let mut before = attached();
        loop {
            std::thread::sleep(POLL_INTERVAL);
            let now = attached();
            if now != before {
                before = now;
                if events.send(Event::DevicesChanged).is_err() {
                    return;
                }
            }
        }
    });
}

/// Every emulator or simulator that could be started, and what went wrong looking for them.
pub fn images(platform: Option<Platform>) -> (Vec<Info>, Vec<String>) {
    let mut found = vec![];
    let mut errors = vec![];
    if cfg!(target_os = "macos") && platform.is_none_or(Platform::is_apple) {
        match simctl::images() {
            Ok(simulators) => found.extend(
                simulators
                    .into_iter()
                    .filter(|s| platform.is_none_or(|p| p == Platform::Ios || p == s.platform)),
            ),
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    if platform.is_none_or(|p| p == Platform::Android) {
        let (emulators, problems) = avd::images();
        found.extend(emulators);
        errors.extend(problems);
    }
    (found, errors)
}

fn start_emulator(ctx: &Ctx, platform: Platform, search: &Search) -> Result<()> {
    match platform {
        Platform::Android => avd::start(ctx, search.device.as_deref(), search.timeout),
        _ => simctl::start(platform, search.device.as_deref(), search.sdk.as_deref()),
    }
}

fn start_failure(error: &anyhow::Error, platform: Platform) -> anyhow::Error {
    let kind = if platform.is_apple() { "Simulator" } else { "Emulator" };
    fail(format!(
        "Cannot find connected devices.\n{kind} start failed with: {error:#}\nTo list currently connected devices and verify that the specified identifier exists, run 'ns device'.\nTo list available {} images, run 'ns device <Platform> --available-devices'.",
        kind.to_lowercase()
    ))
}

/// The attached iPhones and iPads.
pub fn connected_ios(ctx: &Ctx) -> Vec<String> {
    let search = Search { platform: Some(Platform::Ios), ..Default::default() };
    usb::devices(&usb::library(ctx), &search, &AtomicBool::new(false))
        .unwrap_or_default()
        .iter()
        .map(|d| d.id().to_string())
        .collect()
}
