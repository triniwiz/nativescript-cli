//! Everything devices print: what gets shown, and what it tells about the running app.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Value, json};

use super::sourcemap::Sources;
use crate::native::Platform;
use crate::ui::{self, Level};

const HMR_PATIENCE: Duration = Duration::from_secs(10);
const PORT_PATIENCE: Duration = Duration::from_secs(60);
const PIECE_PATIENCE: Duration = Duration::from_millis(500);
const LOST_PIECE: &str = "<…lost…>";
const STDIO: &str = "org.nativescript.stdio";
const NOISE: &str = "NativeScript loaded bundle";

macro_rules! regex {
    ($pattern:expr) => {{
        static REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
        &*REGEX
    }};
}

#[derive(Default)]
struct Device {
    background: &'static str,
    app: String,
    pid: Option<String>,
    project: Option<String>,
    sources: Option<Arc<Sources>>,
    timeline: Option<Vec<Value>>,
    syslog_muted: bool,
}

#[derive(Default)]
struct Hub {
    devices: IndexMap<String, Device>,
    hmr: HashMap<(String, String), Option<bool>>,
    ports: HashMap<(String, String), Result<u16, ()>>,
    pieces: HashMap<String, Pieces>,
    everything: bool,
    classic: bool,
}

static HUB: LazyLock<Mutex<Hub>> = LazyLock::new(Default::default);
static NEWS: Condvar = Condvar::new();

const BACKGROUNDS: [&str; 6] = ["100", "104", "107", "106", "103", "105"];

fn hub() -> MutexGuard<'static, Hub> {
    HUB.lock().unwrap_or_else(|e| e.into_inner())
}

impl Hub {
    fn device(&mut self, id: &str) -> &mut Device {
        let next = self.devices.len();
        self.devices.entry(id.into()).or_insert_with(|| Device {
            background: BACKGROUNDS[next % BACKGROUNDS.len()],
            syslog_muted: true,
            ..Default::default()
        })
    }
}

pub fn show_everything() {
    hub().everything = true;
}

/// `--env.classicLogs`: the lines as they are, without a colour per device.
pub fn classic() {
    hub().classic = true;
}

pub fn set_pid(device: &str, pid: Option<String>) {
    hub().device(device).pid = pid;
}

pub fn set_app(device: &str, app: &str, project: Option<&str>, sources: Option<Arc<Sources>>) {
    let mut hub = hub();
    let device = hub.device(device);
    device.app = app.into();
    if project.is_some() {
        device.project = project.map(Into::into);
    }
    if sources.is_some() {
        device.sources = sources;
    }
}

pub fn project_of(device: &str) -> Option<String> {
    hub().device(device).project.clone()
}

/// Collects `Timeline:` lines, written to a file per device when the command ends.
pub fn record_timeline(device: &str) {
    let mut hub = hub();
    let timeline = &mut hub.device(device).timeline;
    if timeline.is_none() {
        *timeline = Some(vec![]);
    }
}

fn shows_native() -> bool {
    ui::enabled(Level::Debug)
}

fn shows_debug() -> bool {
    ui::enabled(Level::Trace)
}

pub fn android(device: &str, line: &str) {
    let (everything, pid) = {
        let mut hub = hub();
        let everything = hub.everything;
        (everything, hub.device(device).pid.clone())
    };
    let shown = if everything {
        Some(line.to_string())
    } else {
        android_message(line, pid.as_deref())
    };
    if let Some(text) = shown {
        publish(device, Platform::Android, &format!("{text}\n"), line);
    }
}

fn android_message(line: &str, pid: Option<&str>) -> Option<String> {
    if pid.is_some_and(|pid| !line.contains(pid)) {
        return None;
    }
    let found = regex!(r".+?\s+?(?:[A-Z]\s+?)([A-Za-z .]+?)\s*?: (.*)")
        .captures(line)
        .or_else(|| regex!(r"./(.+?)\s*\(\s*\d+?\): (.*)").captures(line))?;
    let (tag, message) = (found[1].trim(), &found[2]);
    Some(match tag {
        "" | "JS" => message.into(),
        _ => format!("{tag}: {message}"),
    })
}

/// One line of `log stream --style syslog` or of a device's syslog.
pub fn syslog(device: &str, line: &str) {
    let shown = {
        let mut hub = hub();
        if hub.everything {
            Some(line.to_string())
        } else {
            let state = hub.device(device);
            let project = state.project.clone();
            syslog_message(line, project.as_deref(), &mut state.syslog_muted, shows_native())
        }
    };
    if let Some(text) = shown {
        publish(device, Platform::Ios, &format!("{text}\n"), line);
    }
}

