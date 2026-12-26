use std::collections::HashSet;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Stdio};

use anyhow::{Result, anyhow};
use regex::Regex;

use crate::android::tools;
use crate::cleanup;
use crate::errors::fail;
use crate::proc::{Output, run};
use crate::ui;

const ERRORS: &str = include_str!("../../assets/adb-errors.tsv");

fn known_errors(output: &Output) -> Vec<&'static str> {
    ERRORS
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(name, _)| output.stdout.contains(name) || output.stderr.contains(name))
        .map(|(_, description)| description)
        .collect()
}

/// adb, talking to one device.
#[derive(Debug, Clone)]
pub struct Adb {
    pub device: String,
}

impl Adb {
    pub fn new(device: &str) -> Self {
        Self {
            device: device.into(),
        }
    }

    fn call(&self, args: &[&str]) -> crate::proc::Run {
        run(tools::adb()).args(["-s", &self.device]).args(args)
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        let output = self.call(args).try_capture()?;
        let errors = known_errors(&output);
        if errors.is_empty() {
            Ok(output.stdout)
        } else {
            Err(fail(errors.join("\n")))
        }
    }

    /// Like `run`, for commands whose failure is only worth a warning.
    pub fn attempt(&self, args: &[&str]) -> Result<String> {
        let output = self.call(args).try_capture()?;
        let errors = known_errors(&output);
        if !errors.is_empty() {
            ui::warn(errors.join("\n"));
        }
        Ok(output.stdout)
    }

    pub fn shell(&self, args: &[&str]) -> Result<String> {
        self.run(&[&["shell"], args].concat())
    }

    /// Starts adb in the background, with its output piped.
    pub fn spawn(&self, args: &[&str]) -> Result<Child> {
        let child = self
            .call(args)
            .command()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        cleanup::kill(child.id());
        Ok(child)
    }

    pub fn property(&self, name: &str) -> String {
        self.shell(&["getprop", name]).unwrap_or_default().trim().into()
    }

    pub fn push(&self, local: &Path, remote: &str) -> Result<()> {
        let dir = parent(remote);
        self.shell(&["mkdir", "-p", dir])?;
        self.run(&["push", &local.to_string_lossy(), remote])?;
        self.shell(&["chmod", "0777", dir])?;
        Ok(())
    }

    pub fn delete(&self, remote: &str) -> Result<()> {
        self.shell(&["rm", "-rf", remote]).map(drop)
    }

    pub fn pid(&self, app: &str) -> Result<Option<String>> {
        Ok(find_pid(&self.shell(&["ps"])?, app))
    }

    /// The local port that leads to an abstract socket on the device, made if there is none.
    pub fn forward(&self, socket: &str, pick: impl FnOnce() -> Result<u16>) -> Result<u16> {
        let forwards = self.run(&["forward", "--list"])?;
        let port = match forwarded(&forwards, &self.device, socket) {
            Some(port) => port,
            None => {
                let port = pick()?;
                self.run(&["forward", &format!("tcp:{port}"), &format!("localabstract:{socket}")])?;
                port
            }
        };
        cleanup::command(
            tools::adb(),
            &["-s", &self.device, "forward", "--remove", &format!("tcp:{port}")],
        );
        Ok(port)
    }

    pub fn forwarded_port(&self, socket: &str) -> Result<Option<u16>> {
        Ok(forwarded(&self.run(&["forward", "--list"])?, &self.device, socket))
    }

    /// The NativeScript apps that can be debugged right now.
    pub fn debuggable_apps(&self) -> Result<HashSet<String>> {
        let sockets = self.shell(&["cat", "/proc/net/unix"])?;
        let app = Regex::new(r"(?m)@(.+)-(?:debug|inspectorServer)").unwrap();
        Ok(app.captures_iter(&sockets).map(|c| c[1].to_string()).collect())
    }
}

pub fn parent(remote: &str) -> &str {
    match remote.rsplit_once('/') {
        Some(("", _)) => "/",
        Some((dir, _)) => dir,
        None => ".",
    }
}

fn find_pid(processes: &str, app: &str) -> Option<String> {
    let line = Regex::new(&format!(r"^\w*\s*(\d+).*?{}$", regex::escape(app))).unwrap();
    processes
        .lines()
        .find_map(|l| Some(line.captures(l.trim())?[1].to_string()))
}

fn forwarded(list: &str, device: &str, socket: &str) -> Option<u16> {
    let remote = format!("localabstract:{socket}");
    list.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some(device)).then_some(())?;
        let port = words.next()?.strip_prefix("tcp:")?.parse().ok()?;
        (words.next() == Some(&remote)).then_some(port)
    })
}

pub fn free_port() -> Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

pub fn free_port_from(start: u16) -> Result<u16> {
    (start..=65534)
        .find(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .ok_or_else(|| fail("Unable to find free local port."))
}

/// Every attached device or running emulator, with the state adb reports.
pub fn attached() -> Result<Vec<(String, String)>> {
    let output = run(tools::adb()).arg("devices").try_capture()?;
    if !output.stderr.trim().is_empty() && !output.stderr.contains("daemon") {
        return Err(anyhow!(output.stderr));
    }
    Ok(output.stdout.lines().filter_map(attached_line).collect())
}

fn attached_line(line: &str) -> Option<(String, String)> {
    if line.contains("List of devices attached") || line.contains("* daemon ") {
        return None;
    }
    let (id, state) = line.split_once('\t')?;
    Some((id.trim().into(), state.trim().into()))
}

pub fn start_server() -> Result<()> {
    run(tools::adb()).arg("start-server").try_capture().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_and_forwards_are_found_by_app() {
        let processes = "USER PID PPID VSZ RSS WCHAN ADDR S NAME\n\
            u0_a1 412 88 1 2 0 0 S org.app.other\r\n\
            u0_a2 1412 88 1 2 0 0 S org.app\r";
        assert_eq!(find_pid(processes, "org.app").as_deref(), Some("1412"));
        assert_eq!(find_pid(processes, "org"), None);
        let list = "emulator-5554 tcp:4001 localabstract:org.app-livesync\n\
            emulator-5556 tcp:4002 localabstract:org.app-livesync\n";
        assert_eq!(forwarded(list, "emulator-5556", "org.app-livesync"), Some(4002));
        assert_eq!(forwarded(list, "emulator-5556", "org.app"), None);
    }

    #[test]
    fn install_failures_are_explained() {
        let output = Output {
            stderr: "adb: failed to install app.apk: Failure [INSTALL_FAILED_OLDER_SDK: ...]".into(),
            ..Default::default()
        };
        assert_eq!(
            known_errors(&output),
            ["The new package failed because the current SDK version is older than that required by the package."]
        );
    }

    #[test]
    fn attached_devices_come_with_their_state() {
        assert_eq!(attached_line("List of devices attached"), None);
        assert_eq!(attached_line(""), None);
        assert_eq!(
            attached_line("R58M\tunauthorized"),
            Some(("R58M".into(), "unauthorized".into()))
        );
    }
}
