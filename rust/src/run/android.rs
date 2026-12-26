use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use serde_json::{Map, Value};

use super::files::{self, Local};
use super::socket::Socket;
use super::sync::{Order, PATIENCE, Synced, Syncer, is_fast};
use crate::devices::adb;
use crate::devices::android::TEMPORARY;
use crate::devices::{Device, Launch};
use crate::errors::fail;
use crate::fsx;
use crate::native::hashes;
use crate::ui;

const NOT_RUNNING: &str = "This issue may be caused by:
	* crash at startup (try `ns debug android --debug-brk` to check why it crashes)
	* different application identifier in your package.json and in your gradle files (check your identifier in `package.json` and in all *.gradle files in your App_Resources directory)
	* device is locked
	* manual closing of the application";

pub const DEV_SERVER_FILE: &str = "dev-server.json";

fn hashes_path(app: &str) -> String {
    format!("{TEMPORARY}/{app}/hashes")
}

/// Tells the app to wait for files before it starts.
fn in_progress_path(app: &str) -> String {
    format!("{TEMPORARY}/{app}-livesync-in-progress")
}

pub fn write_file(device: &Device, app: &str, path: &str, contents: &str) -> Result<()> {
    let local = tempfile::Builder::new().prefix("sync").tempdir()?;
    let local = local.path().join(path.rsplit('/').next().unwrap_or(path));
    fsx::write(&local, contents)?;
    device.host.put_files(&[(local, path.into())], app)
}

pub fn write_hashes(device: &Device, app: &str, hashes: Map<String, Value>) -> Result<()> {
    write_file(device, app, &hashes_path(app), &Value::Object(hashes).to_string())
}

fn read_hashes(device: &Device, app: &str) -> Option<Map<String, Value>> {
    let text = device.host.read_file(&hashes_path(app), app).ok()?;
    serde_json::from_str(&text).ok()
}

/// Talks to the runtime inside the app.
#[derive(Default)]
pub struct Android {
    socket: Option<Socket>,
    lasting: bool,
}

impl Android {
    fn connect(&mut self, order: &Order) -> Result<()> {
        if self.socket.as_ref().is_some_and(Socket::is_open) {
            return Ok(());
        }
        self.socket = None;
        let app = &order.launch.app;
        let adb = order.device.host.adb().ok_or_else(|| anyhow!("The device has no adb."))?;
        let port = adb.forward(&format!("{app}-livesync"), adb::free_port)?;
        match Socket::connect(port, &order.job.bundle_dir(), order.patience) {
            Ok(socket) => {
                self.lasting = socket.is_lasting();
                self.socket = Some(socket);
                Ok(())
            }
            Err(error) => {
                if adb.pid(app)?.is_some() {
                    return Err(error);
                }
                ui::info(ui::yellow(&format!(
                    "Application {app} is not running on device {}.",
                    order.device.id()
                )));
                ui::info(ui::cyan(NOT_RUNNING));
                Err(fail(format!("Application {app} is not running")))
            }
        }
    }

    fn socket(&mut self) -> Result<&mut Socket> {
        self.socket.as_mut().ok_or_else(|| fail("No socket connection available."))
    }

    fn begin(&mut self, order: &Order) -> Result<()> {
        if self.socket.as_ref().is_some_and(Socket::is_open) {
            return Ok(());
        }
        let app = &order.launch.app;
        let start = |this: &mut Self| {
            write_file(order.device, app, &in_progress_path(app), "")?;
            order.device.host.start(&Launch {
                app: app.clone(),
                project: order.launch.project.clone(),
                only_launch: true,
                ..Default::default()
            })?;
            this.connect(order)
        };
        start(self).inspect_err(|_| {
            let _ = order.device.host.delete_file(&in_progress_path(app), app);
        })
    }

    fn sync(&mut self, order: &Order, synced: &Synced) -> Result<bool> {
        let refresh = !synced.full
            && !(order.job.hmr && order.job.project.bundler() == "vite")
            && is_fast(order.job, &synced.files);
        let app = &order.launch.app;
        let origin = order.origin.as_ref().filter(|_| synced.full);
        if let Some(origin) = origin {
            self.socket()?.send(DEV_SERVER_FILE, origin.as_bytes())?;
        }
        let answer = match synced.files.is_empty() && origin.is_none() {
            true => Ok(true),
            false => self.socket()?.sync(refresh),
        };
        order.device.host.delete_file(&in_progress_path(app), app)?;
        answer
    }

