//! Points the file locations in device logs back at the project's sources.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use base64::Engine;
use oxc_sourcemap::{SourceMap, Token};
use regex::Regex;

use crate::fsx;
use crate::native::{Job, Platform};
use crate::packages::semver;

const PREFIX: &str = "file:///";
const LARGEST: u64 = 50_000_000;

struct Map {
    tokens: Vec<Token>,
    sources: Vec<String>,
}

impl Map {
    fn load(bundle: &Path) -> Option<Self> {
        if fsx::size(bundle) > LARGEST {
            return None;
        }
        let mut path = bundle.as_os_str().to_owned();
        path.push(".map");
        let json = match std::fs::read_to_string(&path) {
            Ok(json) => json,
            Err(_) => inline(&std::fs::read_to_string(bundle).ok()?)?,
        };
        Self::parse(&json)
    }

    fn parse(json: &str) -> Option<Self> {
        let map = SourceMap::from_json_string(json).ok()?;
        Some(Self {
            tokens: map.get_tokens().collect(),
            sources: map.get_sources().map(|s| s.unwrap_or_default().to_string()).collect(),
        })
    }

    fn original(&self, line: u32, column: u32) -> Option<(&str, u32, u32)> {
        let line = line.checked_sub(1)?;
        let after = self
            .tokens
            .partition_point(|t| (t.get_dst_line(), t.get_dst_col()) <= (line, column));
        let token = self.tokens.get(after.checked_sub(1)?)?;
        (token.get_dst_line() == line).then_some(())?;
        let source = self.sources.get(token.get_source_id()? as usize)?;
        Some((source, token.get_src_line() + 1, token.get_src_col()))
    }
}

fn inline(bundle: &str) -> Option<String> {
    let (_, url) = bundle.rsplit_once("//# sourceMappingURL=data:application/json;")?;
    let (_, data) = url.lines().next()?.split_once("base64,")?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()?;
    String::from_utf8(bytes).ok()
}

struct Location {
    file: String,
    line: u32,
    column: u32,
    before: String,
    after: String,
}

type Cached = (Option<SystemTime>, Option<Arc<Map>>);

pub struct Sources {
    platform: Platform,
    bundle: PathBuf,
    project: PathBuf,
    app: String,
    device_root: String,
    whole_line: bool,
    maps: Mutex<HashMap<PathBuf, Cached>>,
}

impl Sources {
    pub fn new(job: &Job) -> Self {
        let runtime = job.project.runtime(job.platform.name()).version;
        Self {
            platform: job.platform,
            bundle: job.bundle_dir(),
            project: job.project.dir.clone(),
            app: job.project.app_relative().replace('\\', "/"),
            device_root: format!("data/data/{}/files/app/", job.id()),
            whole_line: runtime
                .as_deref()
                .is_some_and(|v| semver::valid(v) && semver::coerced_gte(v, "6.1.0")),
            maps: Default::default(),
        }
    }

    fn map(&self, bundle: &Path) -> Option<Arc<Map>> {
        let modified = fsx::mtime(bundle);
        modified?;
        let mut maps = self.maps.lock().unwrap();
        if let Some((when, map)) = maps.get(bundle)
            && *when == modified
        {
            return map.clone();
        }
        let map = Map::load(bundle).map(Arc::new);
        maps.insert(bundle.into(), (modified, map.clone()));
        map
    }

    fn original(&self, location: &Location) -> Option<(String, u32, u32)> {
        let map = self.map(&self.bundle.join(&location.file))?;
        let (source, line, column) = map.original(location.line, location.column)?;
        let source = source.replace("webpack:///", "");
        let source = tidy(&source);
        if source.is_empty() {
            return None;
        }
        let source = if source.starts_with("node_modules") || source.starts_with(&format!("{}/", self.app)) {
            source
        } else {
            tidy(&format!("{}/{source}", self.app))
        };
        let path = Path::new(&source);
        let own = path.with_file_name(format!(
            "{}.{}{}",
            path.file_stem()?.to_string_lossy(),
            self.platform.name(),
            path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default(),
        ));
        let source = if self.project.join(&own).exists() { own } else { path.into() };
        Some((source.display().to_string(), line, column))
    }