const APP_OUTPUT: &str = r"([^\s()]+)(?:\(([^\s]*)\))?\[[0-9]+\]";

fn syslog_message(line: &str, project: Option<&str>, muted: &mut bool, native: bool) -> Option<String> {
    if line.is_empty()
        || line.contains("SecTaskCopyDebugDescription")
        || line.contains(NOISE)
        || (line.contains("assertion failed:") && line.contains("libxpc.dylib"))
    {
        return None;
    }
    if let Some(output) = regex!(APP_OUTPUT).captures(line) {
        *muted = Some(&output[1]) != project
            || output.get(2).is_some_and(|image| !image.is_empty() && image.as_str() != "NativeScript");
    }
    if *muted {
        return None;
    }
    let header = regex!(&format!(
        r"^.*(?:<Notice>:[ \t]?|<Error>:[ \t]?|<Warning>:[ \t]?|\(NativeScript\)[ \t]?|{APP_OUTPUT}:[ \t]?)"
    ));
    let line = header.replace(line, "");
    let piece = regex!(r"^\[ns [0-9a-f]{1,8} \d{1,7}/\d{1,7}\](?: |$)");
    if let Some(tag) = regex!(r"^\[org\.nativescript\.stdio:([^\]]*)\](?: |$)").captures(&line) {
        let stream = if tag[1].is_empty() { "stdout" } else { &tag[1] };
        let text = piece.replace(&line[tag[0].len()..], "");
        return native.then(|| format!("{stream}: {}", text.trim_end()));
    }
    let line = piece.replace(&line, "");
    let line = regex!(r"^\s*CONSOLE").replace(&line, "CONSOLE");
    let line = line.trim_end();
    match regex!(r"^\((.+)\) \[com\.apple.+\]").captures(line) {
        Some(sender) if &sender[1] != "NativeScript" => None,
        _ => Some(line.into()),
    }
}

/// A structured entry of Apple's unified log.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub pid: u64,
    pub process: String,
    pub image: String,
    pub level: String,
    pub message: String,
    pub subsystem: String,
    pub category: String,
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

impl Entry {
    /// From a line of `log stream --style ndjson`.
    pub fn from_json(line: &str) -> Option<Self> {
        if !line.starts_with('{') {
            return None;
        }
        let event: Value = serde_json::from_str(line).ok()?;
        if event["eventType"].as_str().is_some_and(|kind| kind != "logEvent") {
            return None;
        }
        let text = |name: &str| event[name].as_str().unwrap_or_default().to_string();
        Some(Self {
            pid: event["processID"].as_u64().unwrap_or_default(),
            process: text("processImagePath"),
            image: text("senderImagePath"),
            level: text("messageType").to_lowercase(),
            message: text("eventMessage"),
            subsystem: text("subsystem"),
            category: text("category"),
        })
    }

    fn from_runtime(&self) -> bool {
        base(&self.image) == "NativeScript"
    }

    fn text(&self, project: Option<&str>, native: bool, debug: bool) -> Option<String> {
        if Some(base(&self.process)) != project {
            return None;
        }
        if self.subsystem == STDIO {
            let stream = if self.category.is_empty() { "stdout" } else { &self.category };
            return native.then(|| format!("{stream}: {}", self.message));
        }
        if self.from_runtime() {
            return (!self.message.contains(NOISE)).then(|| self.message.clone());
        }
        (native && (self.level != "debug" || debug))
            .then(|| format!("{}: {}", base(&self.image), self.message))
    }
}

struct Pieces {
    entry: Entry,
    count: usize,
    texts: BTreeMap<usize, String>,
    version: usize,
}

impl Pieces {
    fn join(self) -> Entry {
        let mut message = String::new();
        let mut next = 0;
        for (index, text) in &self.texts {
            if *index > next {
                message.push_str(LOST_PIECE);
            }
            message.push_str(text);
            next = index + 1;
        }
        if next < self.count {
            message.push_str(LOST_PIECE);
        }
        Entry { message, ..self.entry }
    }
}

fn piece_header(message: &str) -> Option<(String, usize, usize, usize)> {
    let header = regex!(r"^\[ns ([0-9a-f]{1,8}) (\d{1,7})/(\d{1,7})\](?: |$)").captures(message)?;
    let index = header[2].parse::<usize>().ok()?.checked_sub(1)?;
    let count = header[3].parse().ok()?;
    (index < count).then(|| (header[1].to_string(), index, count, header[0].len()))
}

