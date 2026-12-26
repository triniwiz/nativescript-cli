use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use regex::Regex;

use super::logs::{self, Entry};
use super::{CONNECTED, Connection, Device, Host, Info, Launch, NOT_RUNNING, RUNNING, stream};
use crate::cleanup;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::ios::{plists, xcode};
use crate::native::Platform;
use crate::proc::run;
use crate::ui::{self, Level};

pub const LOG_PREDICATE: &str = "senderImagePath contains \"NativeScript\"";
pub const RUN_ARGS: &str = "IOS_SIMULATOR_RUN_ARGS";
const LOG_START: Duration = Duration::from_secs(3);
/// Killing an app on its splash screen can freeze the simulator.
const SPLASH_SCREEN: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
struct Simulator {
    platform: Platform,
    version: String,
    name: String,
    id: String,
    booted: bool,
}

fn parse(list: &str) -> Vec<Simulator> {
    let section = Regex::new(r"^-- (?:(iOS|visionOS|tvOS) (.+)|.*) --$").unwrap();
    let line_of = Regex::new(
        r"^\s+(.*?)\s+\(([0-9A-F]{8}(?:-[0-9A-F]{4}){3}-[0-9A-F]{12})\)\s+\((.*?)\)(\s+\(.*?\))?",
    )
    .unwrap();
    let mut found = vec![];
    let mut current = None;
    for line in list.lines() {
        if let Some(title) = section.captures(line) {
            current = title
                .get(1)
                .and_then(|name| Some((Platform::parse(name.as_str())?, title[2].to_string())));
        } else if let (Some((platform, version)), Some(simulator)) =
            (&current, line_of.captures(line))
            && simulator.get(4).is_none()
        {
            found.push(Simulator {
                platform: *platform,
                version: version.clone(),
                name: simulator[1].into(),
                id: simulator[2].into(),
                booted: &simulator[3] == "Booted",
            });
        }
    }
    found
}

fn simctl(args: &[&str]) -> crate::proc::Run {
    run("xcrun").arg("simctl").args(args)
}

fn list() -> Result<Vec<Simulator>> {
    if !cfg!(target_os = "macos") {
        return Ok(vec![]);
    }
    Ok(parse(&simctl(&["list", "devices"]).capture()?))
}

pub fn booted() -> Vec<String> {
    list().unwrap_or_default().into_iter().filter(|s| s.booted).map(|s| s.id).collect()
}

fn info(simulator: &Simulator) -> Info {
    Info {
        identifier: Some(simulator.id.clone()),
        image: Some(simulator.id.clone()),
        name: simulator.name.clone(),
        model: simulator.name.clone(),
        version: Some(simulator.version.clone()),
        vendor: "Apple".into(),
        platform: simulator.platform,
        status: if simulator.booted { RUNNING } else { NOT_RUNNING }.into(),
        error_help: None,
        tablet: simulator.name.to_lowercase().contains("ipad"),
        kind: "Emulator",
        connections: vec![Connection::Local],
        color: None,
        architecture: None,
    }
}

pub fn images() -> Result<Vec<Info>> {
    let mut simulators = list()?;
    simulators.sort_by(|a, b| a.version.cmp(&b.version));
    Ok(simulators.iter().map(info).collect())
}

pub fn running() -> Result<Vec<Device>> {
    let running = list()?.into_iter().filter(|s| s.booted).map(|simulator| Device {
        info: Info {
            status: CONNECTED.into(),
            model: simulator.name.rsplit('.').next().unwrap_or_default().into(),
            ..info(&simulator)
        },
        emulator: true,
        host: Arc::new(Booted { simulator }),
    });
    Ok(running.collect())
}

fn choose<'a>(
    simulators: &'a [Simulator],
    platform: Platform,
    wanted: Option<&str>,
    sdk: Option<&str>,
    last_used: Option<&str>,
) -> Option<&'a Simulator> {
    if let Some(wanted) = wanted {
        return simulators
            .iter()
            .filter(|s| s.name == wanted || s.id == wanted)
            .max_by_key(|s| sdk == Some(&s.version));
    }
    let mut suitable: Vec<&Simulator> = simulators
        .iter()
        .filter(|s| s.platform == platform && sdk.is_none_or(|sdk| s.version == sdk))
        .collect();
    if suitable.is_empty() {
        suitable = simulators.iter().filter(|s| s.platform == platform).collect();
    }
    let version = |s: &Simulator| crate::packages::semver::coerce(&s.version);
    suitable
        .iter()
        .find(|s| Some(s.id.as_str()) == last_used)
        .or_else(|| {
            suitable
                .iter()
                .rev()
                .max_by(|a, b| {
                    (version(a), a.name.starts_with("iPhone"))
                        .cmp(&(version(b), b.name.starts_with("iPhone")))
                })
        })
        .copied()
}

