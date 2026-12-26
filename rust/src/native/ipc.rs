use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command};

use anyhow::Result;
use serde_json::Value;

use crate::fsx;

pub struct Channel {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
}

pub type Sender = Box<dyn Write + Send>;

impl Channel {
    pub fn split(self) -> (Messages, Sender) {
        (Messages(BufReader::new(self.reader)), self.writer)
    }

    pub fn messages(self) -> Messages {
        Messages(BufReader::new(self.reader))
    }
}

/// What the child passed to `process.send`, until it exits.
pub struct Messages(BufReader<Box<dyn Read + Send>>);

impl Iterator for Messages {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.0.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if let Ok(message) = fsx::parse_json(&line)
                && !message["cmd"].as_str().is_some_and(|c| c.starts_with("NODE_"))
            {
                return Some(message);
            }
        }
    }
}

pub fn send(sender: &mut Sender, message: &Value) -> std::io::Result<()> {
    sender.write_all(format!("{message}\n").as_bytes())?;
    sender.flush()
}

/// Starts Node with the channel `child_process.fork` would give it.
#[cfg(unix)]
pub fn spawn(mut command: Command) -> Result<(Child, Channel)> {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;

    const CHILD_FD: i32 = 3;
    let (ours, theirs) = UnixStream::pair()?;
    let fd = theirs.as_raw_fd();
    command
        .env("NODE_CHANNEL_FD", CHILD_FD.to_string())
        .env("NODE_CHANNEL_SERIALIZATION_MODE", "json");
    // SAFETY: dup2 and fcntl are async-signal-safe, and `theirs` outlives the spawn.
    unsafe {
        command.pre_exec(move || {
            let done = if fd == CHILD_FD {
                libc::fcntl(fd, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, CHILD_FD)
            };
            match done {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            }
        });
    }
    let child = command.spawn()?;
    drop(theirs);
    let channel = Channel {
        reader: Box::new(ours.try_clone()?),
        writer: Box::new(ours),
    };
    Ok((child, channel))
}

#[cfg(not(unix))]
pub fn spawn(command: Command) -> Result<(Child, Channel)> {
    over_tcp(command)
}

/// The same channel over loopback, for platforms where Node cannot inherit a socket.
#[cfg(any(not(unix), test))]
fn over_tcp(command: Command) -> Result<(Child, Channel)> {
    use anyhow::bail;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let secret = tempfile::NamedTempFile::with_suffix(".cjs")?;
    std::fs::write(secret.path(), include_str!("../../assets/ipc.cjs"))?;
    let token = fsx::sha256(format!("{:?}{:?}", Instant::now(), secret.path()));
    let preload = secret.into_temp_path().keep()?;
    let program = command.get_program().to_owned();
    let args: Vec<_> = command.get_args().map(|a| a.to_owned()).collect();
    let mut wrapped = Command::new(program);
    wrapped.arg("--require").arg(&preload).args(args);
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => wrapped.env(name, value),
            None => wrapped.env_remove(name),
        };
    }
    if let Some(dir) = command.get_current_dir() {
        wrapped.current_dir(dir);
    }
    wrapped.env("NS_IPC_ENDPOINT", format!("{} {token}", listener.local_addr()?.port()));
    let mut child = wrapped.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let connected = loop {
        if let Ok((stream, _)) = listener.accept() {
            stream.set_nonblocking(false)?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut hello = String::new();
            reader.read_line(&mut hello)?;
            if hello.trim() == token {
                break Channel {
                    reader: Box::new(reader),
                    writer: Box::new(stream),
                };
            }
        }
        if let Some(status) = child.try_wait()? {
            bail!("node exited with {status} before it connected");
        }
        if Instant::now() > deadline {
            child.kill()?;
            bail!("node did not connect to the CLI");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    fsx::remove(&preload)?;
    Ok((child, connected))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    const SCRIPT: &str = "process.send({ at: 1, text: 'é' }); process.send('done', () => process.exit(0))";

    fn received(start: fn(Command) -> Result<(Child, Channel)>) -> Vec<Value> {
        let mut command = Command::new("node");
        command.args(["-e", SCRIPT]);
        let (mut child, channel) = start(command).unwrap();
        let messages = channel.messages().collect();
        assert!(child.wait().unwrap().success());
        messages
    }

    #[test]
    fn node_children_can_send_messages() {
        let expected = vec![json!({"at": 1, "text": "é"}), json!("done")];
        assert_eq!(received(spawn), expected);
        assert_eq!(received(over_tcp), expected);
    }
}