/// Long messages arrive in numbered pieces; the last one, or a pause, completes them.
pub fn entry(device: &str, entry: Entry) {
    let header = entry.from_runtime().then(|| piece_header(&entry.message)).flatten();
    let Some((id, index, count, length)) = header else {
        return show_entry(device, &entry);
    };
    let key = format!("{device}:{}:{id}", entry.pid);
    let mut hub = hub();
    let mut unfinished = None;
    if hub.pieces.get(&key).is_some_and(|p| p.count != count) {
        unfinished = hub.pieces.remove(&key);
    }
    let pieces = hub.pieces.entry(key.clone()).or_insert_with(|| Pieces {
        entry: entry.clone(),
        count,
        texts: BTreeMap::new(),
        version: 0,
    });
    pieces.texts.entry(index).or_insert_with(|| entry.message[length..].into());
    pieces.version += 1;
    let (version, complete) = (pieces.version, pieces.texts.len() == count);
    if index == 0 {
        pieces.entry = entry;
    }
    let complete = if complete { hub.pieces.remove(&key) } else { None };
    drop(hub);
    for pieces in unfinished.into_iter().chain(complete) {
        show_entry(device, &pieces.join());
    }
    let device = device.to_string();
    if version == 1 && count > 1 {
        std::thread::spawn(move || give_up_waiting(&device, &key));
    }
}

fn give_up_waiting(device: &str, key: &str) {
    let mut seen = 1;
    loop {
        std::thread::sleep(PIECE_PATIENCE);
        let mut hub = hub();
        match hub.pieces.get(key).map(|p| p.version) {
            None => return,
            Some(version) if version != seen => seen = version,
            Some(_) => {
                let pieces = hub.pieces.remove(key);
                drop(hub);
                if let Some(pieces) = pieces {
                    show_entry(device, &pieces.join());
                }
                return;
            }
        }
    }
}

fn show_entry(device: &str, entry: &Entry) {
    let (project, everything) = {
        let mut hub = hub();
        let everything = hub.everything;
        (hub.device(device).project.clone(), everything)
    };
    let native = everything || shows_native();
    if let Some(text) = entry.text(project.as_deref(), native, everything || shows_debug()) {
        publish(device, Platform::Ios, &format!("{text}\n"), &text);
    }
}

fn publish(device: &str, platform: Platform, shown: &str, line: &str) {
    let (sources, background, classic) = {
        let mut hub = hub();
        let classic = hub.classic;
        let state = hub.device(device);
        (state.sources.clone(), state.background, classic)
    };
    let shown = match sources {
        Some(sources) => sources.restore(shown),
        None => shown.into(),
    };
    if shown.is_empty() {
        return;
    }
    if let Some(timeline) = &mut hub().device(device).timeline {
        timeline.extend(shown.lines().filter_map(trace_event));
    }
    print(&shown, background, classic);
    learn(device, platform, line);
}

fn print(text: &str, background: &str, classic: bool) {
    if classic {
        return ui::raw(text);
    }
    let mut out = String::new();
    for message in messages(text) {
        let (level, text) = styled(&message);
        for line in text.split('\n') {
            out.push_str(&ui::style(background, " "));
            out.push(' ');
            out.push_str(&if level.is_empty() { line.into() } else { ui::style(level, line) });
            out.push('\n');
        }
    }
    let _ = std::io::stdout().lock().write_all(out.as_bytes());
}

fn messages(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(at) = memchr::memmem::find(rest.as_bytes(), b"\nCONSOLE") {
        out.push(rest[..at].to_string());
        rest = &rest[at + 1..];
    }
    out.push(rest.into());
    out
}

fn styled(message: &str) -> (&'static str, String) {
    let level = regex!(r"^CONSOLE (LOG|INFO|WARN|ERROR|TRACE|INFO( .+)|TIME):\s").captures(message);
    let Some(level) = level else {
        let style = if message.starts_with("Trace:") { "90" } else { "" };
        return (style, message.trim_end().into());
    };
    let rest = &message[level[0].len()..];
    if let Some(label) = level.get(2) {
        return ("92", format!("{}: {rest}", label.as_str().trim()).trim_end().into());
    }
    let style = match &level[1] {
        "INFO" => "96",
        "WARN" => "93",
        "ERROR" => "91",
        "TRACE" => "90",
        "TIME" => "92",
        _ => "",
    };
    (style, rest.trim_end().into())
}

