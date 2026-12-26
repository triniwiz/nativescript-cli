//! Keeps an app on devices in step with its sources.

mod android;
mod apple;
pub mod debug;
mod files;
mod inspector;
pub mod install;
pub mod origin;
mod proxy;
mod socket;
mod sync;
pub mod tvos;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::ctx::Ctx;
use crate::devices::sourcemap::Sources;
use crate::devices::{self, Device, Devices, Launch, Search, logs};
use crate::errors::{DEVICES_GONE, fail, fail_with_code};
use crate::native::prepare::{self, Mode, Prepared};
use crate::native::{Event, Job, Platform, Rebuilt, build, bundler, changes};
use crate::plugins;
use crate::shortcuts::{self, Keys};
use crate::ui;
use install::{install, install_if_needed, job_for};
use origin::Origins;
use sync::{Order, PATIENCE, Synced, Syncer, syncer};

/// Hot updates are tried on the running app first, which answers at once if at all.
const HOT_PATIENCE: Duration = Duration::from_secs(1);

const NO_DEVICES: &str = "Unable to find applicable devices to execute operation. Ensure connected devices are trusted and try again.";
const NO_DEVICES_ANYWHERE: &str = "Unable to find applicable devices to execute operation and unable to start emulator when platform is not specified.";

#[derive(Debug, Default)]
struct Change {
    rebuilt: Rebuilt,
    native: bool,
}

impl Change {
    fn native() -> Self {
        Self { native: true, ..Default::default() }
    }

    fn is_full(&self) -> bool {
        self.native || !self.rebuilt.hot_only
    }

    /// Takes in what changed after it.
    fn merge(&mut self, later: Self) {
        let (now, next) = (&mut self.rebuilt, later.rebuilt);
        let add = |all: &mut Vec<PathBuf>, more: Vec<PathBuf>| {
            for path in more {
                if !all.contains(&path) {
                    all.push(path);
                }
            }
        };
        now.removed.retain(|file| !next.files.contains(file));
        add(&mut now.removed, next.removed);
        add(&mut now.files, next.files);
        add(&mut now.stale, next.stale);
        now.hot_only &= next.hot_only;
        now.sync_only &= next.sync_only;
        now.hash = next.hash;
        now.fallback = next.fallback;
        self.native |= later.native;
    }

    fn to_json(&self, platform: Platform) -> Value {
        json!({
            "files": self.rebuilt.files,
            "staleFiles": self.rebuilt.stale,
            "removedFiles": self.rebuilt.removed,
            "hasOnlyHotUpdateFiles": self.rebuilt.hot_only,
            "syncOnly": self.rebuilt.sync_only,
            "hasNativeChanges": self.native,
            "hmrData": {"hash": self.rebuilt.hash, "fallbackFiles": self.rebuilt.fallback},
            "platform": platform.name(),
        })
    }
}

/// A device the app is kept up to date on.
struct Target {
    device: Device,
    job: Job,
    launch: Launch,
    syncer: Box<dyn Syncer>,
    debugging: bool,
    /// The last install was not followed by what the package lacks.
    incomplete: bool,
}

type Recover<'a> = &'a dyn Fn(&mut dyn Syncer) -> Result<Synced>;

impl Target {
    fn new(ctx: &Ctx, device: Device, debugging: bool) -> Result<Self> {
        let job = job_for(ctx, &device)?;
        let config = &job.project.config;
        let profiling =
            config.str_at("profiling").or_else(|| config.str_at("runtimeOptions.profiling"));
        if profiling == Some("timeline") {
            logs::record_timeline(device.id());
        }
        Ok(Self {
            launch: Launch {
                app: job.id(),
                project: Some(job.project.name.clone()),
                sources: Some(Arc::new(Sources::new(&job))),
                wait_for_debugger: debugging && ctx.flag("debugBrk"),
                only_launch: ctx.flag("justlaunch"),
            },
            syncer: syncer(device.platform()),
            incomplete: false,
            device,
            job,
            debugging,
        })
    }

