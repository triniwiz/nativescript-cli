use std::fs::Metadata;
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::{Job, Platform, now};
use crate::config::{CONFIG_JS, CONFIG_TS};
use crate::fsx;
use crate::plugins;

pub const REQUIRES_PLATFORM: &str = "1";
pub const REQUIRES_PREPARE: &str = "2";
pub const PREPARED: &str = "3";

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Changes {
    pub native: bool,
    pub resources: bool,
    pub config: bool,
    pub signing: bool,
}

impl Changes {
    pub fn any(self) -> bool {
        self.native || self.resources || self.config || self.signing
    }
    pub fn require_build(self) -> bool {
        self.resources || self.native
    }
    pub fn require_prepare(self) -> bool {
        self.resources || self.signing
    }
}

/// `.nsprepareinfo`: what the native project was last prepared from.
#[derive(Debug, Clone, Default)]
pub struct PrepareInfo(Map<String, Value>);

fn info_path(job: &Job) -> PathBuf {
    job.root.join(".nsprepareinfo")
}

impl PrepareInfo {
    pub fn read(job: &Job) -> Option<Self> {
        if job.hosted {
            return None;
        }
        match fsx::try_json(&info_path(job))? {
            Value::Object(map) => Some(Self(map)),
            _ => None,
        }
    }

    fn fresh(job: &Job) -> Result<Self> {
        let status = if job.skip_native { REQUIRES_PLATFORM } else { REQUIRES_PREPARE };
        let info = json!({
            "time": "",
            "nativePlatformStatus": status,
            "release": job.release,
            "changesRequireBuild": true,
            "projectFileHash": dependencies_hash(job)?,
            "changesRequireBuildTime": null,
        });
        Ok(Self(info.as_object().cloned().unwrap_or_default()))
    }

    pub fn save(&self, job: &Job) -> Result<()> {
        if job.hosted {
            return Ok(());
        }
        fsx::write_json(&info_path(job), &Value::Object(self.0.clone()))
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key)?.as_str()
    }

    pub fn status(&self) -> &str {
        self.text("nativePlatformStatus").unwrap_or_default()
    }

    pub fn release(&self) -> bool {
        self.0.get("release") == Some(&Value::Bool(true))
    }

    pub fn mark_prepared(&mut self) {
        self.set("nativePlatformStatus", PREPARED);
    }

    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.into(), value.into());
    }
}

fn dependencies_hash(job: &Job) -> Result<String> {
    let package = fsx::read_json(&job.project.dir.join("package.json"))?;
    let mut relevant = Map::new();
    if let Some(dependencies) = package.get("dependencies") {
        relevant.insert("dependencies".into(), dependencies.clone());
    }
    if let Some(native) = job.project.config.at("nativeDependencies") {
        relevant.insert("nativeDependencies".into(), native.to_json());
    }
    Ok(fsx::sha256(Value::Object(relevant).to_string()))
}

#[cfg(unix)]
fn times(meta: &Metadata) -> (i128, i128) {
    use std::os::unix::fs::MetadataExt;
    let ms = |seconds: i64, nanos: i64| seconds as i128 * 1000 + nanos as i128 / 1_000_000;
    (ms(meta.mtime(), meta.mtime_nsec()), ms(meta.ctime(), meta.ctime_nsec()))
}

#[cfg(not(unix))]
fn times(meta: &Metadata) -> (i128, i128) {
    let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let ms = modified.map_or(0, |d| d.as_millis() as i128);
    (ms, ms)
}

struct Since(i128, i128);

impl Since {
    fn of(path: &Path) -> Self {
        let (modified, changed) = std::fs::metadata(path).map_or((0, 0), |m| times(&m));
        Self(modified, changed)
    }

    fn is_newer(&self, meta: &Metadata) -> bool {
        let (modified, changed) = times(meta);
        modified >= self.0 || changed >= self.1
    }

    fn modified(&self, path: &Path) -> bool {
        [std::fs::metadata(path), std::fs::symlink_metadata(path)]
            .iter()
            .flatten()
            .any(|meta| self.is_newer(meta))
    }

    fn any(&self, files: &[PathBuf]) -> bool {
        files
            .iter()
            .any(|f| std::fs::metadata(f).is_ok_and(|m| self.is_newer(&m)))
    }

    fn inside(&self, dir: &Path) -> bool {
        let hidden = dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if hidden || !dir.exists() {
            return false;
        }
        self.modified(dir)
            || fsx::list(dir).into_iter().any(|name| {
                let path = dir.join(name);
                self.modified(&path) || (path.is_dir() && self.inside(&path))
            })
    }
}

fn since_last(job: &Job, info: &mut PrepareInfo) -> Result<Changes> {
    let since = Since::of(&info_path(job));
    let resources = job.resources();
    let mut changes = Changes {
        resources: since.inside(&resources),
        ..Default::default()
    };
    changes.native = plugins::production(&job.project)?
        .iter()
        .filter(|d| d.is_plugin())
        .map(|d| (d, d.platforms_dir(job.platform.plugin_folder())))
        .filter(|(_, dir)| dir.exists())
        .any(|(d, dir)| since.inside(&dir) || since.modified(&d.dir.join("package.json")));
    if !changes.native {
        let hash = dependencies_hash(job)?;
        changes.native = info.text("projectFileHash") != Some(&hash);
        info.set("projectFileHash", hash);
    }
    changes.native |= since.any(
        &[CONFIG_JS, CONFIG_TS, "nsconfig.json"].map(|file| job.project.dir.join(file)),
    );
    let watched: &[&str] = match job.platform {
        Platform::Ios => &["Info.plist", "LaunchScreen.storyboard", "build.xcconfig"],
        Platform::Android => &["AndroidManifest.xml", "app.gradle"],
        _ => &["Info.plist", "app.gradle"],
    };
    let watched: Vec<PathBuf> = watched.iter().map(|file| resources.join(file)).collect();
    changes.config = since.any(&watched);
    Ok(changes)
}

pub fn check(job: &Job) -> Result<(Changes, PrepareInfo)> {
    let (mut changes, mut info) = match PrepareInfo::read(job) {
        Some(mut info) => (since_last(job, &mut info)?, info),
        None => {
            let all = Changes {
                native: true,
                resources: true,
                config: true,
                signing: false,
            };
            (all, PrepareInfo::fresh(job)?)
        }
    };
    if !job.skip_native {
        match job.platform {
            Platform::Android => crate::android::project::check_changes(job, &mut changes),
            _ => crate::ios::project::check_changes(job, &mut changes),
        }
    }
    if info.release() != job.release {
        changes.resources = true;
        changes.config = true;
        info.set("release", job.release);
    }
    changes.config |= changes.resources;
    if changes.any() {
        info.set("changesRequireBuild", changes.require_build());
        let time = now();
        if changes.require_build() {
            info.set("changesRequireBuildTime", time.clone());
        }
        info.set("time", time);
    }
    Ok((changes, info))
}