/// Picks up what the runtime says about hot updates, the debugger and crashes.
fn learn(device: &str, platform: Platform, text: &str) {
    let mut hub = hub();
    for line in text.lines() {
        if let Some(found) = regex!(r"([a-z A-Z]*) hmr hash ([a-z0-9]*)\.").captures(line) {
            let applied = match found[1].trim() {
                "Successfully applied update with" => Some(true),
                "Cannot apply update with" => Some(false),
                _ => None,
            };
            if applied.is_some() {
                hub.hmr.insert((device.into(), found[2].into()), applied);
            }
        }
        if let Some(found) = regex!(r"\[HMR\]\[(.+)\]\s*(\w+)\s*\|").captures(line) {
            let applied = match &found[2] {
                "success" => Some(true),
                "failure" => Some(false),
                _ => None,
            };
            if applied.is_some() {
                hub.hmr.insert((device.into(), found[1].into()), applied);
            }
        }
        if platform == Platform::Android {
            continue;
        }
        let opened =
            regex!(r"NativeScript debugger has opened inspector socket on port (\d+?) for (.*)[.]");
        if let Some(found) = opened.captures(line)
            && let Ok(port) = found[1].parse()
        {
            hub.ports.insert((device.into(), found[2].into()), Ok(port));
        }
        let crashed = line.contains("Fatal JavaScript exception - application has been terminated");
        if crashed {
            let app = hub.device(device).app.clone();
            hub.ports.insert((device.into(), app), Err(()));
        }
        if crashed || line.contains("Failed to refresh the application with RefreshRequest.") {
            for ((id, _), status) in &mut hub.hmr {
                if id == device && status.is_none() {
                    *status = Some(false);
                }
            }
        }
    }
    NEWS.notify_all();
}

