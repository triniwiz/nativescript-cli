use anyhow::Result;
use serde_json::json;

use crate::ctx::Ctx;
use crate::devices::{self, Connection, Devices, Info, Launch, Search, logs};
use crate::errors::{fail, fail_with_help};
use crate::fsx;
use crate::native::{self, Platform};
use crate::ui;

const NONE: &str = "Cannot find connected devices. Reconnect any connected devices, verify that your system recognizes them, and run this command again.";

fn attached(ctx: &Ctx, platform: Option<Platform>) -> Result<Devices> {
    Devices::find(
        ctx,
        Search { platform, start_emulator: platform.is_some(), ..Search::by_options(ctx) },
    )
}

fn platform_called(ctx: &Ctx, name: &str) -> Result<Platform> {
    Platform::parse(name).ok_or_else(|| {
        if !ctx.flag("json") {
            ui::info("Searching for devices...");
        }
        fail(format!(
            "'{name}' is not a valid device platform. Valid platforms are {}.",
            ui::list_of_names(&native::ALL.map(Platform::title), "or")
        ))
    })
}

fn show_images(images: &[Info]) {
    let rows: Vec<Vec<String>> = images
        .iter()
        .map(|image| {
            vec![
                image.name.clone(),
                image.platform.title().into(),
                image.version.clone().unwrap_or_default(),
                image.identifier.clone().unwrap_or_default(),
                image.image.clone().unwrap_or_default(),
            ]
        })
        .collect();
    ui::info(ui::table(
        &["Device Name", "Platform", "Version", "Device Identifier", "Image Identifier"],
        &rows,
    ));
}

fn show(ctx: &Ctx, platform: Option<&str>) -> Result<()> {
    let json = ctx.flag("json");
    let parsed = platform.and_then(Platform::parse);
    let mut out = json!({"devices": []});
    if ctx.flag("availableDevices") {
        if let (Some(platform), None) = (platform, parsed) {
            let names = native::ALL.map(Platform::title);
            return Err(fail(format!(
                "{platform} is not a valid device platform. The valid platforms are {}",
                ui::list_of_names(&names, "or")
            )));
        }
        let (images, _) = devices::images(parsed);
        if json {
            out["available"] = images.iter().map(Info::to_json).collect();
        } else {
            ui::info(ui::bold("\n Available emulators"));
            show_images(&images);
        }
    }
    let platform = platform.map(|name| platform_called(ctx, name)).transpose()?;
    let search = Search { platform, everything: true, ..Default::default() };
    let devices = Devices::find(ctx, search)?.targets();
    if json {
        out["devices"] = devices.iter().map(|d| d.info.to_json()).collect();
        ui::info(fsx::to_json(&out, "  ").trim_end());
        return Ok(());
    }
    ui::info(ui::bold("\n Connected devices & emulators"));
    if devices.is_empty() {
        ui::info(NONE);
        return Ok(());
    }
    let rows: Vec<Vec<String>> = devices
        .iter()
        .enumerate()
        .map(|(index, device)| {
            let connections: Vec<_> =
                device.info.connections.iter().map(|c: &Connection| c.name()).collect();
            vec![
                (index + 1).to_string(),
                device.info.name.clone(),
                device.platform().title().into(),
                device.id().into(),
                device.info.kind.into(),
                device.info.status.clone(),
                connections.join(", "),
            ]
        })
        .collect();
    ui::info(ui::table(
        &["#", "Device Name", "Platform", "Device Identifier", "Type", "Status", "Connection Type"],
        &rows,
    ));
    Ok(())
}

pub fn list(ctx: &Ctx) -> Result<()> {
    show(ctx, ctx.arg(0))
}

pub fn android(ctx: &Ctx) -> Result<()> {
    show(ctx, Some("Android"))
}

pub fn ios(ctx: &Ctx) -> Result<()> {
    show(ctx, Some("iOS"))
}

pub fn log(ctx: &Ctx) -> Result<()> {
    logs::show_everything();
    let devices = attached(ctx, None)?;
    if devices.count() > 1 {
        ctx.run("device|*list", &[])?;
        return Err(fail_with_help("More than one device found. Specify device explicitly."));
    }
    devices.each(|device| device.host.open_log())?;
    if devices.count() == 0 {
        return Ok(());
    }
    loop {
        std::thread::park();
    }
}

/// The app a file belongs to: the one given, else the project's own.
fn app_for(ctx: &Ctx, index: usize) -> Result<impl Fn(Platform) -> String + use<>> {
    let given = ctx.arg(index).map(String::from);
    let project = ctx.project().ok();
    if given.is_none() && project.is_none() {
        return Err(fail(
            "Please enter application identifier or execute this command in project.",
        ));
    }
    Ok(move |platform: Platform| {
        given.clone().unwrap_or_else(|| {
            project.as_ref().map(|p| p.id(platform.name())).unwrap_or_default()
        })
    })
}

pub fn list_applications(ctx: &Ctx) -> Result<()> {
    let mut out: Vec<String> = vec![];
    attached(ctx, None)?.each(|device| {
        let apps = device.host.apps()?;
        out.push(format!(
            "\n=====Installed applications on device with UDID '{}' are:",
            device.id()
        ));
        out.extend(apps);
        Ok(())
    })?;
    ui::info(out.join("\n"));
    Ok(())
}

pub fn run(ctx: &Ctx) -> Result<()> {
    let devices = attached(ctx, None)?;
    if devices.count() > 1 {
        return Err(fail_with_help(
            "More than one device found. Specify device explicitly with --device option. To discover device ID, use $ns device command.",
        ));
    }
    let launch = Launch {
        app: ctx.arg(0).unwrap_or_default().into(),
        project: ctx.arg(1).map(Into::into),
        only_launch: ctx.flag("justlaunch"),
        ..Default::default()
    };
    devices.each(|device| device.host.start(&launch))
}

pub fn stop(ctx: &Ctx) -> Result<()> {
    let platform = ctx.arg(1).map(|name| platform_called(ctx, name)).transpose()?;
    attached(ctx, platform)?
        .each(|device| device.host.stop(ctx.arg(0).unwrap_or_default(), ctx.arg(2)))
}

pub fn uninstall(ctx: &Ctx) -> Result<()> {
    attached(ctx, None)?.each(|device| device.host.uninstall(ctx.arg(0).unwrap_or_default()))
}

pub fn list_files(ctx: &Ctx) -> Result<()> {
    let devices = attached(ctx, None)?;
    let app = app_for(ctx, 1)?;
    let path = ctx.arg(0).unwrap_or_default();
    devices.each(|device| {
        ui::info(format!("Listing {path}"));
        ui::info(device.host.list_files(path, &app(device.platform()))?.join("\n"));
        Ok(())
    })
}

pub fn get_file(ctx: &Ctx) -> Result<()> {
    let devices = attached(ctx, None)?;
    let app = app_for(ctx, 1)?;
    let path = ctx.arg(0).unwrap_or_default();
    devices.each(|device| {
        let app = app(device.platform());
        match ctx.string("file") {
            Some(file) => device.host.get_file(path, &app, &fsx::absolute(file)),
            None => {
                ui::raw(&device.host.read_file(path, &app)?);
                Ok(())
            }
        }
    })
}

pub fn put_file(ctx: &Ctx) -> Result<()> {
    let devices = attached(ctx, None)?;
    let app = app_for(ctx, 2)?;
    let local = fsx::absolute(ctx.arg(0).unwrap_or_default());
    let file = [(local, ctx.arg(1).unwrap_or_default().to_string())];
    devices.each(|device| device.host.put_files(&file, &app(device.platform())))
}