fn open_window(id: &str) -> Result<()> {
    let selected = run("xcode-select").arg("-p").capture()?;
    let developer = Path::new(selected.trim());
    if xcode::major().is_some_and(|major| major >= 27) {
        return run("open").arg(developer.join("../Applications/DeviceHub.app")).capture().map(drop);
    }
    run("open")
        .arg(developer.join("Applications/Simulator.app"))
        .args(["--args", "-CurrentDeviceUDID", id])
        .capture()
        .map(drop)
}

pub fn start(platform: Platform, wanted: Option<&str>, sdk: Option<&str>) -> Result<()> {
    let simulators = list()?;
    let last_used = run("defaults")
        .args(["read", "com.apple.iphonesimulator", "CurrentDeviceUDID"])
        .capture()
        .ok();
    let last_used = last_used.as_deref().map(str::trim);
    let Some(simulator) = choose(&simulators, platform, wanted, sdk, last_used) else {
        return Err(fail(match wanted {
            Some(wanted) => {
                format!("No simulator image available for device identifier '{wanted}'.")
            }
            None => "Could not find device.".into(),
        }));
    };
    if !simulator.booted {
        simctl(&["boot", &simulator.id]).capture()?;
    }
    open_window(&simulator.id)?;
    simctl(&["bootstatus", &simulator.id]).capture().map(drop)
}

struct Booted {
    simulator: Simulator,
}

static STARTED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);
static DEBUGGERS: LazyLock<Mutex<HashMap<String, std::process::Child>>> =
    LazyLock::new(Default::default);

/// Keeps a native debugger on an app that waits for one, or iOS would end it for not responding.
pub fn attach_debugger(key: String, mut command: Command, script: &str) -> Result<()> {
    use std::io::Write;
    let output = if ui::enabled(Level::Trace) { Stdio::inherit() } else { Stdio::null() };
    let mut debugger = command.stdin(Stdio::piped()).stdout(output).spawn()?;
    cleanup::kill(debugger.id());
    if let Some(input) = &mut debugger.stdin {
        input.write_all(script.as_bytes())?;
    }
    DEBUGGERS.lock().unwrap().insert(key, debugger);
    Ok(())
}

pub fn detach_debugger(key: &str) {
    use std::io::Write;
    let Some(mut debugger) = DEBUGGERS.lock().unwrap().remove(key) else {
        return;
    };
    cleanup::keep(debugger.id());
    if let Some(mut input) = debugger.stdin.take() {
        let _ = input.write_all(b"process detach\nquit\n");
    }
    crate::proc::terminate(&mut debugger, SPLASH_SCREEN);
}

impl Booted {
    fn id(&self) -> &str {
        &self.simulator.id
    }

    fn key(&self, app: &str) -> String {
        format!("{} {app}", self.id())
    }

    fn call(&self, command: &str, args: &[&str]) -> Result<String> {
        simctl(&[&[command, self.id()], args].concat()).capture()
    }

    fn pids(&self, executable: &str) -> Vec<u32> {
        let processes = run("ps").args(["-axo", "pid=,command="]).capture().unwrap_or_default();
        let device = format!("/{}/", self.id());
        let binary = format!("/{executable}.app/{executable}");
        processes
            .lines()
            .filter(|line| line.contains(&device) && line.contains(&binary))
            .filter_map(|line| line.split_whitespace().next()?.parse().ok())
            .collect()
    }

    fn executable(&self, app: &str) -> Option<String> {
        let bundle = self.bundle(app)?;
        plists::string(&plists::read(&bundle.join("Info.plist")).ok()?, "CFBundleExecutable")
    }
}

