//! Long-running commands whose output is read line by line, one per key.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::cleanup;

static RUNNING: LazyLock<Mutex<HashMap<String, Child>>> = LazyLock::new(Default::default);

pub fn follow(
    key: &str,
    mut command: Command,
    each: impl Fn(&str) + Send + 'static,
    wait_for_first: Duration,
) -> Result<()> {
    let mut running = RUNNING.lock().unwrap();
    if let Some(child) = running.get_mut(key) {
        if matches!(child.try_wait(), Ok(None)) {
            return Ok(());
        }
        cleanup::keep(child.id());
        running.remove(key);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    cleanup::kill(child.id());
    let output = BufReader::new(child.stdout.take().expect("stdout is piped"));
    running.insert(key.into(), child);
    drop(running);

    let (started, first) = channel();
    std::thread::spawn(move || {
        let mut started = Some(started);
        for line in output.split(b'\n') {
            let Ok(line) = line else { break };
            if let Some(started) = started.take() {
                let _ = started.send(());
            }
            let line = String::from_utf8_lossy(&line);
            each(line.strip_suffix('\r').unwrap_or(&line));
        }
    });
    match first.recv_timeout(wait_for_first) {
        Ok(()) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Ok(()),
    }
}

pub fn stop(key: &str) {
    let child = RUNNING.lock().unwrap().remove(key);
    if let Some(mut child) = child {
        cleanup::keep(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
}
