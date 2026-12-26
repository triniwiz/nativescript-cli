use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use super::android::{DEV_SERVER_FILE, write_file};
use super::files::{self, Local, unix};
use super::inspector::{self, Inspector};
use super::sync::{Order, Synced, Syncer, is_fast};
use crate::devices::Device;
use crate::errors::fail;
use crate::fsx;
use crate::packages::semver;
use crate::proc::run;
use crate::ui;

const DEVICE_ROOT: &str = "Library/Application Support/LiveSync";
const SYNC_ZIP: &str = "sync.zip";
const REFRESH_NOTIFICATIONS: &str = "6.1.0";

#[derive(Default)]
pub struct Apple {
    inspector: Option<Arc<Inspector>>,
}

/// The folder on the device that holds the app's own `app` folder.
pub fn root_of(device: &Device, app: &str) -> Result<String> {
    if !device.emulator {
        return Ok(DEVICE_ROOT.into());
    }
    let bundle = device.host.bundle(app);
    bundle.map(|b| unix(&b)).ok_or_else(|| fail("Unable to get application path on device."))
}

fn root(order: &Order) -> Result<String> {
    root_of(order.device, &order.launch.app)
}

fn notifies(order: &Order) -> bool {
    let runtime = order.job.project.runtime(order.job.platform.name()).version;
    !order.debugging
        && !order.device.emulator
        && runtime.is_some_and(|v| semver::coerced_gte(&v, REFRESH_NOTIFICATIONS))
}

