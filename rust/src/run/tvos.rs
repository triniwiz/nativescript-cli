//! Runs on Apple TVs that only CoreDevice can talk to.

use std::sync::mpsc::channel;

use anyhow::Result;
use serde_json::Value;

use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::ios::plists;
use crate::native::prepare::{self, Mode};
use crate::native::watch::FileWatcher;
use crate::native::{Job, Platform, build};
use crate::proc::run;
use crate::ui;

fn select(devices: &[Value], wanted: &str) -> Result<Option<Value>> {
    let is_wanted = |device: &&Value| {
        let hardware = &device["hardwareProperties"];
        let names = [&device["identifier"], &hardware["udid"], &device["deviceProperties"]["name"]];
        hardware["deviceType"] == "appleTV"
            && hardware["reality"] != "simulated"
            && device["connectionProperties"]["pairingState"] == "paired"
            && names.iter().any(|n| n.as_str().is_some_and(|n| n.eq_ignore_ascii_case(wanted)))
    };
    let mut matches = devices.iter().filter(is_wanted);
    let first = matches.next().cloned();
    match matches.next() {
        Some(_) => Err(fail(
            "Multiple paired Apple TVs match. Use the CoreDevice identifier from xcrun devicectl list devices.",
        )),
        None => Ok(first),
    }
}

fn find(wanted: &str) -> Result<Option<Value>> {
    let dir = tempfile::Builder::new().prefix("ns-tvos-device-").tempdir()?;
    let report = dir.path().join("devices.json");
    let listed =
        run("xcrun").args(["devicectl", "list", "devices", "--json-output"]).arg(&report).capture();
    if listed.is_err() {
        return Ok(None);
    }
    let devices = fsx::read_json(&report)?["result"]["devices"].take();
    select(devices.as_array().map_or(&[], Vec::as_slice), wanted)
}

fn deploy(ctx: &Ctx, id: &str) -> Result<()> {
    let mut job = Job::new(ctx, &ctx.project()?, Platform::Tvos);
    job.for_device = true;
    job.device = None;
    job.watch = false;
    job.hmr = false;
    job.env.insert("hmr".into(), false.into());
    let prepared = prepare::prepare(ctx, job, Mode::Once)?;
    let archive = build::build(ctx, &prepared.job)?;
    let dir = tempfile::Builder::new().prefix("ns-tvos-install-").tempdir()?;
    run("/usr/bin/unzip").arg("-q").arg(&archive).arg("-d").arg(dir.path()).capture()?;
    let payload = dir.path().join("Payload");
    let mut apps = fsx::list(&payload);
    apps.retain(|name| name.ends_with(".app"));
    let [app] = &apps[..] else {
        return Err(fail("Expected one application in the built tvOS IPA."));
    };
    let app = payload.join(app);
    let devicectl = |args: &[&str]| run("xcrun").args(["devicectl", "device"]).args(args);
    devicectl(&["install", "app", "--device", id]).arg(&app).capture()?;
    let plist = plists::read(&app.join("Info.plist"))?;
    let app = plists::string(&plist, "CFBundleIdentifier").unwrap_or_default();
    devicectl(&["process", "launch", "--device", id, "--terminate-existing", &app]).capture()?;
    ui::info(format!("Successfully run application {app} on Apple TV {id}."));
    Ok(())
}

/// Says whether the device asked for is one of these, and was taken care of.
pub fn run_directly(ctx: &Ctx) -> Result<bool> {
    let Some(wanted) = ctx.loose("device").filter(|d| !d.is_empty() && !ctx.flag("emulator")) else {
        return Ok(false);
    };
    let Some(device) = find(&wanted)? else {
        return Ok(false);
    };
    let id = device["identifier"].as_str().unwrap_or_default();
    let name = device["deviceProperties"]["name"].as_str().unwrap_or(id);
    ui::info(format!("Using CoreDevice for Apple TV {name}."));
    deploy(ctx, id)?;
    if !ctx.flag("watch") {
        return Ok(true);
    }
    ui::info("Watching for changes. CoreDevice uses full rebuild/install; HMR and debugger attachment are not available on this transport.");
    let project = ctx.project()?;
    let mut paths = vec![project.app_dir(), project.resources_dir()];
    for name in ["nativescript.config.ts", "nativescript.config.js", "webpack.config.js"] {
        paths.push(project.dir.join(name));
    }
    let (sender, changes) = channel();
    let _watcher = FileWatcher::new(&paths, move |_| {
        let _ = sender.send(());
    })?;
    while changes.recv().is_ok() {
        while changes.try_recv().is_ok() {}
        if let Err(error) = deploy(ctx, id) {
            ui::error(format!("{error:#}"));
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_paired_apple_tvs_are_selected() {
        let tv = |id: &str, name: &str, state: &str| {
            json!({
                "identifier": id,
                "hardwareProperties": {"deviceType": "appleTV", "udid": format!("u-{id}")},
                "deviceProperties": {"name": name},
                "connectionProperties": {"pairingState": state},
            })
        };
        let all = [tv("1", "Den", "paired"), tv("2", "Den", "paired"), tv("3", "Loft", "unpaired")];
        assert_eq!(select(&all, "U-1").unwrap().unwrap()["identifier"], "1");
        assert!(select(&all, "loft").unwrap().is_none());
        assert!(select(&all, "den").is_err());
    }
}
