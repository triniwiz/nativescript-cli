//! Single keys that steer a command while it runs.

use std::cell::Cell;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use anyhow::Result;

use crate::ctx::Ctx;
use crate::native::{Event, Platform};
use crate::proc::run;
use crate::{dispatch, ui};

const CTRL_C: char = '\u{3}';
const WORKFLOW: &str = "Development Workflow";
const HELP: Shortcut = Shortcut { key: '?', about: "Show this help", group: WORKFLOW };

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shortcut {
    pub key: char,
    about: &'static str,
    group: &'static str,
}

fn is_on(name: &str) -> Option<bool> {
    let value = std::env::var(name).ok()?;
    Some(!["0", "false", "off", "no"].contains(&value.to_lowercase().as_str()))
}

/// Whether commands listen to keys, which is opt-in.
fn wanted() -> bool {
    is_on("NS_COMMAND_SHORTCUTS").unwrap_or(false)
}

/// Started by `ns start`, which passes on the keys pressed there.
fn is_nested() -> bool {
    std::env::var("NS_IS_INTERACTIVE").is_ok_and(|v| !v.is_empty())
}

fn usable_terminal() -> bool {
    let is_ci = || {
        ["CI", "JENKINS_HOME"].iter().any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
    };
    std::io::stdin().is_terminal() && is_on("NS_KEY_SHORTCUTS").unwrap_or_else(|| !is_ci())
}

pub fn own_terminal() -> bool {
    wanted() && usable_terminal()
}

#[cfg(unix)]
mod raw {
    use std::sync::Mutex;

    static BEFORE: Mutex<Option<libc::termios>> = Mutex::new(None);

    /// Hands over keys as they are pressed, and leaves the output alone.
    pub fn enter() {
        // SAFETY: termios is plain data that tcgetattr fills in before it is used.
        unsafe {
            let mut now: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut now) != 0 {
                return;
            }
            BEFORE.lock().unwrap().get_or_insert(now);
            now.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
            now.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
            now.c_cc[libc::VMIN] = 1;
            now.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &now);
        }
    }

    pub fn leave() {
        if let Some(before) = BEFORE.lock().unwrap().take() {
            // SAFETY: restores what tcgetattr gave.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &before) };
        }
    }

    pub fn interrupt() {
        // SAFETY: raises a signal this process handles.
        unsafe { libc::raise(libc::SIGINT) };
    }
}

#[cfg(not(unix))]
mod raw {
    pub fn enter() {}
    pub fn leave() {}
    pub fn interrupt() {
        crate::cleanup::run_all();
        std::process::exit(130);
    }
}

pub fn leave_raw_mode() {
    raw::leave();
}

#[cfg(unix)]
fn read_keys(mut each: impl FnMut(char) -> bool) {
    let mut buffer = [0; 64];
    while let Ok(read @ 1..) = std::io::stdin().read(&mut buffer) {
        for key in String::from_utf8_lossy(&buffer[..read]).chars() {
            if !each(key) {
                return;
            }
        }
    }
}

#[cfg(not(unix))]
fn read_keys(mut each: impl FnMut(char) -> bool) {
    if !std::io::stdin().is_terminal() {
        let mut key = [0; 1];
        while let Ok(1) = std::io::stdin().read(&mut key) {
            if !each(key[0] as char) {
                return;
            }
        }
        return;
    }
    let terminal = dialoguer::console::Term::stdout();
    while let Ok(key) = terminal.read_char() {
        if !each(key) {
            return;
        }
    }
}

fn listen(events: Sender<Event>) {
    std::thread::spawn(move || {
        read_keys(|key| {
            if key == CTRL_C {
                raw::leave();
                raw::interrupt();
                return true;
            }
            events.send(Event::Key(key)).is_ok()
        });
    });
}

fn restarts() -> [Shortcut; 3] {
    let shortcut = |key, about| Shortcut { key, about, group: WORKFLOW };
    [
        shortcut('r', "Restart the app"),
        shortcut('R', "Re-prepare and restart the app (rebuilds native app if needed)"),
        shortcut('B', "Rebuild native app and restart"),
    ]
}

const WATCHER: Shortcut = Shortcut { key: 'w', about: "Toggle file watcher", group: WORKFLOW };

fn everything(starting: bool, platform: Option<Platform>) -> Vec<Shortcut> {
    let mut all = vec![];
    for (on, run, open, about_run, about_open) in [
        (Platform::Android, 'a', 'A', "Run Android app", "Open project in Android Studio"),
        (Platform::Ios, 'i', 'I', "Run iOS app", "Open project in Xcode"),
        (Platform::Visionos, 'v', 'V', "Run visionOS app", "Open project in Xcode"),
    ] {
        if platform.is_some_and(|p| p != on) {
            continue;
        }
        if starting {
            all.push(Shortcut { key: run, about: about_run, group: on.title() });
        }
        all.push(Shortcut { key: open, about: about_open, group: on.title() });
    }
    all.extend(restarts());
    all.extend([
        WATCHER,
        Shortcut { key: 'c', about: "Clean project", group: WORKFLOW },
        Shortcut { key: 'n', about: "Install dependencies", group: WORKFLOW },
        HELP,
    ]);
    all
}