fn zip(order: &Order, to: &Path) -> Result<()> {
    let bundle = order.job.app_destination().join("app");
    let folder = bundle.parent().unwrap_or(&bundle);
    run("zip").args(["-q", "-r"]).arg(to).arg("app").cwd(folder).capture()?;
    if let Some(origin) = &order.origin {
        let extra = tempfile::tempdir()?;
        crate::fsx::write(&extra.path().join("app").join(DEV_SERVER_FILE), origin)?;
        run("zip")
            .arg("-q")
            .arg(to)
            .arg(format!("app/{DEV_SERVER_FILE}"))
            .cwd(extra.path())
            .capture()?;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Delivery {
    Delivered,
    Missing,
    Unknown,
}

/// Sends the whole app as one archive that it unpacks when it starts.
fn send_archive(order: &Order) -> Result<()> {
    let (device, app) = (order.device, order.launch.app.as_str());
    let dir = tempfile::Builder::new().prefix("sync").tempdir()?;
    let archive = dir.path().join(SYNC_ZIP);
    zip(order, &archive)?;
    let remote = format!("{DEVICE_ROOT}/{SYNC_ZIP}");
    let send = || device.host.put_files(&[(archive.clone(), remote.clone())], app);
    if std::env::var("NS_SKIP_IOS_SYNC_VERIFICATION").is_ok_and(|v| v == "1") {
        return send();
    }
    let holds_archive = || {
        let entries = device.host.list_files(DEVICE_ROOT, app).ok()?;
        Some(entries.iter().any(|e| *e == remote || e == SYNC_ZIP))
    };
    let check = || match holds_archive().or_else(holds_archive) {
        Some(true) => Delivery::Delivered,
        Some(false) => Delivery::Missing,
        None => Delivery::Unknown,
    };
    device.host.delete_file(&remote, app)?;
    let before = holds_archive();
    send()?;
    if before == Some(true) {
        ui::warn("A leftover sync.zip from a previous run could not be removed — delivery verification for this sync is inconclusive. If the app runs stale code, re-run the command or use a clean rebuild (--clean).");
        return Ok(());
    }
    let mut state = check();
    if state == Delivery::Missing {
        ui::warn("sync.zip was not found on the device after transfer — retrying once...");
        send()?;
        state = check();
        if state == Delivery::Delivered {
            ui::info("sync.zip delivered on retry.");
        }
    }
    let id = device.id();
    match state {
        Delivery::Delivered => Ok(()),
        Delivery::Missing => Err(fail(format!(
            "Unable to deliver the application payload (sync.zip) to device {id}. The app would run stale JavaScript without it. Re-run the command, or use a clean rebuild (--clean) to reinstall the full application package."
        ))),
        Delivery::Unknown if before.is_some() => Err(fail(format!(
            "Unable to confirm delivery of the application payload (sync.zip) to device {id}: the device directory listing failed right after the transfer. Re-run the command, or use a clean rebuild (--clean) to reinstall the full application package. (Set NS_SKIP_IOS_SYNC_VERIFICATION=1 to bypass delivery verification.)"
        ))),
        Delivery::Unknown => {
            ui::warn("Could not verify sync.zip delivery (device directory listing unavailable). If the transfer failed, the app will run stale JavaScript — re-run the command or use a clean rebuild (--clean).");
            Ok(())
        }
    }
}

/// A `bundle.js` left by an earlier build would be started instead of a new `bundle.mjs`.
fn remove_stale_scripts(dir: &Path, bundle: &[Local]) -> Result<()> {
    for name in fsx::list(dir) {
        let is_script = [".js", ".mjs", ".map", ".hot-update.json"].iter().any(|e| name.ends_with(e));
        if is_script && !bundle.iter().any(|f| f.device == name) {
            fsx::remove(&dir.join(&name))?;
        }
    }
    Ok(())
}

impl Apple {
    fn connected(&self) -> Option<&Arc<Inspector>> {
        self.inspector.as_ref().filter(|i| i.is_open())
    }

    fn connect(&mut self, order: &Order, start: bool) -> bool {
        if self.connected().is_some() {
            return true;
        }
        self.inspector = inspector::open(order.device, &order.launch, start)
            .inspect_err(|error| ui::trace(format!("{error:#}")))
            .ok();
        self.inspector.is_some()
    }
}

impl Syncer for Apple {
    fn everything(&mut self, order: &Order) -> Result<Synced> {
        let whole = |files| Synced { files, full: true, refreshed: true };
        if !order.device.emulator {
            return send_archive(order).map(|()| whole(vec![]));
        }
        let root = root(order)?;
        let files = files::everything(order.job);
        let copies: Vec<(PathBuf, String)> = files
            .iter()
            .filter(|f| f.path.is_file())
            .map(|f| (f.path.clone(), format!("{root}/app/{}", f.device)))
            .collect();
        remove_stale_scripts(Path::new(&format!("{root}/app")), &files)?;
        order.device.host.put_files(&copies, &order.launch.app)?;
        files::report(&files, order.device.id());
        self.write_origin(order)?;
        Ok(whole(files))
    }

    fn changes(&mut self, order: &Order, files: &[PathBuf], removed: &[PathBuf]) -> Result<Synced> {
        let root = root(order)?;
        let (host, app) = (&order.device.host, &order.launch.app);
        let existing: Vec<PathBuf> = files.iter().filter(|f| f.exists()).cloned().collect();
        let mut files = files::some(order.job, &existing);
        if !files.is_empty() {
            let copies: Vec<(PathBuf, String)> = files
                .iter()
                .map(|f| (f.path.clone(), format!("{root}/app/{}", f.device)))
                .collect();
            host.put_files(&copies, app)?;
            files::report(&files, order.device.id());
        }
        let gone = files::some(order.job, removed);
        for file in &gone {
            host.delete_file(&format!("{root}/app/{}", file.device), app)?;
        }
        files.extend(gone);
        Ok(Synced { files, full: false, refreshed: true })
    }

    fn after_install(&mut self, order: &Order) -> Result<()> {
        match order.device.emulator {
            true => self.write_origin(order).map(drop),
            false => send_archive(order),
        }
    }

    fn needs_restart(&self, order: &Order, synced: &Synced) -> bool {
        let can_refresh =
            notifies(order) || (!order.device.only_wifi() && self.connected().is_some());
        synced.full
            || order.launch.wait_for_debugger
            || !can_refresh
            || !is_fast(order.job, &synced.files)
    }

    fn refresh(&mut self, order: &Order, synced: &Synced) -> bool {
        let is_code = |name: &str| {
            let name = name.to_lowercase();
            [".js", ".js.map", ".ts"].iter().any(|extension| name.ends_with(extension))
        };
        if synced.files.iter().all(|f| is_code(&f.device)) {
            return true;
        }
        if notifies(order) {
            return order.device.host.refresh(&order.launch.app).is_ok();
        }
        self.connect(order, true)
            && self.inspector.as_ref().is_some_and(|inspector| inspector.reload_page().is_ok())
    }

    fn restart(&mut self, order: &Order) -> Result<()> {
        order.device.host.restart(&order.launch)?;
        self.inspector = None;
        inspector::close(order.device, &order.launch.app);
        if order.job.hmr && !order.launch.only_launch {
            self.connect(order, false);
        }
        Ok(())
    }

    fn write_origin(&mut self, order: &Order) -> Result<bool> {
        let Some(origin) = &order.origin else {
            return Ok(false);
        };
        let path = format!("{}/app/{DEV_SERVER_FILE}", root(order)?);
        write_file(order.device, &order.launch.app, &path, origin)?;
        Ok(true)
    }
}