    fn parse(&self, text: &str) -> Option<Location> {
        let at = text.rfind(PREFIX)?;
        let rest = &text[at + PREFIX.len()..];
        let before = &text[..at];
        if self.platform == Platform::Android {
            let mut separator = ",";
            let mut parts: Vec<String> = rest.split(separator).map(Into::into).collect();
            if parts.len() >= 3 {
                parts[0] = parts[0].replacen('\'', "", 1);
                parts[1] = parts[1].replacen(" line: ", "", 1);
                parts[2] = parts[2].replacen(" column: ", "", 1);
            } else {
                separator = ":";
                parts = rest.split(separator).map(Into::into).collect();
            }
            return Some(Location {
                file: parts[0].strip_prefix(&self.device_root).unwrap_or(&parts[0]).into(),
                line: leading_number(parts.get(1)?)?,
                column: leading_number(parts.get(2)?)?,
                before: before.trim_end_matches('(').into(),
                after: parts[3..].join(separator),
            });
        }
        let parts: Vec<&str> = rest.split(':').collect();
        Some(Location {
            file: parts[0].strip_prefix("app/").unwrap_or(parts[0]).into(),
            line: leading_number(parts.get(1)?)?,
            column: leading_number(parts.get(2)?)?,
            before: before.into(),
            after: parts[3..].join(":"),
        })
    }

    pub fn restore(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len() + 16);
        for line in text.split('\n').filter(|l| !l.is_empty()) {
            match self.parse(line).and_then(|l| Some((self.original(&l)?, l))) {
                None => out.push_str(line),
                Some(((source, row, column), location)) => {
                    let place = format!("file: {source}:{row}:{column}");
                    if self.whole_line {
                        let (first, last) = line.split_at(line.rfind(PREFIX).unwrap_or(0));
                        let position = Regex::new(r"file:///.+?:\d+:\d+").unwrap();
                        out.push_str(first);
                        out.push_str(&position.replace(last, regex::NoExpand(&place)));
                    } else {
                        out.push_str(&location.before);
                        out.push_str(&place);
                        out.push_str(&location.after);
                    }
                }
            }
            out.push('\n');
        }
        out
    }
}

fn leading_number(text: &str) -> Option<u32> {
    let text = text.trim_start();
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    text[..digits].parse().ok()
}

fn tidy(path: &str) -> String {
    let mut parts: Vec<&str> = vec![];
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => drop(parts.pop()),
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAP: &str = r#"{"version":3,"sources":["webpack:///./src/main.ts"],"names":[],"mappings":"AAAA;AACA,IAEI"}"#;

    fn sources(platform: Platform, dir: &Path, whole_line: bool) -> Sources {
        Sources {
            platform,
            bundle: dir.join("bundle"),
            project: dir.into(),
            app: "src".into(),
            device_root: "data/data/org.app/files/app/".into(),
            whole_line,
            maps: Default::default(),
        }
    }

    #[test]
    fn locations_lead_back_to_the_sources() {
        let dir = tempfile::tempdir().unwrap();
        fsx::write(&dir.path().join("bundle/bundle.js"), "a\nb").unwrap();
        fsx::write(&dir.path().join("bundle/bundle.js.map"), MAP).unwrap();
        let ios = sources(Platform::Ios, dir.path(), true);
        assert_eq!(
            ios.restore("at f (file:///app/bundle.js:2:5)\nplain\n"),
            "at f (file: src/main.ts:4:4)\nplain\n"
        );
        fsx::write(&dir.path().join("src/main.ios.ts"), "").unwrap();
        assert_eq!(
            ios.restore("file:///app/bundle.js:1:1: oops"),
            "file: src/main.ios.ts:1:0: oops\n"
        );
        let android = sources(Platform::Android, dir.path(), false);
        assert_eq!(
            android.restore("at (file:///data/data/org.app/files/app/bundle.js:2:4:x"),
            "at file: src/main.ts:4:4x\n"
        );
        assert_eq!(android.restore("file:///other.js:2:4"), "file:///other.js:2:4\n");
    }
}