impl Host for Booted {
    fn apps(&self) -> Result<Vec<String>> {
        let data = crate::settings::home()
            .join("Library/Developer/CoreSimulator/Devices")
            .join(self.id())
            .join("data/Containers/Bundle/Application");
        let app_id = |container: PathBuf| {
            let name = fsx::list(&container).into_iter().find(|name| name.ends_with(".app"))?;
            let plist = plists::read(&container.join(name).join("Info.plist")).ok()?;
            plists::string(&plist, "CFBundleIdentifier")
        };
        Ok(fsx::list(&data).into_iter().filter_map(|name| app_id(data.join(name))).collect())
    }

    fn install(&self, _: &Ctx, package: &Path, _: &str) -> Result<()> {
        let unpacked = tempfile::Builder::new().prefix("simulatorPackage").tempdir()?;
        let mut package = package.to_path_buf();
        if package.extension().is_some_and(|e| e == "zip") {
            run("ditto").args(["-x", "-k"]).arg(&package).arg(unpacked.path()).capture()?;
            package = fsx::list(unpacked.path())
                .into_iter()
                .find(|name| name.ends_with(".app"))
                .map(|name| unpacked.path().join(name))
                .ok_or_else(|| anyhow!("There is no application in {}.", package.display()))?;
        }
        let package = package.to_string_lossy();
        if self.call("install", &[&package]).is_err() {
            self.call("install", &[&package])?;
        }
        Ok(())
    }

    fn uninstall(&self, app: &str) -> Result<()> {
        detach_debugger(&self.key(app));
        if let Err(error) = self.call("uninstall", &[app]) {
            ui::trace(format!("{error:#}"));
        }
        Ok(())
    }

    fn start(&self, launch: &Launch) -> Result<()> {
        let app = &launch.app;
        self.follow(launch)?;
        let extra = std::env::var(RUN_ARGS).unwrap_or_default();
        let mut args = vec!["launch"];
        if launch.wait_for_debugger {
            args.push("-w");
        }
        args.extend([self.id(), app]);
        if launch.wait_for_debugger {
            args.push("--nativescript-debug-brk");
        }
        args.extend(extra.split_whitespace());
        let output = simctl(&args).capture()?;
        STARTED.lock().unwrap().insert(self.key(app), Instant::now());
        let pid = launched_pid(&output, app);
        logs::set_pid(self.id(), pid.clone());
        if let Some(pid) = pid.filter(|_| launch.wait_for_debugger) {
            ui::info(format!("{app}: {}", output.trim()));
            let command = run("xcrun").args(["lldb", "-p", &pid]).command();
            attach_debugger(self.key(app), command, "process continue\n")?;
        }
        Ok(())
    }

    fn follow(&self, launch: &Launch) -> Result<()> {
        let project = launch.project.as_deref();
        logs::set_app(self.id(), &launch.app, project, launch.sources.clone());
        if launch.only_launch { Ok(()) } else { self.open_log() }
    }

