use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::adb::{self, Adb};
use super::{Connection, Info, NOT_RUNNING, RUNNING, genymotion};
use crate::android::tools;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::Platform;
use crate::packages::semver;
use crate::proc::run;
use crate::ui;

const VENDOR: &str = "Avd";
const PATIENCE: u64 = 120;
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const OLDEST: &str = "4.2.0";
const NOT_STARTED: &str = "Cannot run the app in the selected native emulator. Try to restart the adb server by running the `adb kill-server` command in the Command Prompt, or increase the allocated RAM of the virtual device through the Android Virtual Device manager. NativeScript CLI users can try to increase the timeout of the operation by adding the `--timeout` flag.";
const NO_EMULATOR: &str = "Unable to find the path to emulator executable and will not be able to start the emulator. Searched paths: [$ANDROID_HOME/tools/emulator, $ANDROID_HOME/emulator/emulator]";

pub fn is_avd(id: &str) -> bool {
    id.strip_prefix("emulator-")
        .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

fn android_version(target: &str) -> Option<&'static str> {
    let level = target.strip_prefix("android-")?;
    Some(match level.split('.').next()? {
        "37" => "17.0.0",
        "36" => "16.0.0",
        "35" => "15.0.0",
        "34" => "14.0.0",
        "33" => "13.0.0",
        "32" | "31" => "12.0.0",
        "30" => "11.0.0",
        "29" => "10.0.0",
        "28" => "9.0.0",
        "27" => "8.1.0",
        "26" => "8.0.0",
        "25" => "7.1.1",
        "24" => "7.0.0",
        "23" => "6.0.0",
        "22" => "5.1.0",
        "21" => "5.0.0",
        "20" | "19" => "4.4.0",
        "18" => "4.3.0",
        "17" => "4.2.2",
        _ => return None,
    })
}

fn read_ini(path: &Path) -> Option<HashMap<String, String>> {
    let text = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
    Some(
        text.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim().into(), value.trim().into()))
            .collect(),
    )
}

fn home() -> Option<PathBuf> {
    [
        std::env::var_os("ANDROID_AVD_HOME").map(PathBuf::from),
        Some(crate::settings::home().join(".android/avd")),
    ]
    .into_iter()
    .flatten()
    .find(|dir| dir.exists())
}

pub fn display_name(image: &str) -> String {
    home()
        .and_then(|home| read_ini(&home.join(format!("{image}.ini"))))
        .and_then(|ini| read_ini(&Path::new(ini.get("path")?).join("config.ini")))
        .and_then(|config| config.get("avd.ini.displayname").cloned())
        .unwrap_or_else(|| image.into())
}

/// Asks a running emulator, through its console, which image it runs.
pub fn running_image(id: &str) -> Option<String> {
    static KNOWN: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
    if let Some(image) = KNOWN.lock().unwrap().get(id) {
        return Some(image.clone());
    }
    let port: u16 = id.strip_prefix("emulator-")?.parse().ok()?;
    let mut console = TcpStream::connect(("127.0.0.1", port)).ok()?;
    console.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    console.write_all(b"avd name\r\n").ok()?;
    let mut output = vec![];
    let mut buffer = [0; 1024];
    let image = loop {
        let read = console.read(&mut buffer).ok().filter(|n| *n > 0)?;
        output.extend_from_slice(&buffer[..read]);
        if let Some(image) = console_answer(&String::from_utf8_lossy(&output)) {
            break image;
        }
    };
    KNOWN.lock().unwrap().insert(id.into(), image.clone());
    Some(image)
}

/// The line before the second `OK`; the first one ends the console's greeting.
fn console_answer(output: &str) -> Option<String> {
    let lines: Vec<&str> = output.lines().map(str::trim).collect();
    let second = lines.iter().enumerate().filter(|(_, line)| **line == "OK").nth(1)?.0;
    Some(lines[second - 1].to_string())
}

fn describe(dir: &Path, problem: Option<&str>) -> Option<Info> {
    let mut details = read_ini(&dir.join("config.ini"))?;
    let ini = match details.get("AvdId") {
        Some(id) => dir.with_file_name(format!("{id}.ini")),
        None => dir.with_extension("ini"),
    };
    details.extend(read_ini(&ini).unwrap_or_default());
    let detail = |name: &str| details.get(name).cloned();
    let id = detail("AvdId").unwrap_or(dir.file_stem()?.to_string_lossy().into_owned());
    Some(Info {
        identifier: None,
        name: detail("avd.ini.displayname").unwrap_or_else(|| id.clone()),
        image: Some(id),
        model: detail("hw.device.name").unwrap_or_default(),
        version: detail("target").and_then(|t| android_version(&t)).map(Into::into),
        vendor: VENDOR.into(),
        platform: Platform::Android,
        status: NOT_RUNNING.into(),
        error_help: problem.map(Into::into),
        tablet: false,
        kind: "Emulator",
        connections: vec![Connection::Local],
        color: None,
        architecture: None,
    })
}