    fn finish(&mut self, order: &Order, mut synced: Synced) -> Result<Synced> {
        let answer = self.sync(order, &synced);
        if answer.is_err() || !self.lasting {
            self.socket = None;
        }
        synced.refreshed = answer?;
        Ok(synced)
    }

    fn send(&mut self, files: &[Local]) -> Result<()> {
        let socket = self.socket()?;
        files.iter().filter(|f| f.path.is_file()).try_for_each(|f| socket.send_file(&f.path))
    }
}

fn hashes_of(files: &[Local]) -> Map<String, Value> {
    let files: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
    hashes(&files)
}

impl Syncer for Android {
    fn everything(&mut self, order: &Order) -> Result<Synced> {
        self.begin(order)?;
        let (device, app) = (order.device, &order.launch.app);
        let mut files = files::everything(order.job);
        let current = hashes_of(&files);
        if order.force {
            device.host.delete_file(&hashes_path(app), app)?;
            let socket = self.socket()?;
            for file in fsx::files(&order.job.bundle_dir()) {
                socket.send_file(&file)?;
            }
        } else {
            let known = read_hashes(device, app).unwrap_or_default();
            files.retain(|f| {
                let path = f.path.to_string_lossy();
                current.get(&*path).is_some_and(|hash| known.get(&*path) != Some(hash))
            });
            let socket = self.socket()?;
            for stale in known.keys().map(Path::new) {
                if stale.starts_with(order.job.bundle_dir()) && !stale.exists() {
                    socket.remove(stale)?;
                }
            }
            self.send(&files)?;
        }
        write_hashes(device, app, current)?;
        files::report(&files, device.id());
        self.finish(order, Synced { files, full: true, refreshed: false })
    }

    fn changes(&mut self, order: &Order, files: &[PathBuf], removed: &[PathBuf]) -> Result<Synced> {
        self.begin(order)?;
        let (device, app) = (order.device, &order.launch.app);
        let existing: Vec<PathBuf> = files.iter().filter(|f| f.exists()).cloned().collect();
        let mut files = vec![];
        if !existing.is_empty() {
            files = files::some(order.job, &existing);
            self.send(&files)?;
            let mut known = read_hashes(device, app).unwrap_or_default();
            known.extend(hashes_of(&files));
            write_hashes(device, app, known)?;
            files::report(&files, device.id());
        }
        if !removed.is_empty() {
            let socket = self.socket()?;
            let gone = files::some(order.job, removed);
            gone.iter().try_for_each(|file| socket.remove(&file.path))?;
            if let Some(mut known) = read_hashes(device, app) {
                known.retain(|path, _| !gone.iter().any(|f| f.path.to_string_lossy() == *path));
                write_hashes(device, app, known)?;
            }
            files.extend(gone);
        }
        self.finish(order, Synced { files, full: false, refreshed: false })
    }

    fn after_install(&mut self, order: &Order) -> Result<()> {
        match order.origin {
            Some(_) => self.everything(order).map(drop),
            None => Ok(()),
        }
    }

    fn needs_restart(&self, order: &Order, synced: &Synced) -> bool {
        synced.full
            || !synced.refreshed
            || order.launch.wait_for_debugger
            || !is_fast(order.job, &synced.files)
    }

    fn refresh(&mut self, _: &Order, _: &Synced) -> bool {
        true
    }

    fn restart(&mut self, order: &Order) -> Result<()> {
        self.socket = None;
        order.device.host.restart(&order.launch)?;
        if self.lasting && !order.launch.only_launch && !order.launch.wait_for_debugger {
            let order = Order {
                launch: order.launch.clone(),
                origin: None,
                patience: PATIENCE,
                ..*order
            };
            if let Err(error) = self.connect(&order) {
                ui::trace(format!("Unable to reconnect to {}: {error:#}", order.launch.app));
            }
        }
        Ok(())
    }
}