    fn stop(&self, app: &str, project: Option<&str>) -> Result<()> {
        detach_debugger(&self.key(app));
        let started = STARTED.lock().unwrap().remove(&self.key(app));
        if let Some(rest) = started.and_then(|s| SPLASH_SCREEN.checked_sub(s.elapsed())) {
            std::thread::sleep(rest);
        }
        let executable = project.map(Into::into).or_else(|| self.executable(app));
        if let Some(executable) = executable {
            for _ in 0..50 {
                let pids = self.pids(&executable);
                if pids.is_empty() {
                    break;
                }
                pids.iter().for_each(|pid| crate::proc::signal(*pid, true));
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if let Err(error) = self.call("terminate", &[app]) {
            ui::trace(format!("{error:#}"));
        }
        Ok(())
    }

    fn open_log(&self) -> Result<()> {
        let mut args = vec!["spawn", self.id(), "log", "stream", "--style"];
        let device = self.id().to_string();
        let key = format!("log:{device}");
        let Some(project) = logs::project_of(&device) else {
            args.extend(["syslog", "--predicate", LOG_PREDICATE]);
            let print = move |line: &str| logs::syslog(&device, line);
            return stream::follow(&key, simctl(&args).command(), print, LOG_START);
        };
        let process = format!("process == {}", serde_json::Value::from(project));
        args.extend(["ndjson", "--predicate", &process]);
        if ui::enabled(Level::Trace) {
            args.extend(["--level", "debug"]);
        } else if ui::enabled(Level::Debug) {
            args.extend(["--level", "info"]);
        }
        let print = move |line: &str| {
            if let Some(entry) = Entry::from_json(line) {
                logs::entry(&device, entry);
            }
        };
        stream::follow(&key, simctl(&args).command(), print, LOG_START)
    }

    fn list_files(&self, path: &str, _: &str) -> Result<Vec<String>> {
        list_here(path)
    }

    fn read_file(&self, path: &str, _: &str) -> Result<String> {
        fsx::read_text(Path::new(path))
    }

    fn get_file(&self, path: &str, _: &str, to: &Path) -> Result<()> {
        fsx::copy(Path::new(path), to)
    }

    fn put_files(&self, files: &[(PathBuf, String)], _: &str) -> Result<()> {
        copy_here(files)
    }

    fn delete_file(&self, path: &str, _: &str) -> Result<()> {
        fsx::remove(Path::new(path))
    }

    fn post(&self, notification: &str) -> Result<()> {
        self.call("notify_post", &[notification]).map(drop)
    }

    fn bundle(&self, app: &str) -> Option<PathBuf> {
        let path = self.call("get_app_container", &[app]).ok()?;
        Some(PathBuf::from(path.trim())).filter(|path| path.exists())
    }
}

fn launched_pid(output: &str, app: &str) -> Option<String> {
    let pid = Regex::new(&format!(r"{}: ?(\d+)", regex::escape(app))).unwrap();
    Some(pid.captures(output)?[1].to_string())
}

pub fn list_here(path: &str) -> Result<Vec<String>> {
    if !Path::new(path).is_dir() {
        bail!("ENOENT: no such file or directory, scandir '{path}'");
    }
    Ok(fsx::list(Path::new(path)))
}

pub fn copy_here(files: &[(PathBuf, String)]) -> Result<()> {
    use rayon::prelude::*;
    files.par_iter().try_for_each(|(local, remote)| fsx::copy(local, Path::new(remote)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "== Devices ==
-- iOS 17.5 --
    iPhone 15 (3CA6E7DD-220E-45E5-B716-1E992B3A429C) (Shutdown)
    iPad Pro (12.9 inch) (F02012C8-6D4D-46FF-90D7-5DF90EF579E8) (Booted)
-- iOS 18.0 --
    iPhone 16 (A99FFFC3-8E19-4DCF-B585-7D9D46B4C16E) (Shutdown)
    iPad Air (A99FFFC3-8E19-4DCF-B585-7D9D46B4C161) (Shutdown)
-- tvOS 18.0 --
    Apple TV (9696A8ED-3020-49FC-90D6-DAFD29A0EA8D) (Shutdown)
-- Unavailable: com.apple.CoreSimulator.SimRuntime.iOS-16-0 --
    iPhone 14 (7FF984D4-0755-432D-BE0E-6EB44F0489CB) (Shutdown) (unavailable, runtime profile not found)
";

    #[test]
    fn simulators_are_listed_per_runtime() {
        let all = parse(LIST);
        assert_eq!(all.len(), 5);
        assert_eq!(all[1].name, "iPad Pro (12.9 inch)");
        assert!(all[1].booted);
        assert_eq!(all[1].version, "17.5");
        assert_eq!(all[4].platform, Platform::Tvos);
    }

    #[test]
    fn a_sensible_simulator_is_chosen() {
        let all = parse(LIST);
        let pick = |platform, wanted, sdk, last| {
            choose(&all, platform, wanted, sdk, last).map(|s| s.name.as_str())
        };
        assert_eq!(pick(Platform::Ios, None, None, None), Some("iPhone 16"));
        assert_eq!(pick(Platform::Ios, None, Some("17.5"), None), Some("iPhone 15"));
        let last = Some("A99FFFC3-8E19-4DCF-B585-7D9D46B4C161");
        assert_eq!(pick(Platform::Ios, None, None, last), Some("iPad Air"));
        assert_eq!(pick(Platform::Tvos, None, None, last), Some("Apple TV"));
        assert_eq!(pick(Platform::Ios, Some("nope"), None, None), None);
        assert_eq!(pick(Platform::Visionos, None, None, None), None);
    }

    #[test]
    fn the_pid_follows_the_app_id() {
        assert_eq!(launched_pid("org.app: 1234\n", "org.app").as_deref(), Some("1234"));
    }
}
