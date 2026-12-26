//! Tells the user how to debug the app on a device, and opens the way for it.

use std::time::Duration;

use anyhow::Result;

use super::proxy;
use crate::ctx::Ctx;
use crate::devices::android::TEMPORARY;
use crate::devices::{Device, Launch, adb};
use crate::errors::fail;
use crate::ui;

const FIRST_ANDROID_PORT: u16 = 40000;
#[cfg(target_os = "macos")]
const INSPECTOR: &str = "tns-ios-inspector";

fn url(port: u16) -> String {
    format!("devtools://devtools/bundled/inspector.html?ws=127.0.0.1:{port}")
}

fn wait_for_debugger(adb: &adb::Adb, app: &str) -> Result<()> {
    let flag = format!("{TEMPORARY}/{app}-debugger-started");
    for _ in 0..12 {
        if !adb.shell(&["ls", "-s", &flag])?.contains(&format!("0 {flag}")) {
            ui::info("# NativeScript Debugger started #");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    ui::warn("# NativeScript Debugger did not start in time #");
    Ok(())
}

fn android(ctx: &Ctx, device: &Device, launch: &Launch, start: bool) -> Result<String> {
    let (id, app) = (device.id(), &launch.app);
    let adb = device.host.adb().ok_or_else(|| fail("The device has no adb."))?;
    if !adb.debuggable_apps()?.contains(app) {
        return Err(fail(format!(
            "The application {app} does not appear to be running on {id} or is not built with debugging enabled. Try starting the application manually."
        )));
    }
    if ctx.flag("debugBrk") {
        wait_for_debugger(adb, app)?;
    }
    let socket = format!("{app}-inspectorServer");
    let port = adb.forward(&socket, || adb::free_port_from(FIRST_ANDROID_PORT))?;
    ui::info(format!("device: {id} debug port: {port}\n"));
    if start && !ctx.flag("justlaunch") && adb.pid(app)?.is_some() {
        device.host.follow(launch)?;
    }
    Ok(url(port))
}

#[cfg(target_os = "macos")]
fn open_inspector(ctx: &Ctx, socket: &std::path::Path, project: &str) -> Result<()> {
    let runtime = ctx.project()?.runtime("ios").version.unwrap_or_default();
    let own = ctx.project()?.dir.join("node_modules").join(INSPECTOR);
    let folder = if own.exists() {
        own
    } else {
        let version = ctx.packages().latest_compatible(INSPECTOR, &runtime)?;
        let cached = ctx.profile_dir().join("ios-inspector").join(&version);
        if !cached.exists() {
            crate::packages::extract(&format!("{INSPECTOR}@{version}"), &cached)?;
        }
        ui::info("Using inspector from cache.");
        cached
    };
    let nested = "NativeScript Inspector.app/Contents/MacOS";
    let binary = folder.join(nested).join(nested).join("NativeScript Inspector");
    let child = crate::proc::run(binary)
        .arg(folder.join("WebInspectorUI/Main.html"))
        .arg(project)
        .arg(socket)
        .command()
        .spawn()?;
    crate::cleanup::kill(child.id());
    Ok(())
}

fn apple(ctx: &Ctx, device: &Device, launch: &Launch, start: bool) -> Result<Option<String>> {
    if !cfg!(any(target_os = "macos", windows)) {
        return Err(fail(format!(
            "Debugging on iOS devices is not supported for {} yet.",
            std::env::consts::OS
        )));
    }
    if ctx.flag("debugBrk") && start {
        return Err(fail("Expected exactly one of the --debug-brk or --start options."));
    }
    if device.only_wifi() {
        let kinds: Vec<&str> = device.info.connections.iter().map(|c| c.name()).collect();
        return Err(fail(format!(
            "Debugging application requires a USB or LOCAL connection while the target device \"{}\" has connection type \"{}\".",
            device.id(),
            kinds.join(", ")
        )));
    }
    let exit_with_client = !ctx.flag("watch");
    #[cfg(target_os = "macos")]
    if ctx.flag("inspector") || !ctx.flag("client") {
        let client = ctx.flag("client");
        if let Some(socket) = proxy::file(device, launch, client, exit_with_client)? {
            if client {
                open_inspector(ctx, &socket, launch.project.as_deref().unwrap_or_default())?;
            } else {
                ui::info("Suppressing debugging client.");
            }
        }
        return Ok(None);
    }
    if ctx.flag("chrome") || !ctx.flag("start") {
        ui::info("'--chrome' is the default behavior. Use --inspector to debug iOS applications using the Safari Web Inspector.");
    }
    proxy::web(device, launch, exit_with_client).map(|port| Some(url(port)))
}

/// Opens the running app to a debugger. With `start`, its log is followed as well.
pub fn open(ctx: &Ctx, device: &Device, launch: &Launch, start: bool) -> Result<()> {
    let (id, app) = (device.id(), &launch.app);
    if !device.is_connected() {
        return Err(fail(format!(
            "The device with identifier {id} is unreachable. Make sure it is Trusted and try again."
        )));
    }
    if !device.host.apps()?.contains(app) {
        return Err(fail(format!(
            "The application {app} is not installed on device with identifier {id}."
        )));
    }
    let url = match device.platform().is_apple() {
        true => apple(ctx, device, launch, start)?,
        false => Some(android(ctx, device, launch, start)?),
    };
    if let Some(url) = url {
        ui::info(ui::green(&format!(
            "To start debugging, open the following URL in Chrome:\n{url}\n"
        )));
    }
    Ok(())
}

pub fn attach(ctx: &Ctx, device: &Device, launch: &Launch) -> Result<()> {
    open(ctx, device, launch, !ctx.flag("debugBrk"))
        .or_else(|error| open(ctx, device, launch, false).map_err(|_| error))
}
