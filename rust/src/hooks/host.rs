//! The Node.js process that runs JavaScript hooks. It starts with the first one and ends with the CLI.

use std::process::{Child, ExitStatus};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::native::ipc::{self, Messages, Sender};
use crate::proc::run as program;

const SOURCE: &str = concat!(
    include_str!("../../assets/node/services.mjs"),
    include_str!("../../assets/node/hook.mjs")
);

static HOST: Mutex<Option<Host>> = Mutex::new(None);

struct Host {
    child: Child,
    messages: Messages,
    sender: Sender,
}

impl Host {
    fn start() -> Result<Self> {
        let command = program("node")
            .args(["--no-warnings", "--input-type=module", "-e", SOURCE, "--"])
            .arg(std::env::current_exe()?)
            .args(std::env::args_os().skip(1))
            .command();
        let (child, channel) =
            ipc::spawn(command).context("Unable to start Node.js, which this hook needs")?;
        let (messages, sender) = channel.split();
        Ok(Self { child, messages, sender })
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// The hook's outcome, or how Node.js ended when the hook ended it.
pub fn run(request: Value) -> Result<std::result::Result<Value, ExitStatus>> {
    let mut slot = HOST.lock().unwrap();
    if !slot.as_mut().is_some_and(Host::is_running) {
        *slot = Some(Host::start()?);
    }
    let host = slot.as_mut().expect("started above");
    let answer = match ipc::send(&mut host.sender, &request) {
        Ok(()) => host.messages.find_map(|mut message| Some(message.get_mut("outcome")?.take())),
        Err(_) => None,
    };
    if let Some(outcome) = answer {
        return Ok(Ok(outcome));
    }
    let status = host.child.wait()?;
    *slot = None;
    Ok(Err(status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx;
    use serde_json::json;

    #[test]
    fn hooks_share_a_process_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let hook = |name: &str, source: &str| {
            fsx::write(&dir.path().join(name), source).unwrap();
            let hook = dir.path().join(name);
            run(json!({ "hook": hook, "hookName": "before-x", "hookArgs": {}, "logLevel": "INFO" })).unwrap()
        };
        let count = "module.exports = (hookArgs) => { hookArgs.count = globalThis.count = (globalThis.count ?? 0) + 1; }";
        assert_eq!(hook("a.js", count).unwrap()["hookArgs"]["count"], 1);
        assert_eq!(hook("b.js", count).unwrap()["hookArgs"]["count"], 2);
        let ended = hook("c.js", "module.exports = () => process.exit(3)").unwrap_err();
        assert_eq!(ended.code(), Some(3));
        assert_eq!(hook("a.js", count).unwrap()["hookArgs"]["count"], 1);
    }
}