    fn order<'a>(
        &'a mut self,
        ctx: &'a Ctx,
        origins: &Origins,
    ) -> (Order<'a>, &'a mut dyn Syncer, &'a mut bool) {
        let order = Order {
            ctx,
            job: &self.job,
            origin: origins.file(self.device.id()),
            device: &self.device,
            launch: self.launch.clone(),
            debugging: self.debugging,
            force: ctx.flag("force"),
            patience: PATIENCE,
        };
        (order, &mut *self.syncer, &mut self.incomplete)
    }
}

fn uses_dev_server_file(job: &Job) -> bool {
    bundler::is_vite_hot(job) && bundler::uses_dev_server_file(job)
}

fn complete(order: &Order, syncer: &mut dyn Syncer, incomplete: &mut bool) -> Result<()> {
    *incomplete = true;
    syncer.after_install(order)?;
    *incomplete = false;
    Ok(())
}

fn announce(order: &Order) {
    ui::info(format!(
        "Successfully synced application {} on device {}.",
        order.launch.app,
        order.device.id()
    ));
}

/// Gets the app to use what was synced, by refreshing or restarting it.
/// Says whether everything had to be synced again for that.
fn refresh(
    order: &Order,
    syncer: &mut dyn Syncer,
    synced: &mut Synced,
    change: Option<&Change>,
    recover: Option<Recover>,
) -> Result<bool> {
    let (app, id) = (&order.launch.app, order.device.id());
    let mut recovered = false;
    let mut update = || -> Result<()> {
        let full = change.is_some_and(Change::is_full);
        let mut restart = full || syncer.needs_restart(order, synced);
        if !restart && (synced.full || !synced.files.is_empty()) {
            ui::info(format!("Refreshing application on device {id}..."));
            restart = !syncer.refresh(order, synced);
        }
        if !restart {
            return Ok(());
        }
        if let Some(recover) = recover.filter(|_| !full) {
            recovered = true;
            *synced = recover(syncer)?;
        }
        ui::info(format!("Restarting application on device {id}..."));
        syncer.restart(order)
    };
    if let Err(error) = update() {
        ui::info(format!(
            "Error while trying to start application {app} on device {id}. Error is: {error:#}"
        ));
        ui::warn(format!(
            "Unable to start application {app} on device {id}. Try starting it manually."
        ));
    }
    if order.debugging {
        debug::attach(order.ctx, order.device, &order.launch)?;
    }
    Ok(recovered)
}

fn sync_change(
    order: &mut Order,
    syncer: &mut dyn Syncer,
    incomplete: &mut bool,
    change: &Change,
) -> Result<()> {
    let rebuilt = &change.rebuilt;
    let everything =
        if rebuilt.fallback.is_empty() { &rebuilt.files } else { &rebuilt.fallback };
    let files = if rebuilt.hot_only { &rebuilt.files } else { everything };
    let id = order.device.id();
    if *incomplete {
        complete(order, syncer, incomplete)?;
    }
    if rebuilt.sync_only {
        order.patience = HOT_PATIENCE;
        if let Err(error) = syncer.changes(order, files, &rebuilt.removed) {
            ui::warn(format!(
                "Unable to copy {} file(s) to {id}: {error:#}. The next full sync copies them.",
                files.len()
            ));
        }
        return Ok(());
    }
    let hot = order.job.hmr && !rebuilt.hash.is_empty();
    if hot {
        logs::expect_hmr(id, &rebuilt.hash);
    }
    let attempt = |order: &Order, syncer: &mut dyn Syncer| -> Result<()> {
        let recover =
            |syncer: &mut dyn Syncer| syncer.changes(order, everything, &rebuilt.removed);
        let mut synced = syncer.changes(order, files, &rebuilt.removed)?;
        let dir = Some(order.job.project.dir.as_path());
        let describe = |synced: &Synced| {
            json!({
                "liveSyncResultInfo": {
                    "modifiedFilesData": synced.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
                    "isFullSync": synced.full,
                    "didRefresh": synced.refreshed,
                    "useHotModuleReload": order.job.hmr,
                },
                "filesToSync": files,
                "allAppFiles": everything,
                "isInHMRMode": hot,
                "filesChangedEvent": change.to_json(order.job.platform),
            })
        };
        order.ctx.before("watchAction", dir, describe(&synced))?;
        let recovered = refresh(order, syncer, &mut synced, Some(change), Some(&recover))?;
        if hot && !recovered && logs::hmr_status(id, &rebuilt.hash) == Some(false) {
            synced = recover(syncer)?;
            synced.full = true;
            refresh(order, syncer, &mut synced, Some(change), None)?;
        }
        order.ctx.after("watchAction", dir, describe(&synced))?;
        announce(order);
        Ok(())
    };
    if order.job.hmr {
        order.patience = HOT_PATIENCE;
        match attempt(order, syncer) {
            Ok(()) => return Ok(()),
            Err(error) => ui::trace(format!("Unable to apply the hot update: {error:#}")),
        }
    }
    let reinstalled = install_if_needed(order.ctx, order.job, order.device, None)?;
    if reinstalled && uses_dev_server_file(order.job) {
        complete(order, syncer, incomplete)?;
    }
    order.patience = PATIENCE;
    attempt(order, syncer)
}

