use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use regex::Regex;

use super::adb::{self, Adb};
use super::{CONNECTED, Connection, Device, Host, Info, Launch, UNREACHABLE, avd, genymotion, logs, stream};
use crate::android::bundletool;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::{KeyStore, Platform};
use crate::packages::semver;

pub const TEMPORARY: &str = "/data/local/tmp";
const PID_PATIENCE: Duration = Duration::from_secs(10);
const TAGS: [&str; 6] = ["chromium", "\"Web Console\"", "JS", "System.err", "TNS.Native", "TNS.Java"];

fn status(state: &str) -> (&str, Option<&'static str>) {
    match state {
        "device" => (CONNECTED, None),
        "offline" => (
            UNREACHABLE,
            Some("The device instance is not connected to adb or is not responding."),
        ),
        "unauthorized" => (UNREACHABLE, Some("Allow USB Debugging on your device.")),
        "recovery" => (
            UNREACHABLE,
            Some(
                "Your device is in recovery mode. This mode is used to recover your phone when it is broken or to install custom roms.",
            ),
        ),
        "no permissions" => {
            (UNREACHABLE, Some("Insufficient permissions to communicate with the device."))
        }
        other => (other, Some("Unknown status")),
    }
}

fn parse_properties(text: &str) -> HashMap<String, String> {
    let property = Regex::new(
        r"(?:\[?ro\.build\.version|ro\.product|ro\.build)\.(.+?)\]?(?::|=)(?:\s*?\[)?(.*?)\]?$",
    )
    .unwrap();
    text.lines()
        .filter_map(|line| property.captures(line.trim_end()))
        .map(|found| (found[1].to_string(), found[2].to_string()))
        .collect()
}

pub fn devices() -> Result<Vec<Device>> {
    adb::start_server()?;
    let attached = adb::attached()?;
    Ok(std::thread::scope(|scope| {
        let devices: Vec<_> = attached
            .iter()
            .map(|(id, state)| scope.spawn(move || describe(id, state)))
            .collect();
        devices.into_iter().filter_map(|device| device.join().ok()).collect()
    }))
}

fn describe(id: &str, state: &str) -> Device {
    let adb = Adb::new(id);
    let details = |command: &[&str]| {
        adb.shell(command).map(|text| parse_properties(&text)).unwrap_or_default()
    };
    let mut details = if state == "device" { details(&["getprop"]) } else { HashMap::new() };
    if state == "device" && !details.contains_key("name") {
        details = parse_properties(&adb.shell(&["cat", "/system/build.prop"]).unwrap_or_default());
    }
    let mut detail = |name: &str| details.remove(name);

    let genymotion = state == "device"
        && genymotion::made(
            &detail("manufacturer").unwrap_or_default(),
            &detail("product").unwrap_or_default(),
        );
    let emulator = state == "device" && (avd::is_avd(id) || genymotion);
    let mut name = detail("name").unwrap_or_default();
    let model = detail("model").unwrap_or_default();
    let mut image = None;
    if genymotion {
        name = model.clone();
        image = genymotion::image_called(&name);
    } else if emulator {
        image = avd::running_image(id);
        name = image.as_deref().map(avd::display_name).unwrap_or_default();
    }
    let version = detail("release")
        .map(|v| if v.eq_ignore_ascii_case("q") { "10.0.0".into() } else { v });
    let tablet = version.as_deref().is_some_and(|v| v.starts_with("3."))
        || detail("characteristics").is_some_and(|c| c.to_lowercase().contains("tablet"));
    let (status, error_help) = status(state);
    Device {
        info: Info {
            identifier: Some(id.into()),
            image,
            name,
            model,
            version: version.clone(),
            vendor: detail("brand").unwrap_or_default(),
            platform: Platform::Android,
            status: status.into(),
            error_help: error_help.map(Into::into),
            tablet,
            kind: if emulator { "Emulator" } else { "Device" },
            connections: vec![if emulator { Connection::Local } else { Connection::Usb }],
            color: None,
            architecture: None,
        },
        emulator,
        host: Arc::new(Android {
            adb,
            logcat_by_pid: version.is_some_and(|v| semver::coerced_gte(&v, "7.0.0")),
        }),
    }
}

