use std::path::Path;

use anyhow::Result;

use super::android::{write_file, write_hashes};
use crate::ctx::Ctx;
use crate::devices::android::TEMPORARY;
use crate::devices::{Device, Devices, Launch};
use crate::errors::fail;
use crate::fsx;
use crate::native::build::{self, INFO, latest_package, output_dir};
use crate::native::{Job, Platform, prepare};
use crate::packages::semver;
use crate::ui;

const OLDEST_WITH_AAB: &str = "4.4.0";

/// The job of building for exactly this device.
pub fn job_for(ctx: &Ctx, device: &Device) -> Result<Job> {
    let project = ctx.project()?;
    let mut job = Job::new(ctx, &project, device.platform());
    job.for_device = !device.emulator;
    job.for_mac = device.is_mac();
    if device.platform().is_apple() && !device.is_mac() {
        job.build_for = Some(device.id().into());
    }
    let version = device.info.version.as_deref().unwrap_or_default();
    if job.aab
        && device.platform() == Platform::Android
        && semver::coerce(version).is_some_and(|v| semver::lt(&v.to_string(), OLDEST_WITH_AAB))
    {
        return Err(fail(format!(
            "Cannot use the Android App Bundle (--aab) option on device '{}' with Android '{version}'. The --aab options is supported on Android '{OLDEST_WITH_AAB}' and above.",
            device.id()
        )));
    }
    Ok(job)
}

/// Where a device keeps the record of the build it has.
fn info_path(device: &Device, app: &str) -> Result<String> {
    if device.platform() == Platform::Android {
        return Ok(format!("{TEMPORARY}/{app}/{INFO}"));
    }
    Ok(format!("{}/{INFO}", super::apple::root_of(device, app)?))
}

pub fn install(ctx: &Ctx, job: &Job, device: &Device, package: Option<&Path>) -> Result<()> {
    let (id, app) = (device.id(), job.id());
    ui::info(format!("Installing on device {id}..."));
    let package = match package {
        Some(package) => package.into(),
        None => latest_package(job)?,
    };
    if job.clean && device.host.apps()?.contains(&app) {
        device.host.uninstall(&app)?;
    }
    device.install(ctx, &package, &app, Some(job))?;
    let output = output_dir(job);
    if job.platform == Platform::Android {
        let hashes = fsx::try_json(&output.join(".nshashes"));
        let hashes = hashes.and_then(|h| h.as_object().cloned()).unwrap_or_default();
        write_hashes(device, &app, hashes)?;
    }
    if !job.release {
        let info = fsx::read_text(&output.join(INFO))?;
        write_file(device, &app, &info_path(device, &app)?, &info)?;
    }
    ui::info(format!("Successfully installed on device with identifier '{id}'."));
    Ok(())
}

fn is_up_to_date(job: &Job, device: &Device) -> Result<bool> {
    let app = job.id();
    if !device.host.apps()?.contains(&app) {
        return Ok(false);
    }
    let there = info_path(device, &app)
        .and_then(|path| device.host.read_file(&path, &app))
        .and_then(|text| fsx::parse_json(&text));
    let here = fsx::try_json(&output_dir(job).join(INFO));
    Ok(match (there, here) {
        (Ok(there), Some(here)) => there["buildTime"] == here["buildTime"],
        _ => false,
    })
}

pub fn install_if_needed(
    ctx: &Ctx,
    job: &Job,
    device: &Device,
    package: Option<&Path>,
) -> Result<bool> {
    if is_up_to_date(job, device)? {
        return Ok(false);
    }
    install(ctx, job, device, package).map(|()| true)
}

/// Builds and installs on every target, without syncing anything afterwards.
pub fn deploy(ctx: &Ctx, devices: &Devices) -> Result<()> {
    let jobs: Vec<Job> =
        devices.targets().iter().map(|d| job_for(ctx, d)).collect::<Result<_>>()?;
    let mut jobs = jobs.into_iter();
    devices.each(|device| {
        let mut job = jobs.next().expect("there is a job per target");
        job.watch = false;
        let prepared = prepare::prepare(ctx, job, prepare::Mode::Once)?;
        let package = build::build(ctx, &prepared.job)?;
        install(ctx, &prepared.job, device, Some(&package))
    })
}

pub fn deploy_and_start(ctx: &Ctx, devices: &Devices) -> Result<()> {
    deploy(ctx, devices)?;
    let project = ctx.project()?;
    devices.each(|device| {
        device.host.start(&Launch {
            app: project.id(device.platform().name()),
            project: Some(project.name.clone()),
            only_launch: ctx.flag("justlaunch"),
            ..Default::default()
        })
    })
}