/// What to do once a session is over.
enum Next {
    End,
    StartOver { rebuild: bool },
}

struct Session<'a> {
    ctx: &'a Ctx,
    targets: Vec<Target>,
    watched: HashMap<Platform, Prepared>,
    origins: Origins,
    sender: Sender<Event>,
    paused: bool,
}

type Built = Vec<(Platform, bool, PathBuf)>;

fn built_for<'a>(built: &'a Built, device: &Device) -> Option<&'a PathBuf> {
    let suits = |(platform, emulator, _): &&(Platform, bool, PathBuf)| {
        *platform == device.platform()
            && (*platform == Platform::Android || *emulator == device.emulator)
    };
    built.iter().find(suits).map(|(_, _, package)| package)
}

impl Session<'_> {
    fn watches(&self) -> bool {
        self.ctx.flag("watch") && !self.ctx.flag("justlaunch")
    }

    /// Says whether the app runs on the device now.
    fn start_on(&mut self, index: usize, rebuild: bool, built: &mut Built) -> Result<bool> {
        let ctx = self.ctx;
        let platform = self.targets[index].device.platform();
        let mut job = self.targets[index].job.clone();
        job.watch = self.watches();
        let sender = self.sender.clone();
        let mode = match (self.watches(), self.watched.contains_key(&platform)) {
            (false, _) => Mode::Once,
            (true, false) => Mode::Watch(&sender),
            (true, true) => Mode::Watched,
        };
        let old_reverse = bundler::is_vite_hot(&job) && !bundler::uses_dev_server_file(&job);
        if old_reverse
            && let Err(error) = origin::reverse_before_build(&self.targets[index].device)
        {
            ui::trace(format!("adb reverse failed: {error:#}"));
        }
        let prepared = prepare::prepare(ctx, job, mode)?;
        let target = &mut self.targets[index];
        target.job = prepared.job.clone();
        let (native_changed, changes) = (prepared.native_changed, prepared.changes);
        if matches!(mode, Mode::Watch(_)) {
            self.watched.insert(platform, prepared);
        }

        let applied = (|| -> Result<()> {
            let (job, device) = (&target.job, &target.device);
            if let Some(package) = built_for(built, device) {
                install(ctx, job, device, Some(package))?;
            } else {
                let mut package = None;
                if native_changed || rebuild || build::is_needed(job, changes) {
                    let new = build::build(ctx, job)?;
                    built.push((platform, device.emulator, new.clone()));
                    package = Some(new);
                }
                install_if_needed(ctx, job, device, package.as_deref())?;
            }
            if uses_dev_server_file(job) {
                self.origins.prepare(device, &sender)?;
            }
            let (order, syncer, _) = target.order(ctx, &self.origins);
            let mut synced = syncer.everything(&order)?;
            if old_reverse && let Err(error) = origin::reverse_before_launch(order.device) {
                ui::trace(format!("adb reverse failed: {error:#}"));
            }
            refresh(&order, syncer, &mut synced, None, None)?;
            announce(&order);
            Ok(())
        })();
        if let Err(error) = &applied {
            let id = self.targets[index].device.id();
            ui::warn(format!("Unable to apply changes on device: {id}. Error is: {error:#}."));
        }
        Ok(applied.is_ok())
    }

    /// Puts the app on every device, one after another. Devices it fails on are left alone.
    fn start(&mut self, rebuild: bool) -> Result<()> {
        plugins::ensure_installed(self.ctx, &self.ctx.project()?).map_err(|error| {
            fail(format!(
                "Unable to install dependencies. Make sure your package.json is valid and all dependencies are correct. Error is: {error:#}"
            ))
        })?;
        let mut built = vec![];
        let mut index = 0;
        while index < self.targets.len() {
            if self.start_on(index, rebuild, &mut built)? {
                index += 1;
            } else {
                self.stop(index);
            }
        }
        Ok(())
    }

    fn stop(&mut self, index: usize) {
        let gone = self.targets.remove(index);
        self.origins.forget(gone.device.id());
        if !self.targets.iter().any(|t| t.device.platform() == gone.device.platform()) {
            self.watched.remove(&gone.device.platform());
        }
    }

    fn stop_all(&mut self) {
        let was_running = !self.targets.is_empty();
        while !self.targets.is_empty() {
            self.stop(0);
        }
        self.watched.clear();
        if was_running
            && let Ok(project) = self.ctx.project()
            && let Err(error) =
                self.ctx.after("watch", Some(&project.dir), json!({"projectData": project.to_json()}))
        {
            ui::warn(format!("{error:#}"));
        }
    }

    fn on(&mut self, platform: Platform) -> impl Iterator<Item = &mut Target> {
        self.targets.iter_mut().filter(move |t| t.device.platform() == platform)
    }

    fn sync_native(&mut self, platform: Platform, change: &Change) -> Result<()> {
        let ctx = self.ctx;
        let Some(first) = self.on(platform).next() else {
            return Ok(());
        };
        if !changes::check(&first.job)?.0.any() {
            return Ok(());
        }
        let mut built: Built = vec![];
        for target in self.targets.iter_mut().filter(|t| t.device.platform() == platform) {
            let id = target.device.id().to_string();
            let applied = (|| -> Result<()> {
                if built_for(&built, &target.device).is_none() {
                    prepare::prepare_native(ctx, &target.job)?;
                    let package = build::build(ctx, &target.job)?;
                    built.push((platform, target.device.emulator, package));
                }
                install(ctx, &target.job, &target.device, None)?;
                let (order, syncer, incomplete) = target.order(ctx, &self.origins);
                complete(&order, syncer, incomplete)?;
                refresh(&order, syncer, &mut Synced::default(), Some(change), None)?;
                announce(&order);
                Ok(())
            })();
            if let Err(error) = applied {
                warn_until_next(&id, &error);
            }
        }
        Ok(())
    }

    fn sync(&mut self, platform: Platform, change: &Change) {
        if change.native {
            if let Err(error) = self.sync_native(platform, change) {
                ui::warn(format!("{error:#}"));
            }
            return;
        }
        for target in self.targets.iter_mut().filter(|t| t.device.platform() == platform) {
            let id = target.device.id().to_string();
            let (mut order, syncer, incomplete) = target.order(self.ctx, &self.origins);
            if let Err(error) = sync_change(&mut order, syncer, incomplete, change) {
                warn_until_next(&id, &error);
            }
        }
    }

    fn restart_app(&mut self, wanted: impl Fn(&Target) -> bool) {
        for target in self.targets.iter_mut().filter(|t| wanted(t)) {
            let id = target.device.id().to_string();
            let (order, syncer, _) = target.order(self.ctx, &self.origins);
            let restarted =
                refresh(&order, syncer, &mut Synced::default(), Some(&Change::default()), None);
            if let Err(error) = restarted {
                ui::warn(format!(
                    "Unable to restart the application on device: {id}. Error is: {error:#}."
                ));
            }
        }
    }

    fn switch_origin(&mut self, id: &str) -> Result<()> {
        let Some(target) = self.targets.iter_mut().find(|t| t.device.id() == id) else {
            return Ok(());
        };
        let Some(origin) = self.origins.after_lost_tunnel(&target.device, &self.sender)? else {
            return Ok(());
        };
        let name = target.device.info.name.clone();
        let (order, syncer, _) = target.order(self.ctx, &self.origins);
        ui::info(format!(
            "Switching {name} to the Vite dev server at {origin} and restarting the app."
        ));
        if syncer.write_origin(&order)? {
            self.restart_app(|t| t.device.id() == id);
        }
        Ok(())
    }

    fn toggle_watching(&mut self) -> Result<()> {
        self.paused = !self.paused;
        for prepared in self.watched.values_mut() {
            let Some(watching) = &mut prepared.watching else { continue };
            if self.paused {
                watching.pause();
            } else {
                watching.resume(self.ctx, &prepared.job, &self.sender)?;
            }
        }
        ui::raw(&match self.paused {
            true => ui::grey("Paused watching file changes... Press 'w' to resume."),
            false => ui::style("42", "Resumed watching file changes"),
        });
        Ok(())
    }

    fn press(&mut self, key: char, keys: &Keys) -> Result<Option<Next>> {
        let ctx = self.ctx;
        match key {
            'r' if self.targets.is_empty() => {
                ui::info("There is no running application to restart. Start a run or debug session first.");
            }
            'r' => self.restart_app(|_| true),
            'R' | 'B' => return Ok(Some(Next::StartOver { rebuild: key == 'B' })),
            'w' => self.toggle_watching()?,
            'c' => {
                self.stop_all();
                shortcuts::clean()?;
            }
            _ => keys.run_command(ctx, key)?,
        }
        Ok(None)
    }

    /// Follows the sources and the devices until there is nothing left to do.
    fn serve(&mut self, devices: &mut Devices, events: &Receiver<Event>, keys: &Keys) -> Result<Next> {
        loop {
            let mut queue = vec![events.recv()?];
            queue.extend(events.try_iter());
            let mut pending: Vec<(Platform, Change)> = vec![];
            let mut changed = |platform: Platform, change: Change| {
                match pending.iter_mut().find(|(p, _)| *p == platform) {
                    Some((_, before)) => before.merge(change),
                    None => pending.push((platform, change)),
                }
            };
            let mut others = vec![];
            for event in queue {
                match event {
                    Event::Rebuilt(..) | Event::NativeChanged(..) if self.paused => {}
                    Event::Rebuilt(platform, rebuilt) => {
                        changed(platform, Change { rebuilt, native: false });
                    }
                    Event::NativeChanged(platform, path) => {
                        if let Some(prepared) = self.watched.get(&platform) {
                            prepare::native_changed(self.ctx, &prepared.job, &path)?;
                            changed(platform, Change::native());
                        }
                    }
                    other => others.push(other),
                }
            }
            let settled = !pending.is_empty();
            for (platform, change) in pending {
                self.sync(platform, &change);
            }
            if settled {
                keys.hint();
            }
            for event in others {
                match event {
                    Event::Key(key) => match keys.pressed(key, || self.press(key, keys)) {
                        Some(next) => {
                            self.stop_all();
                            return Ok(next);
                        }
                        None => continue,
                    },
                    Event::RestartApp(platform, reason) if self.on(platform).next().is_some() => {
                        ui::info(format!("Restarting the app on {}: {reason}", platform.name()));
                        self.restart_app(|t| t.device.platform() == platform);
                    }
                    Event::DevicesChanged => {
                        let (_, lost) = devices.refresh(self.ctx);
                        for device in lost {
                            let index =
                                self.targets.iter().position(|t| t.device.id() == device.id());
                            if let Some(index) = index {
                                self.stop(index);
                                if self.targets.is_empty() {
                                    return Err(fail_with_code("", DEVICES_GONE));
                                }
                            }
                        }
                    }
                    Event::TunnelLost(id) => {
                        if let Err(error) = self.switch_origin(&id) {
                            ui::warn(format!(
                                "Unable to point {id} at another Vite dev server origin: {error:#}. Restart the run to reconnect."
                            ));
                        }
                    }
                    Event::BundlerExited(platform, code) if code != 0 => ui::warn(format!(
                        "The bundler for {} exited with code {code}. Changes are no longer picked up; restart the run to continue.",
                        platform.name()
                    )),
                    Event::Stop => return Ok(Next::End),
                    _ => {}
                }
            }
        }
    }
}