#[derive(Clone)]
struct Android {
    adb: Adb,
    logcat_by_pid: bool,
}

impl Android {
    fn log_key(&self) -> String {
        format!("log:{}", self.adb.device)
    }

    fn restarts_key(&self) -> String {
        format!("restarts:{}", self.adb.device)
    }

    fn stop_log(&self) {
        stream::stop(&self.log_key());
        stream::stop(&self.restarts_key());
    }

    fn logcat(&self, args: &[&str]) -> std::process::Command {
        crate::proc::run(crate::android::tools::adb())
            .args(["-s", &self.adb.device, "logcat"])
            .args(args)
            .command()
    }

    fn follow_log(&self, pid: Option<&str>) -> Result<()> {
        let mut args = vec!["-T".to_string(), "1".into()];
        if let Some(pid) = pid.filter(|_| self.logcat_by_pid) {
            args.push(format!("--pid={pid}"));
            for tag in TAGS {
                args.extend(["-s".into(), tag.into()]);
            }
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let device = self.adb.device.clone();
        let print = move |line: &str| logs::android(&device, line);
        stream::follow(&self.log_key(), self.logcat(&args), print, Duration::ZERO)
    }

    fn wait_for_pid(&self, app: &str) -> Result<Option<String>> {
        let deadline = Instant::now() + PID_PATIENCE;
        loop {
            let pid = self.adb.pid(app)?;
            if pid.is_some() || Instant::now() > deadline {
                return Ok(pid);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Shows what the app prints, also after something else restarts it.
    fn follow_app(&self, app: &str) -> Result<()> {
        let device = &self.adb.device;
        let Some(pid) = self.wait_for_pid(app)? else {
            return Err(fail(format!(
                "Unable to find running \"{app}\" application on device \"{device}\"."
            )));
        };
        logs::set_pid(device, Some(pid.clone()));
        self.follow_log(Some(&pid))?;

        let only = format!("--regex=Start.*{app}");
        let args = ["-b", "system", "-T", "1", "-s", "ActivityManager", &only];
        let started = Regex::new(r"Start proc ([0-9]+):(.+?)/").unwrap();
        let (this, app) = (self.clone(), app.to_string());
        let notice = move |line: &str| {
            let restarted = started.captures(line).is_some_and(|s| s[2] == app && s[1] != pid);
            if restarted {
                let (this, app) = (this.clone(), app.clone());
                std::thread::spawn(move || {
                    this.stop_log();
                    let _ = this.follow_app(&app);
                });
            }
        };
        stream::follow(&self.restarts_key(), self.logcat(&args), notice, Duration::ZERO)
    }

    fn flag(&self, app: &str, name: &str) -> Result<()> {
        self.adb.shell(&[&format!("cat /dev/null > {TEMPORARY}/{app}-{name}")]).map(drop)
    }
}

/// The activity that opens an app, from what the package manager says about it.
fn main_activity(dump: &str, app: &str) -> Option<String> {
    let activity =
        Regex::new(&format!(r"{}/([a-zA-Z_0-9]*\.)*[A-Z_$][$\w]*", regex::escape(app))).unwrap();
    Some(activity.find(dump)?.as_str().to_string())
}

impl Host for Android {
    fn apps(&self) -> Result<Vec<String>> {
        let packages = self.adb.shell(&["pm", "list", "packages"])?;
        Ok(packages
            .lines()
            .filter_map(|line| line.trim().strip_prefix("package:"))
            .map(Into::into)
            .collect())
    }

    fn install(&self, ctx: &Ctx, package: &Path, app: &str) -> Result<()> {
        if !app.is_empty() {
            self.adb.shell(&["rm", "-rf", &format!("{TEMPORARY}/{app}")])?;
        }
        if package.extension().is_none_or(|e| e != "aab") {
            return self.adb.run(&["install", "-r", &package.to_string_lossy()]).map(drop);
        }
        let apks = package.with_extension("apks");
        if fsx::mtime(&apks) < fsx::mtime(package) {
            let keys = KeyStore::from(ctx).ok_or_else(|| {
                fail("Unable to install an Android App Bundle without the options for signing it.")
            })?;
            fsx::remove(&apks)?;
            bundletool::build_apks(ctx, package, &apks, &keys)?;
        }
        bundletool::install_apks(ctx, &apks, &self.adb.device)
    }

    fn uninstall(&self, app: &str) -> Result<()> {
        self.adb.attempt(&["shell", "pm", "uninstall", app]).map(drop)
    }

    fn start(&self, launch: &Launch) -> Result<()> {
        let app = &launch.app;
        if launch.wait_for_debugger {
            self.flag(app, "debugbreak")?;
        }
        self.flag(app, "debugger-started")?;
        let dump = self.adb.shell(&["pm", "dump", app, "|", "grep", "-A", "1", "MAIN"])?;
        match main_activity(&dump, app) {
            Some(activity) => {
                let activity = activity.replace('$', "\\$");
                self.adb.shell(&["am", "start", "-n", &activity])?
            }
            None => self.adb.shell(&[
                "monkey",
                "-p",
                app,
                "-c",
                "android.intent.category.LAUNCHER",
                "1",
            ])?,
        };
        if launch.only_launch {
            return Ok(());
        }
        self.follow(launch)
    }

    fn follow(&self, launch: &Launch) -> Result<()> {
        let (device, app) = (&self.adb.device, &launch.app);
        logs::set_app(device, app, launch.project.as_deref(), launch.sources.clone());
        self.follow_app(app)
    }

    fn stop(&self, app: &str, _: Option<&str>) -> Result<()> {
        self.stop_log();
        logs::set_pid(&self.adb.device, None);
        self.adb.shell(&["am", "force-stop", app]).map(drop)
    }

    fn open_log(&self) -> Result<()> {
        self.follow_log(None)
    }

    fn list_files(&self, path: &str, app: &str) -> Result<Vec<String>> {
        let list = ["ls", "-a", path];
        let output = if app.is_empty() {
            self.adb.shell(&list)?
        } else {
            self.adb.shell(&[&["run-as", app], &list[..]].concat())?
        };
        Ok(output.lines().map(|l| l.trim_end().into()).collect())
    }

    fn read_file(&self, path: &str, _: &str) -> Result<String> {
        let copy = tempfile::NamedTempFile::with_prefix("sync")?;
        self.adb.run(&["pull", path, &copy.path().to_string_lossy()])?;
        Ok(String::from_utf8_lossy(&std::fs::read(copy.path())?).into_owned())
    }

    fn get_file(&self, path: &str, _: &str, to: &Path) -> Result<()> {
        self.adb.run(&["pull", path, &to.to_string_lossy()]).map(drop)
    }

    fn put_files(&self, files: &[(PathBuf, String)], _: &str) -> Result<()> {
        use rayon::prelude::*;
        files.par_iter().try_for_each(|(local, remote)| self.adb.push(local, remote))
    }

    fn delete_file(&self, path: &str, _: &str) -> Result<()> {
        self.adb.delete(path)
    }

    fn adb(&self) -> Option<&Adb> {
        Some(&self.adb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_come_in_two_formats() {
        let details = parse_properties(
            "[ro.product.model]: [Pixel 7]\r\n[ro.build.version.release]: [14]\n[ro.empty.x]: []",
        );
        assert_eq!(details["model"], "Pixel 7");
        assert_eq!(details["release"], "14");
        let details = parse_properties("ro.product.brand=google\nro.build.characteristics=tablet");
        assert_eq!(details["brand"], "google");
        assert_eq!(details["characteristics"], "tablet");
    }

    #[test]
    fn activities_are_found_with_their_full_name() {
        let dump = "      android.intent.action.MAIN:\n        1f2 org.app/com.tns.NativeScriptActivity filter 3";
        assert_eq!(
            main_activity(dump, "org.app").as_deref(),
            Some("org.app/com.tns.NativeScriptActivity")
        );
        assert_eq!(main_activity(dump, "org.other"), None);
    }
}