/// The keys a command listens to; none when it does not listen.
pub struct Keys {
    shortcuts: Vec<Shortcut>,
    raw: bool,
    announced: Cell<bool>,
}

impl Keys {
    /// For commands that run an app.
    pub fn attach(platform: Option<Platform>, debugging: bool, events: Sender<Event>) -> Self {
        let nested = is_nested() && !debugging;
        if nested && !std::io::stdin().is_terminal() {
            listen(events);
            let shortcuts = everything(false, platform);
            return Self { shortcuts, raw: false, announced: Cell::default() };
        }
        if !usable_terminal() || !(nested || wanted()) {
            return Self { shortcuts: vec![], raw: false, announced: Cell::default() };
        }
        raw::enter();
        listen(events);
        let shortcuts = match nested {
            true => everything(false, platform),
            false => restarts().into_iter().chain([WATCHER, HELP]).collect(),
        };
        Self { shortcuts, raw: true, announced: Cell::default() }
    }

    /// For `ns start`. Gives nothing without a terminal.
    pub fn attach_to_start(events: Sender<Event>) -> Option<Self> {
        if !usable_terminal() {
            return None;
        }
        raw::enter();
        listen(events);
        Some(Self { shortcuts: everything(true, None), raw: true, announced: Cell::default() })
    }

    pub fn hint(&self) {
        if self.raw {
            ui::info(ui::style("2", " › press ? to list shortcuts"));
        }
    }

    pub fn help(&self) {
        let mut groups = vec![];
        let mut lines = vec![];
        for shortcut in &self.shortcuts {
            if !groups.contains(&shortcut.group) {
                groups.push(shortcut.group);
                lines.push(format!(" \n{}\n", ui::style("4;1", shortcut.group)));
            }
            lines.push(format!("   {} — {}", ui::bold(&shortcut.key.to_string()), shortcut.about));
        }
        ui::info(format!(
            "\n  The CLI is {}, you can press the following keys any time (make sure the terminal has focus).\n\n{}\n",
            ui::style("4", "interactive"),
            lines.join("\n")
        ));
    }

    /// Keeps the next key from being announced, for keys that others announce.
    pub fn quietly(&self) {
        self.announced.set(true);
    }

    fn announce(&self, shortcut: &Shortcut) {
        if self.announced.take() {
            return;
        }
        let line = format!(" → {} — {}", shortcut.key, shortcut.about);
        let rule = "─".repeat(ui::visible_width(&line) - 1);
        let dim = |text: &str| ui::style("2", text);
        ui::info(dim(&format!(" ┌{rule}┐")));
        ui::info(format!(
            " {} {} — {}{}",
            dim("→"),
            ui::bold(&shortcut.key.to_string()),
            shortcut.about,
            dim(" │")
        ));
        ui::info(dim(&format!(" └{rule}┘")));
        ui::info("");
    }

    /// Runs what belongs to a key, and reports when that fails.
    pub fn pressed<T>(&self, key: char, act: impl FnOnce() -> Result<Option<T>>) -> Option<T> {
        let Some(shortcut) = self.shortcuts.iter().find(|s| s.key == key) else {
            if self.raw {
                print!("{key}");
                let _ = std::io::stdout().flush();
            }
            return None;
        };
        self.announce(shortcut);
        if *shortcut == HELP {
            self.help();
            return None;
        }
        if self.raw {
            raw::leave();
        }
        let result = act();
        if self.raw {
            raw::enter();
        }
        result.unwrap_or_else(|error| {
            ui::error(format!("{error:#}"));
            None
        })
    }

    /// The keys that stand for another command.
    pub fn run_command(&self, ctx: &Ctx, key: char) -> Result<()> {
        let command = match key {
            'A' => "open|android",
            'I' => "open|ios",
            'V' => "open|visionos",
            'n' => "install",
            _ => return Ok(()),
        };
        dispatch::run_nested(&ctx.with(command, vec![]))
    }
}

pub fn this_program() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| "ns".into())
}

pub fn clean() -> Result<()> {
    run(this_program()).arg("clean").status().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_depend_on_the_platform_and_the_command() {
        let keys = |starting, platform| -> String {
            everything(starting, platform).iter().map(|s| s.key).collect()
        };
        assert_eq!(keys(true, None), "aAiIvVrRBwcn?");
        assert_eq!(keys(false, Some(Platform::Ios)), "IrRBwcn?");
    }
}