fn warn_until_next(id: &str, error: &anyhow::Error) {
    ui::warn(format!(
        "Unable to apply changes for device: {id}. Error is: {error:#}. Will retry on next change."
    ));
}

pub fn is_for(device: &Device, platform: Option<Platform>) -> bool {
    platform.map_or(device.platform() != Platform::Tvos, |p| p == device.platform())
}

pub fn find_devices(ctx: &Ctx, platform: Option<Platform>) -> Result<Devices> {
    let mut devices =
        Devices::find(ctx, Search { platform, start_emulator: true, ..Search::by_options(ctx) })?;
    devices.all.retain(|d| is_for(d, platform));
    Ok(devices)
}

/// Runs the app on every device of `platform`, or debugs it on the one given.
pub fn run(ctx: &Ctx, platform: Option<Platform>, debugged: Option<Device>) -> Result<()> {
    if ctx.env().get("classicLogs").is_some_and(|v| *v != Value::Bool(false)) {
        logs::classic();
    }
    let mut rebuild = false;
    let (sender, events) = channel();
    let mut keys: Option<Keys> = None;
    loop {
        let mut devices = find_devices(ctx, platform)?;
        let mut targets = devices.targets();
        if let Some(device) = &debugged {
            targets.retain(|t| t.id() == device.id());
        }
        if targets.is_empty() {
            return Err(fail(if platform.is_some() { NO_DEVICES } else { NO_DEVICES_ANYWHERE }));
        }
        if ctx.flag("release") {
            return install::deploy_and_start(ctx, &devices);
        }
        let targets: Vec<Target> = targets
            .into_iter()
            .map(|device| Target::new(ctx, device, debugged.is_some()))
            .collect::<Result<_>>()?;
        let mut session = Session {
            ctx,
            targets,
            watched: HashMap::new(),
            origins: Origins::default(),
            sender: sender.clone(),
            paused: false,
        };
        session.start(rebuild)?;
        if session.targets.is_empty() {
            session.stop_all();
            return Err(fail_with_code("", DEVICES_GONE));
        }
        if ctx.flag("justlaunch") {
            return Ok(());
        }
        let keys = keys.get_or_insert_with(|| {
            devices::watch(platform, sender.clone());
            Keys::attach(platform, debugged.is_some(), sender.clone())
        });
        keys.hint();
        match session.serve(&mut devices, &events, keys)? {
            Next::End => return Ok(()),
            Next::StartOver { rebuild: again } => rebuild = again,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_that_pile_up_become_one() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let mut change = Change {
            rebuilt: Rebuilt {
                files: paths(&["a.js"]),
                removed: paths(&["b.js", "c.js"]),
                hot_only: true,
                sync_only: true,
                hash: "one".into(),
                ..Default::default()
            },
            native: false,
        };
        change.merge(Change {
            rebuilt: Rebuilt {
                files: paths(&["a.js", "b.js"]),
                hot_only: true,
                hash: "two".into(),
                ..Default::default()
            },
            native: false,
        });
        assert_eq!(change.rebuilt.files, paths(&["a.js", "b.js"]));
        assert_eq!(change.rebuilt.removed, paths(&["c.js"]));
        assert!(!change.is_full() && !change.rebuilt.sync_only);
        assert_eq!(change.rebuilt.hash, "two");
        change.merge(Change::native());
        assert!(change.is_full());
    }
}
