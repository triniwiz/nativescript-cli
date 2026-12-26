use std::io::Write;
use std::process::{Child, Stdio};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::ctx::Ctx;
use crate::native::{Event, Platform};
use crate::proc::{self, run};
use crate::shortcuts::{Keys, clean, this_program};
use crate::{cleanup, ui};

fn print_header(version: &str) {
    if std::env::var_os("HIDE_HEADER").is_some_and(|v| !v.is_empty()) {
        return;
    }
    let dim = |text: &str| ui::style("2", text);
    let lines = [
        format!(
            "{}{}{}{}",
            dim("│ "),
            ui::style("96;1", "{N} NativeScript "),
            ui::style("97;1", "CLI"),
            dim(&format!(" [v{version}] "))
        ),
        format!(
            "{}{}{}",
            dim("│ "),
            dim(" → "),
            ui::style("97;1", "Empower JavaScript with native APIs ")
        ),
    ];
    let width = lines.iter().map(|l| ui::visible_width(l)).max().unwrap_or_default();
    let rule = "─".repeat(width - 1);
    ui::info(format!("  {}", dim(&format!("┌{rule}┐"))));
    for line in &lines {
        let gap = " ".repeat(width - ui::visible_width(line));
        ui::info(format!("  {line}{gap}{}", dim("│")));
    }
    ui::info(format!("  {}", dim(&format!("└{rule}┘"))));
}

struct Running {
    platform: Platform,
    child: Arc<Mutex<Child>>,
    keys: std::process::ChildStdin,
}

impl Running {
    fn start(ctx: &Ctx, platform: Platform) -> Result<Self> {
        let mut command = run(this_program())
            .args(["run", platform.name()])
            .args(ctx.string("profileDir").map(|dir| format!("--profile-dir={dir}")))
            .cwd(ctx.project_dir().unwrap_or_else(|| ctx.base_dir()))
            .command();
        for (name, value) in
            [("FORCE_COLOR", "1"), ("HIDE_HEADER", "true"), ("NS_IS_INTERACTIVE", "true")]
        {
            if std::env::var_os(name).is_none() {
                command.env(name, value);
            }
        }
        let mut child = command.stdin(Stdio::piped()).spawn()?;
        cleanup::kill(child.id());
        let keys = child.stdin.take().expect("stdin is piped");
        let child = Arc::new(Mutex::new(child));
        let watched = child.clone();
        std::thread::spawn(move || {
            loop {
                if let Ok(Some(status)) = watched.lock().unwrap().try_wait() {
                    if let Some(code) = status.code().filter(|code| *code != 0) {
                        ui::error(format!(
                            "Running the {} app exited with code {code}.",
                            platform.title()
                        ));
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        Ok(Self { platform, child, keys })
    }

    fn stop(self) {
        let mut child = self.child.lock().unwrap();
        cleanup::keep(child.id());
        proc::terminate(&mut child, Duration::from_secs(10));
    }
}

pub fn start(ctx: &Ctx) -> Result<()> {
    print_header(ctx.version());
    let (sender, events) = channel();
    let Some(keys) = Keys::attach_to_start(sender) else {
        ui::info("Key shortcuts need an interactive terminal. Set NS_KEY_SHORTCUTS=true to override, or run the platform commands directly.");
        return Ok(());
    };
    keys.help();
    let mut running: Vec<Running> = vec![];
    for event in events {
        let Event::Key(key) = event else { continue };
        if "wrRBc".contains(key) {
            keys.quietly();
        }
        keys.pressed(key, || -> Result<Option<()>> {
            match key {
                'a' | 'i' | 'v' => {
                    let platform = match key {
                        'a' => Platform::Android,
                        'i' => Platform::Ios,
                        _ => Platform::Visionos,
                    };
                    running.retain(|r| r.platform != platform);
                    running.push(Running::start(ctx, platform)?);
                }
                'w' | 'r' | 'R' | 'B' => {
                    for app in &mut running {
                        let _ = app.keys.write_all(key.to_string().as_bytes());
                    }
                }
                'c' => {
                    running.drain(..).for_each(Running::stop);
                    clean()?;
                }
                _ => keys.run_command(ctx, key)?,
            }
            Ok(None)
        });
    }
    Ok(())
}