/// All Android emulators, and which of them run.
pub fn images() -> (Vec<Info>, Vec<String>) {
    let emulator = tools::emulator();
    let problem = (!emulator.exists() && tools::home().is_some()).then_some(NO_EMULATOR);
    let home = home();
    let mut images: Vec<Info> = home
        .iter()
        .flat_map(|home| fsx::list(home).into_iter().map(|name| home.join(name)))
        .filter(|dir| dir.extension().is_some_and(|e| e.eq_ignore_ascii_case("avd")))
        .filter_map(|dir| describe(&dir, problem))
        .collect();
    let (virtual_machines, errors) = genymotion::images();
    images.extend(virtual_machines);

    for (id, state) in adb::attached().unwrap_or_default() {
        if state != "device" {
            continue;
        }
        let image = if is_avd(&id) {
            running_image(&id)
        } else if images.iter().any(|image| image.vendor == genymotion::VENDOR) {
            genymotion::image_called(&Adb::new(&id).property("ro.product.model"))
        } else {
            None
        };
        let Some(image) = image else { continue };
        let running = images
            .iter_mut()
            .find(|i| i.image.as_deref().is_some_and(|i| i.eq_ignore_ascii_case(&image)));
        if let Some(running) = running {
            running.identifier = Some(id);
            running.status = RUNNING.into();
            running.kind = "Device";
        }
    }
    (images, errors)
}

fn best(images: Vec<Info>) -> Option<Info> {
    let version = |image: &Info| image.version.as_deref().and_then(semver::coerce);
    let mut best: Option<Info> = None;
    for image in images {
        let better = match &best {
            None => true,
            Some(best) => matches!((version(&image), version(best)), (Some(a), Some(b)) if a > b),
        };
        if better {
            best = Some(image);
        }
    }
    let recent = |v| semver::coerce(OLDEST).is_some_and(|oldest| v >= oldest);
    best.filter(|best| version(best).is_none_or(recent))
}

pub fn start(ctx: &Ctx, wanted: Option<&str>, timeout: Option<u64>) -> Result<()> {
    let (images, _) = images();
    let image = match wanted {
        None => best(images),
        Some(wanted) => images.into_iter().find(|image| {
            [image.image.as_deref(), image.identifier.as_deref(), Some(&image.name)]
                .into_iter()
                .flatten()
                .any(|name| name.eq_ignore_ascii_case(wanted))
        }),
    };
    let Some(image) = image else {
        return Err(fail(match wanted {
            Some(wanted) => {
                format!("No emulator image available for device identifier '{wanted}'.")
            }
            None => "No emulator image available.".into(),
        }));
    };
    if let Some(help) = image.error_help.filter(|help| !help.is_empty()) {
        return Err(fail(help));
    }
    let id = image.image.unwrap_or_default();
    ui::info(format!("Starting Android emulator with image {id}"));
    if image.vendor == genymotion::VENDOR {
        run(genymotion::player()).args(["--vm-name", &id]).detach()?;
    } else {
        let extra: Vec<String> = ctx.settings().get("androidEmulatorStartArgs")
            .and_then(|args| args.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|arg| Some(arg.as_str()?.to_string()))
            .collect();
        run(tools::emulator()).args(["-avd", &id]).args(extra).detach()?;
    }
    wait_until_booted(&id, timeout.unwrap_or(PATIENCE))
}

/// Waits for an image to boot; without limit when `timeout` is 0.
fn wait_until_booted(image: &str, timeout: u64) -> Result<()> {
    let deadline = (timeout > 0).then(|| Instant::now() + Duration::from_secs(timeout));
    let mut serial = None;
    ui::raw("Waiting for emulator device initialization...");
    loop {
        if serial.is_none() {
            let running = images().0.into_iter().find(|i| i.image.as_deref() == Some(image));
            serial = running.filter(Info::is_running).and_then(|i| i.identifier);
        }
        if let Some(serial) = &serial
            && Adb::new(serial).property("dev.bootcomplete").contains('1')
        {
            ui::raw("\n");
            return Ok(());
        }
        if deadline.is_some_and(|deadline| Instant::now() > deadline) {
            ui::raw("\n");
            return Err(fail(NOT_STARTED));
        }
        ui::raw(".");
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_console_names_the_image() {
        let greeting = "Android Console: type 'help'\r\nOK\r\n";
        assert_eq!(console_answer(greeting), None);
        assert_eq!(
            console_answer(&format!("{greeting}Pixel_7\r\nOK\r\n")).as_deref(),
            Some("Pixel_7")
        );
    }

    #[test]
    fn images_are_described_by_their_ini_files() {
        let dir = tempfile::tempdir().unwrap();
        let avd = dir.path().join("Pixel_7.avd");
        fsx::write(&dir.path().join("Pixel_7.ini"), "target=android-34\n").unwrap();
        fsx::write(
            &avd.join("config.ini"),
            "AvdId = Pixel_7\navd.ini.displayname=Pixel 7\nhw.device.name=pixel_7\n",
        )
        .unwrap();
        let info = describe(&avd, None).unwrap();
        assert_eq!((info.name.as_str(), info.model.as_str()), ("Pixel 7", "pixel_7"));
        assert_eq!(info.image.as_deref(), Some("Pixel_7"));
        assert_eq!(info.version.as_deref(), Some("14.0.0"));

        let newer = Info { version: Some("15.0.0".into()), ..info.clone() };
        assert_eq!(best(vec![info, newer]).unwrap().version.as_deref(), Some("15.0.0"));
    }
}
