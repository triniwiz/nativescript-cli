use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
    Off,
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

pub fn set_level(name: &str) {
    let level = match name.to_ascii_uppercase().as_str() {
        "ALL" | "TRACE" => Level::Trace,
        "DEBUG" => Level::Debug,
        "WARN" => Level::Warn,
        "ERROR" => Level::Error,
        "FATAL" | "MARK" => Level::Fatal,
        "OFF" => Level::Off,
        _ => Level::Info,
    };
    LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn level_name() -> &'static str {
    ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL", "OFF"]
        [LEVEL.load(Ordering::Relaxed) as usize]
}

pub fn enabled(level: Level) -> bool {
    level as u8 >= LEVEL.load(Ordering::Relaxed)
}

pub fn colors() -> bool {
    static COLORS: OnceLock<bool> = OnceLock::new();
    *COLORS.get_or_init(|| {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if std::env::var("FORCE_COLOR").is_ok_and(|v| v == "0") || set("NO_COLOR") {
            false
        } else {
            set("FORCE_COLOR") || std::io::stdout().is_terminal()
        }
    })
}

pub fn style(codes: &str, text: &str) -> String {
    if colors() && !text.is_empty() {
        format!("\x1b[{codes}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

pub fn green(text: &str) -> String {
    style("32", text)
}
pub fn yellow(text: &str) -> String {
    style("33", text)
}
pub fn cyan(text: &str) -> String {
    style("36", text)
}
pub fn grey(text: &str) -> String {
    style("90", text)
}
pub fn red(text: &str) -> String {
    style("31", text)
}
pub fn bold(text: &str) -> String {
    style("1", text)
}

fn write(mut stream: impl Write, text: &str) {
    if let Err(error) = stream.write_all(text.as_bytes()).and_then(|()| stream.flush())
        && error.kind() == std::io::ErrorKind::BrokenPipe
    {
        std::process::exit(0);
    }
}

pub fn raw(text: &str) {
    if enabled(Level::Info) {
        write(std::io::stdout().lock(), text);
    }
}

pub fn info(text: impl AsRef<str>) {
    raw(&format!("{}\n", text.as_ref()));
}

pub fn warn(text: impl AsRef<str>) {
    if enabled(Level::Warn) {
        write(
            std::io::stdout().lock(),
            &format!("{}\n", style("33", text.as_ref())),
        );
    }
}

/// A warning in a box of stars.
pub fn warn_boxed(text: &str) {
    let longest = text.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    let width = (longest + 6) | 1;
    let border = "* ".repeat(width / 2) + "*";
    let row = |text: &str| format!("*  {text:<0$}  *\n", width - 6);
    let rows: String = text.lines().map(|line| row(line.trim())).collect();
    warn(format!("\n{border}\n{}{rows}{}{border}\n", row(""), row("")));
}

pub fn error(text: impl AsRef<str>) {
    if enabled(Level::Error) {
        write(
            std::io::stderr().lock(),
            &format!("{}\n", style("31;1", text.as_ref())),
        );
    }
}

pub fn trace(text: impl AsRef<str>) {
    if enabled(Level::Trace) {
        write(
            std::io::stdout().lock(),
            &format!("{}\n", style("90", text.as_ref())),
        );
    }
}

pub fn markdown(text: &str) {
    info(format!("{}\n", crate::help::render_markdown(text).trim_matches('\n')));
}

pub fn clear_screen() {
    if std::io::stdout().is_terminal() {
        raw("\x1b[2J\x1b[3J\x1b[H");
    }
}

pub fn is_ci() -> bool {
    ["CI", "JENKINS_HOME"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

pub fn is_interactive() -> bool {
    std::io::stdout().is_terminal() && std::io::stdin().is_terminal() && !is_ci()
}

/// An animated line on stderr, erased when dropped. Without a terminal it prints once.
pub struct Spinner {
    text: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Spinner {
    fn start(text: &str, silent: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let animated = !silent && is_interactive() && std::io::stderr().is_terminal();
        if !animated && !silent && !text.is_empty() {
            write(std::io::stderr().lock(), &format!("- {text}\n"));
        }
        let text = Arc::new(Mutex::new(text.to_string()));
        let worker = animated.then(|| {
            let (text, stop) = (text.clone(), stop.clone());
            std::thread::spawn(move || {
                for frame in "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".chars().cycle() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let text = text.lock().unwrap().clone();
                    let line = format!("\r\x1b[2K{} {text}", cyan(&frame.to_string()));
                    write(std::io::stderr().lock(), &line);
                    std::thread::park_timeout(std::time::Duration::from_millis(80));
                }
                write(std::io::stderr().lock(), "\r\x1b[2K");
            })
        });
        Self { text, stop, worker }
    }

    pub fn set(&self, text: &str) {
        *self.text.lock().unwrap() = text.into();
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

#[derive(Clone, Copy)]
pub struct Status {
    pub silent: bool,
}

impl Status {
    fn line(&self, symbol: &str, text: &str) {
        if !self.silent {
            write(std::io::stderr().lock(), &format!("{symbol} {text}\n"));
        }
    }
    pub fn spin(&self, text: &str) -> Spinner {
        Spinner::start(text, self.silent)
    }
    pub fn start(&self, text: &str) {
        self.line("-", text);
    }
    pub fn succeed(&self, text: &str) {
        self.line(&green("✔"), text);
    }
    pub fn fail(&self, text: &str) {
        self.line(&red("✖"), text);
    }
    pub fn warn(&self, text: &str) {
        self.line(&yellow("⚠"), text);
    }
    pub fn info(&self, text: &str) {
        self.line(&style("34", "ℹ"), text);
    }
}

pub fn visible_width(text: &str) -> usize {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c == 'm' {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain.width()
}

pub fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    render_table(head, rows, "31")
}

pub fn render_table(head: &[&str], rows: &[Vec<String>], head_style: &str) -> String {
    let columns = head.len();
    let widths: Vec<usize> = (0..columns)
        .map(|i| {
            rows.iter()
                .filter_map(|r| r.get(i))
                .map(|c| visible_width(c))
                .chain([visible_width(head[i])])
                .max()
                .unwrap_or(0)
        })
        .collect();

    let edge = |left: &str, mid: &str, right: &str| {
        let bars: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        grey(&format!("{left}{}{right}", bars.join(mid)))
    };
    let line = |cells: Vec<String>, codes: Option<&str>| {
        let bar = grey("│");
        let body: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let padded = format!(
                    " {cell}{} ",
                    " ".repeat(widths[i] - visible_width(cell))
                );
                codes.map_or(padded.clone(), |codes| style(codes, &padded))
            })
            .collect();
        format!("{bar}{}{bar}", body.join(&bar))
    };

    let mut out = vec![edge("┌", "┬", "┐")];
    out.push(line(
        head.iter().map(|h| h.to_string()).collect(),
        Some(head_style),
    ));
    for row in rows {
        let mut cells = row.clone();
        cells.resize(columns, String::new());
        out.push(line(cells, None));
    }
    out.push(edge("└", "┴", "┘"));
    out.join("\n")
}

pub fn list_of_names(names: &[&str], conjunction: &str) -> String {
    match names {
        [] => String::new(),
        [only] => only.to_string(),
        [rest @ .., last] => format!("{} {conjunction} {last}", rest.join(", ")),
    }
}

pub fn confirm(message: &str, default: bool) -> bool {
    is_interactive()
        && dialoguer::Confirm::new()
            .with_prompt(message)
            .default(default)
            .interact()
            .unwrap_or(false)
}

pub const NOT_INTERACTIVE: &str = "Console is not interactive and no default action specified.";

fn require_terminal() -> anyhow::Result<()> {
    anyhow::ensure!(
        is_interactive(),
        NOT_INTERACTIVE
    );
    Ok(())
}

pub fn prompt(message: &str) -> anyhow::Result<String> {
    require_terminal()?;
    Ok(dialoguer::Input::<String>::new()
        .with_prompt(message)
        .interact_text()?)
}

pub fn password(message: &str) -> anyhow::Result<String> {
    require_terminal()?;
    Ok(dialoguer::Password::new().with_prompt(message).interact()?)
}

pub fn prompt_or(message: &str, default: &str) -> anyhow::Result<String> {
    if !is_interactive() {
        return Ok(default.into());
    }
    Ok(dialoguer::Input::<String>::new()
        .with_prompt(message)
        .default(default.into())
        .allow_empty(true)
        .interact_text()?)
}

pub fn multi_select(message: &str, items: &[String]) -> anyhow::Result<Vec<usize>> {
    require_terminal()?;
    Ok(dialoguer::MultiSelect::new()
        .with_prompt(message)
        .items(items)
        .interact()?)
}

pub fn select(message: &str, items: &[String]) -> anyhow::Result<usize> {
    select_from(message, items, 0)
}

pub fn select_from(message: &str, items: &[String], first: usize) -> anyhow::Result<usize> {
    require_terminal()?;
    Ok(dialoguer::Select::new()
        .with_prompt(message)
        .items(items)
        .default(first)
        .interact()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_cells_align() {
        let table = table(&["A", "Long"], &[vec!["wide cell".into(), "x".into()]]);
        let widths: Vec<usize> = table.lines().map(visible_width).collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{table}");
    }

    #[test]
    fn names_join_with_a_conjunction() {
        assert_eq!(list_of_names(&["a", "b", "c"], "and"), "a, b and c");
        assert_eq!(list_of_names(&["a"], "or"), "a");
    }
}
