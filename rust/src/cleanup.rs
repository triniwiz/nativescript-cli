//! What has to be undone when the CLI ends, however it ends.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};

use crate::proc::run;
use crate::ui;

#[derive(Debug, Clone, PartialEq)]
enum Task {
    Kill(u32),
    Command(PathBuf, Vec<String>),
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static LEFT_TO_CHILD: AtomicBool = AtomicBool::new(false);
static TASKS: Mutex<Vec<Task>> = Mutex::new(vec![]);

fn add(task: Task) {
    on_interrupt();
    let mut tasks = TASKS.lock().unwrap();
    if !tasks.contains(&task) {
        tasks.push(task);
    }
}

fn forget(task: &Task) {
    TASKS.lock().unwrap().retain(|t| t != task);
}

pub fn kill(pid: u32) {
    add(Task::Kill(pid));
}

pub fn keep(pid: u32) {
    forget(&Task::Kill(pid));
}

pub fn command(program: PathBuf, args: &[&str]) {
    add(Task::Command(program, args.iter().map(|a| a.to_string()).collect()));
}

pub fn exit(code: i32) -> ! {
    crate::shortcuts::leave_raw_mode();
    run_all();
    std::process::exit(code);
}

/// Ctrl-C reaches the program in the foreground too; this lets it decide when to end.
pub fn leave_interrupts_to_child() {
    LEFT_TO_CHILD.store(true, Ordering::Relaxed);
    on_interrupt();
}

pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

pub fn run_all() {
    crate::devices::logs::write_timelines();
    let tasks = std::mem::take(&mut *TASKS.lock().unwrap());
    for task in tasks {
        match task {
            Task::Kill(pid) => crate::proc::signal(pid, false),
            Task::Command(program, args) => {
                if let Err(error) = run(program).args(args).try_capture() {
                    ui::trace(format!("Cleaning up failed: {error:#}"));
                }
            }
        }
    }
}

fn on_interrupt() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let installed = ctrlc::set_handler(|| {
            if LEFT_TO_CHILD.load(Ordering::Relaxed) {
                return;
            }
            INTERRUPTED.store(true, Ordering::Relaxed);
            exit(130);
        });
        if let Err(error) = installed {
            ui::trace(format!("Unable to handle interrupts: {error}"));
        }
    });
}
