use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Result, anyhow};

use crate::ui;

#[derive(Debug, Default)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// A command line, resolved through PATH and PATHEXT on Windows.
pub struct Run {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    env: Vec<(OsString, OsString)>,
}

pub fn run(program: impl AsRef<OsStr>) -> Run {
    Run {
        program: program.as_ref().into(),
        args: vec![],
        cwd: None,
        env: vec![],
    }
}

impl Run {
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().into());
        self
    }

    pub fn args<S: AsRef<OsStr>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args.extend(args.into_iter().map(|a| a.as_ref().into()));
        self
    }

    pub fn cwd(mut self, dir: impl AsRef<Path>) -> Self {
        self.cwd = Some(dir.as_ref().into());
        self
    }

    pub fn env(mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env.push((name.as_ref().into(), value.as_ref().into()));
        self
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(which(&self.program).unwrap_or(self.program.clone().into()));
        command.args(&self.args);
        command.envs(self.env.iter().map(|(k, v)| (k, v)));
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command
    }

    fn describe(&self) -> String {
        std::iter::once(&self.program)
            .chain(&self.args)
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn spawn_error(&self, error: std::io::Error) -> anyhow::Error {
        match error.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow!("spawn {} ENOENT", self.program.to_string_lossy())
            }
            _ => anyhow!("{}: {error}", self.program.to_string_lossy()),
        }
    }

    fn failure(&self, code: i32, detail: &str) -> anyhow::Error {
        let args: Vec<_> = self.args.iter().map(|a| a.to_string_lossy()).collect();
        let mut message = format!("Command {}", self.program.to_string_lossy());
        if !args.is_empty() {
            message.push_str(&format!(" with arguments {}", args.join(" ")));
        }
        message.push_str(&format!(" exited with code {code}."));
        if !detail.trim().is_empty() {
            message.push_str(&format!(" Error output: \n {detail}"));
        }
        anyhow!(message)
    }

    pub fn try_capture(&self) -> Result<Output> {
        ui::trace(format!("exec: {}", self.describe()));
        let output = self
            .command()
            .stdin(Stdio::null())
            .output()
            .map_err(|e| self.spawn_error(e))?;
        Ok(Output {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    pub fn capture(&self) -> Result<String> {
        let output = self.try_capture()?;
        match output.ok() {
            true => Ok(output.stdout),
            false => Err(self.failure(output.code, &output.stderr)),
        }
    }

    pub fn status(&self) -> Result<i32> {
        ui::trace(format!("spawn: {}", self.describe()));
        let status = self.command().status().map_err(|e| self.spawn_error(e))?;
        Ok(status.code().unwrap_or(-1))
    }

    pub fn inherit(&self) -> Result<()> {
        match self.status()? {
            0 => Ok(()),
            code => Err(self.failure(code, "")),
        }
    }

    /// Streams to the terminal when there is one, and otherwise keeps quiet unless it fails.
    pub fn interactive(&self) -> Result<()> {
        if ui::is_interactive() {
            self.inherit()
        } else {
            self.capture().map(drop)
        }
    }

    pub fn detach(&self) -> Result<()> {
        self.command()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
            .map_err(|e| self.spawn_error(e))
    }
}

/// Ends a process by its id: politely, or at once with `force`.
pub fn signal(pid: u32, force: bool) {
    #[cfg(unix)]
    // SAFETY: sending a signal does not touch this process's memory.
    unsafe {
        libc::kill(pid as i32, if force { libc::SIGKILL } else { libc::SIGTERM });
    }
    #[cfg(not(unix))]
    {
        let mut args = vec!["/pid".to_string(), pid.to_string(), "/T".into()];
        if force {
            args.push("/F".into());
        }
        let _ = run("taskkill").args(args).try_capture();
    }
}

/// Asks a process to stop, and makes it after `patience`.
pub fn terminate(child: &mut std::process::Child, patience: std::time::Duration) {
    #[cfg(unix)]
    {
        // SAFETY: the child has not been waited for, so its pid is still its own.
        if !matches!(child.try_wait(), Ok(Some(_))) {
            unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
        }
        let deadline = std::time::Instant::now() + patience;
        while std::time::Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    #[cfg(not(unix))]
    let _ = patience;
    let _ = child.kill();
    let _ = child.wait();
}

pub fn which(program: &OsStr) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return Some(path.into());
    }
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .map(Into::into)
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| {
        extensions.iter().find_map(|extension| {
            let mut name = program.to_os_string();
            name.push(extension);
            Some(dir.join(name)).filter(|p| p.is_file())
        })
    })
}

pub fn exists(program: &str) -> bool {
    which(OsStr::new(program)).is_some()
}

pub fn open_url(target: &str) -> Result<()> {
    if cfg!(target_os = "macos") {
        run("open").arg(target).detach()
    } else if cfg!(windows) {
        run("cmd").args(["/c", "start", "", target]).detach()
    } else {
        run("xdg-open").arg(target).detach()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn failures_carry_the_command_and_its_output() {
        let error = run("sh")
            .args(["-c", "echo nope >&2; exit 3"])
            .capture()
            .unwrap_err()
            .to_string();
        assert!(error.contains("exited with code 3."), "{error}");
        assert!(error.contains("nope"), "{error}");
        assert_eq!(
            run("no-such-program-here").capture().unwrap_err().to_string(),
            "spawn no-such-program-here ENOENT"
        );
    }
}
