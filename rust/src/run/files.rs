//! Which bundled files belong on a device, and what they are called there.

use std::path::{Path, PathBuf};

use regex::Regex;

use crate::native::{Job, Platform, bundler};
use crate::ui;

/// A bundled file or folder, and its path relative to the app's folder on the device.
#[derive(Debug, Clone, PartialEq)]
pub struct Local {
    pub path: PathBuf,
    pub device: String,
}

/// The name without its platform or configuration qualifier, or nothing when it is for another one.
fn device_name(name: &str, platform: Platform) -> Option<String> {
    let qualified = |values: &str, wanted: &str| {
        let pattern = Regex::new(&format!(r"(?i)^(.+?)\.({values})(\..+?)$")).unwrap();
        pattern
            .captures(name)
            .map(|p| p[2].eq_ignore_ascii_case(wanted).then(|| format!("{}{}", &p[1], &p[3])))
    };
    qualified("ios|android|visionos|tvos", platform.name())
        .or_else(|| qualified("debug|release", "debug"))
        .unwrap_or_else(|| Some(name.into()))
}

pub fn unix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub fn local(job: &Job, path: &Path) -> Option<Local> {
    let relative = bundler::relative_to_bundle(job, path)?;
    let device = if job.project.bundler() == "vite" {
        unix(relative)
    } else {
        let name = device_name(&relative.file_name()?.to_string_lossy(), job.platform)?;
        unix(&relative.with_file_name(name))
    };
    Some(Local { path: path.into(), device })
}

pub fn everything(job: &Job) -> Vec<Local> {
    let dir = job.bundle_dir();
    walkdir::WalkDir::new(&dir)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_map(|entry| local(job, entry.ok()?.path()))
        .collect()
}

pub fn some(job: &Job, files: &[PathBuf]) -> Vec<Local> {
    files.iter().filter_map(|file| local(job, file)).collect()
}

pub fn report(files: &[Local], device: &str) {
    if files.len() >= 10 {
        return ui::info(format!("Successfully transferred all files on device {device}."));
    }
    for file in files {
        let name = file.path.file_name().unwrap_or_default().to_string_lossy();
        ui::info(format!("Successfully transferred {} on device {device}.", ui::yellow(&name)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualifiers_are_dropped_or_exclude_the_file() {
        let name = |name| device_name(name, Platform::Ios);
        assert_eq!(name("app.css").as_deref(), Some("app.css"));
        assert_eq!(name("app.ios.css").as_deref(), Some("app.css"));
        assert_eq!(name("app.android.css"), None);
        assert_eq!(name("app.debug.js").as_deref(), Some("app.js"));
        assert_eq!(name("app.release.js"), None);
        assert_eq!(name("bundle.abc.hot-update.js").as_deref(), Some("bundle.abc.hot-update.js"));
    }
}
