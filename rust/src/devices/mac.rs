//! The Mac itself, running the iPad version of an app.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use regex::Regex;

use super::{CONNECTED, Connection, Device, Host, Info, Launch, Search, logs, simctl, stream};
use crate::ctx::Ctx;
use crate::fsx;
use crate::ios::plists;
use crate::native::Platform;
use crate::packages::semver;
use crate::proc::run;
use crate::project::Project;
use crate::ui;

pub const ALIAS: &str = "mac";
const NAME: &str = "My Mac (Designed for iPad)";
const REGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// Whether an iOS runtime has the fixes it needs to run on a Mac.
pub fn is_supported_by(runtime: &str) -> bool {
    let nightly = Regex::new(r"^\d+\.\d+\.\d+-next\.(\d{4}-\d{2}-\d{2})-(\d+)$").unwrap();
    if let Some(version) = nightly.captures(runtime) {
        let build: u64 = version[2].parse().unwrap_or_default();
        return (&version[1], build) >= ("2026-11-11", 43_080_423_883);
    }
    !semver::valid(runtime) || semver::gte(runtime, "9.1.1")
}

/// Where an app built for the Mac is put together: a folder and the name of the project.
pub fn location(project: Option<Project>) -> Option<(PathBuf, String)> {
    let project = project?;
    Some((project.platforms_dir.join("ios/build/mac"), project.name))
}

pub fn device(search: &Search, location: Option<(PathBuf, String)>) -> Result<Vec<Device>> {
    if !cfg!(target_os = "macos") {
        return Ok(vec![]);
    }
    let wanted = search.device.as_deref();
    let by_index = wanted.is_some_and(|w| w.parse::<usize>().is_ok());
    let by_name = matches!(wanted, Some(ALIAS | NAME));
    let maybe_id = wanted.is_some_and(|w| w.len() >= 20);
    if !(search.everything || by_index || by_name || maybe_id) {
        return Ok(vec![]);
    }
    if run("sysctl").args(["-n", "hw.optional.arm64"]).capture()?.trim() != "1" {
        return Ok(vec![]);
    }
    let profile = run("system_profiler").args(["SPHardwareDataType", "-json"]).capture()?;
    let profile = fsx::parse_json(&profile)?;
    let hardware = &profile["SPHardwareDataType"][0];
    let Some(id) = hardware["provisioning_UDID"].as_str() else {
        return Ok(vec![]);
    };
    if !(search.everything || by_index || by_name || wanted == Some(id)) {
        return Ok(vec![]);
    }
    let version = run("sw_vers").arg("-productVersion").capture()?;
    let (folder, name) = location.unwrap_or_default();
    Ok(vec![Device {
        info: Info {
            identifier: Some(id.into()),
            image: Some(ALIAS.into()),
            name: NAME.into(),
            model: hardware["machine_model"].as_str().unwrap_or("Mac").into(),
            version: Some(version.trim().into()),
            vendor: "Apple".into(),
            platform: Platform::Ios,
            status: CONNECTED.into(),
            error_help: None,
            tablet: true,
            kind: "Device",
            connections: vec![Connection::Local],
            color: None,
            architecture: None,
        },
        emulator: true,
        host: Arc::new(Mac {
            id: id.into(),
            wrapper: folder.join(format!("{name}.app")),
            executable: name,
        }),
    }])
}

struct Mac {
    id: String,
    wrapper: PathBuf,
    executable: String,
}

impl Mac {
    fn app_bundle(&self) -> PathBuf {
        self.wrapper.join("Wrapper").join(format!("{}.app", self.executable))
    }

    fn pids(&self, app: &str) -> Vec<u32> {
        let name = regex::escape(&self.executable);
        let output = run("pgrep")
            .args(["-lf", &format!(r"/Wrapper/{name}\.app/{name}( |$)")])
            .try_capture()
            .unwrap_or_default();
        let process =
            Regex::new(&format!(r"^(\d+) (.*/Wrapper/{name}\.app)/{name}(?: |$)")).unwrap();
        let is_app = |bundle: &str| {
            plists::read(&Path::new(bundle).join("Info.plist"))
                .is_ok_and(|plist| plists::string(&plist, "CFBundleIdentifier").as_deref() == Some(app))
        };
        output
            .stdout
            .lines()
            .filter_map(|line| process.captures(line))
            .filter(|found| is_app(&found[2]))
            .filter_map(|found| found[1].parse().ok())
            .collect()
    }