fn wait<T>(patience: Duration, mut ready: impl FnMut(&mut Hub) -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + patience;
    let mut hub = hub();
    loop {
        if let Some(value) = ready(&mut hub) {
            return Some(value);
        }
        let left = deadline.checked_duration_since(Instant::now())?;
        hub = NEWS.wait_timeout(hub, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}

pub fn expect_hmr(device: &str, hash: &str) {
    hub().hmr.insert((device.into(), hash.into()), None);
}

/// Whether the app took a hot update, or nothing when it never said.
pub fn hmr_status(device: &str, hash: &str) -> Option<bool> {
    let key = (device.to_string(), hash.to_string());
    wait(HMR_PATIENCE, |hub| hub.hmr.get(&key).copied().flatten())
}

pub fn forget_port(device: &str, app: &str) {
    hub().ports.remove(&(device.into(), app.into()));
}

/// The port an app's debugger listens on; an error when the app died instead.
pub fn debugger_port(device: &str, app: &str) -> Option<Result<u16, ()>> {
    let key = (device.to_string(), app.to_string());
    let port = wait(PORT_PATIENCE, |hub| hub.ports.get(&key).copied());
    if port.is_none() {
        ui::warn(format!(
            "NativeScript debugger was not able to get inspector socket port on device {device} for application {app}."
        ));
    }
    port
}

fn trace_event(line: &str) -> Option<Value> {
    let timeline =
        regex!(r"Timeline:\s*(\d*.?\d*ms:\s*)?([^:]*:)?(.*)\((\d*.?\d*)ms\.?\s*-\s*(\d*.\d*)ms\.?\)");
    let found = timeline.captures(line.trim())?;
    let from: f64 = found[4].parse().ok()?;
    let to: f64 = found[5].parse().ok()?;
    let domain = found.get(2).map(|d| d.as_str().trim().replacen(':', "", 1));
    Some(json!({
        "pid": 1,
        "tid": 1,
        "ts": from * 1000.0,
        "dur": (to - from) * 1000.0,
        "name": found[3].trim(),
        "cat": domain.as_deref().unwrap_or("default"),
        "ph": "X",
    }))
}

pub fn write_timelines() {
    let recorded: Vec<(String, Vec<Value>)> = hub()
        .devices
        .iter_mut()
        .filter_map(|(id, device)| Some((id.clone(), device.timeline.take()?)))
        .filter(|(_, timeline)| !timeline.is_empty())
        .collect();
    if recorded.is_empty() {
        return;
    }
    ui::info("\n\nWriting timeline data to json...");
    for (device, timeline) in recorded {
        let name = format!("timeline-{device}.json");
        let path = std::env::current_dir().unwrap_or_default().join(&name);
        match crate::fsx::write_json(&path, &timeline.into()) {
            Ok(()) => ui::info(format!(
                "Timeline data for device {} written to {}",
                ui::cyan(&device),
                ui::green(&name)
            )),
            Err(error) => ui::warn(format!("Unable to write {name}: {error:#}")),
        }
    }
    ui::info(ui::green(
        "\n\nTo view the timeline data, open the following URL in Chrome, and load the json file:",
    ));
    ui::info(ui::green("devtools://devtools/bundled/inspector.html?panel=timeline\n\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_lines_lose_their_header() {
        let line = "01-02 10:11:12.131  4242  4242 I JS      : hello";
        assert_eq!(android_message(line, Some("4242")).as_deref(), Some("hello"));
        assert_eq!(android_message(line, Some("7")), None);
        assert_eq!(
            android_message("W/System.err( 1861): at java", None).as_deref(),
            Some("System.err: at java")
        );
    }

    #[test]
    fn syslog_shows_only_the_app() {
        let mut muted = true;
        let mut read = |line: &str| syslog_message(line, Some("demo"), &mut muted, false);
        assert_eq!(
            read("Jan  2 10:11:12 Mac demo(NativeScript)[4242] <Notice>: CONSOLE LOG: hi ").as_deref(),
            Some("CONSOLE LOG: hi")
        );
        assert_eq!(read("more of it").as_deref(), Some("more of it"));
        assert_eq!(read("Jan  2 10:11:12 Mac other[1] <Notice>: x"), None);
        assert_eq!(read("more of the other"), None);
    }

    fn entry_of(image: &str, message: &str) -> Entry {
        Entry {
            process: "/a/demo.app/demo".into(),
            image: image.into(),
            message: message.into(),
            level: "debug".into(),
            ..Default::default()
        }
    }

    #[test]
    fn entries_are_filtered_by_where_they_come_from() {
        let runtime = entry_of("/f/NativeScript", "CONSOLE LOG: a");
        assert_eq!(runtime.text(Some("demo"), false, false).as_deref(), Some("CONSOLE LOG: a"));
        assert_eq!(runtime.text(Some("other"), true, true), None);
        let native = entry_of("/f/UIKitCore", "x");
        assert_eq!(native.text(Some("demo"), true, false), None);
        assert_eq!(native.text(Some("demo"), true, true).as_deref(), Some("UIKitCore: x"));
        let printed = Entry { subsystem: STDIO.into(), ..entry_of("/a/demo", "p") };
        assert_eq!(printed.text(Some("demo"), true, false).as_deref(), Some("stdout: p"));
        assert_eq!(printed.text(Some("demo"), false, false), None);
    }

    #[test]
    fn missing_pieces_leave_a_mark() {
        assert_eq!(piece_header("[ns 1f 2/3] b"), Some(("1f".into(), 1, 3, 12)));
        assert_eq!(piece_header("[ns 1f 4/3] b"), None);
        let pieces = Pieces {
            entry: Entry::default(),
            count: 4,
            texts: [(0, "a".to_string()), (2, "c".to_string())].into(),
            version: 2,
        };
        assert_eq!(pieces.join().message, "a<…lost…>c<…lost…>");
    }

    #[test]
    fn console_levels_become_colours() {
        assert_eq!(styled("CONSOLE WARN: careful\n"), ("93", "careful".into()));
        assert_eq!(styled("CONSOLE INFO boot: 3ms"), ("92", "boot: 3ms".into()));
        assert_eq!(styled("plain "), ("", "plain".into()));
        assert_eq!(
            messages("CONSOLE LOG: a\nb\nCONSOLE LOG: c\n"),
            ["CONSOLE LOG: a\nb", "CONSOLE LOG: c\n"]
        );
    }

    #[test]
    fn hot_updates_and_ports_are_noticed() {
        expect_hmr("d1", "abc");
        learn("d1", Platform::Ios, "CONSOLE LOG: [HMR][abc] success | took 1ms");
        assert_eq!(hmr_status("d1", "abc"), Some(true));
        expect_hmr("d1", "def");
        learn("d1", Platform::Ios, "Fatal JavaScript exception - application has been terminated.");
        assert_eq!(hmr_status("d1", "def"), Some(false));
        learn(
            "d1",
            Platform::Ios,
            "NativeScript debugger has opened inspector socket on port 18183 for org.app.",
        );
        assert_eq!(debugger_port("d1", "org.app"), Some(Ok(18183)));
    }

    #[test]
    fn timelines_become_trace_events() {
        let event = trace_event("Timeline: 1.5ms: Runtime: load x  (10.5ms. - 12ms.)").unwrap();
        assert_eq!(event["cat"], "Runtime");
        assert_eq!(event["name"], "load x");
        assert_eq!(event["dur"], 1500.0);
    }
}