    /// Syncing files into the bundle breaks its seal, and macOS only opens sealed apps.
    fn seal(&self) -> Result<()> {
        let bundle = self.app_bundle();
        let intact =
            run("codesign").args(["--verify", "--strict"]).arg(&bundle).try_capture()?.ok();
        if intact {
            return Ok(());
        }
        let certificates = tempfile::Builder::new().prefix("ios-mac-codesign").tempdir()?;
        let prefix = certificates.path().join("certificate");
        run("codesign")
            .args(["-d", &format!("--extract-certificates={}", prefix.display())])
            .arg(&bundle)
            .capture()?;
        let Some(identity) = crate::native::sha1(&certificates.path().join("certificate0")) else {
            ui::warn(format!(
                "{} has no signing certificate to re-sign it with. Rebuild the app if macOS refuses to launch it.",
                bundle.display()
            ));
            return Ok(());
        };
        run("codesign")
            .args([
                "--force",
                "--sign",
                &identity,
                "--preserve-metadata=identifier,entitlements,flags,runtime",
            ])
            .arg(&bundle)
            .capture()
            .map(drop)
    }
}

impl Host for Mac {
    fn apps(&self) -> Result<Vec<String>> {
        let plist = self.app_bundle().join("Info.plist");
        if !plist.exists() {
            return Ok(vec![]);
        }
        Ok(plists::string(&plists::read(&plist)?, "CFBundleIdentifier").into_iter().collect())
    }

    fn install(&self, _: &Ctx, package: &Path, _: &str) -> Result<()> {
        fsx::remove(&self.wrapper)?;
        fsx::ensure_dir(&self.wrapper.join("Wrapper"))?;
        run("ditto").arg(package).arg(self.app_bundle()).capture()?;
        let target = Path::new("Wrapper").join(format!("{}.app", self.executable));
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, self.wrapper.join("WrappedBundle"))?;
        #[cfg(not(unix))]
        let _ = target;
        Ok(())
    }

    fn uninstall(&self, app: &str) -> Result<()> {
        self.stop(app, None)?;
        fsx::remove(&self.wrapper)
    }

    fn start(&self, launch: &Launch) -> Result<()> {
        self.follow(launch)?;
        if let Err(error) = self.seal() {
            ui::warn(format!(
                "Unable to re-sign {}: {error:#}. Rebuild the app if macOS refuses to launch it.",
                self.app_bundle().display()
            ));
        }
        if let Err(error) = run(REGISTER).arg("-f").arg(&self.wrapper).capture() {
            ui::trace(format!("{error:#}"));
        }
        let debugging: &[&str] =
            if launch.wait_for_debugger { &["--args", "--nativescript-debug-brk"] } else { &[] };
        run("open").arg("-n").arg(&self.wrapper).args(debugging).capture()?;
        if let Some(pid) = self.pids(&launch.app).first() {
            logs::set_pid(&self.id, Some(pid.to_string()));
        }
        Ok(())
    }

    fn follow(&self, launch: &Launch) -> Result<()> {
        logs::set_app(&self.id, &launch.app, launch.project.as_deref(), launch.sources.clone());
        if launch.only_launch { Ok(()) } else { self.open_log() }
    }

    fn stop(&self, app: &str, _: Option<&str>) -> Result<()> {
        for force in [false, true] {
            for pid in self.pids(app) {
                crate::proc::signal(pid, force);
            }
            for _ in 0..40 {
                if self.pids(app).is_empty() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Ok(())
    }

    fn open_log(&self) -> Result<()> {
        let predicate = format!("process == \"{}\" AND {}", self.executable, simctl::LOG_PREDICATE);
        let command = run("/usr/bin/log")
            .args(["stream", "--style", "syslog", "--predicate", &predicate])
            .command();
        let device = self.id.clone();
        let print = move |line: &str| logs::syslog(&device, line);
        stream::follow(&format!("log:{}", self.id), command, print, Duration::from_secs(3))
    }

    fn list_files(&self, path: &str, _: &str) -> Result<Vec<String>> {
        simctl::list_here(path)
    }

    fn read_file(&self, path: &str, _: &str) -> Result<String> {
        fsx::read_text(Path::new(path))
    }

    fn get_file(&self, path: &str, _: &str, to: &Path) -> Result<()> {
        fsx::copy(Path::new(path), to)
    }

    fn put_files(&self, files: &[(PathBuf, String)], _: &str) -> Result<()> {
        simctl::copy_here(files)
    }

    fn delete_file(&self, path: &str, _: &str) -> Result<()> {
        fsx::remove(Path::new(path))
    }

    fn post(&self, notification: &str) -> Result<()> {
        run("notifyutil").args(["-p", notification]).capture().map(drop)
    }

    fn bundle(&self, _: &str) -> Option<PathBuf> {
        Some(self.app_bundle())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_runtimes_do_not_run_on_a_mac() {
        assert!(is_supported_by("9.1.1"));
        assert!(!is_supported_by("9.1.0"));
        assert!(is_supported_by("file:runtime.tgz"));
        assert!(!is_supported_by("9.2.0-next.2026-11-10-99999999999"));
        assert!(is_supported_by("9.2.0-next.2026-11-11-43080423883"));
    }
}
