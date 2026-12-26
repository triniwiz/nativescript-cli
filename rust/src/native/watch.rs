use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, SystemTime};

use anyhow::Result;
#[cfg(not(target_os = "macos"))]
use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

#[cfg(target_os = "macos")]
use super::fsevents::Stream;
use super::{Event, Platform};
use crate::fsx;

/// How long files have to be left alone before a change counts as complete.
const SETTLE: Duration = Duration::from_millis(500);

static OWN_WRITES: Mutex<Option<HashMap<PathBuf, Option<SystemTime>>>> = Mutex::new(None);

/// Keeps a file the CLI has just written or deleted from counting as a change.
pub fn wrote(path: &Path) {
    OWN_WRITES
        .lock()
        .unwrap()
        .get_or_insert_default()
        .insert(real(path), fsx::mtime(path));
}

fn is_own_write(path: &Path) -> bool {
    OWN_WRITES
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|own| own.get(path).is_some_and(|time| *time == fsx::mtime(path)))
}

fn real(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => real_dir(parent).join(name),
        _ => path.into(),
    }
}

fn real_dir(dir: &Path) -> PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.into())
}

/// The folders to watch, and whether everything below them matters.
fn folders_of(paths: &[PathBuf]) -> Vec<(PathBuf, bool)> {
    let mut folders = vec![];
    for path in paths {
        // A file is watched through its folder, so replacing it keeps it watched.
        let entry = match path.is_dir() {
            true => (path.clone(), true),
            false => match path.parent() {
                Some(parent) if parent.is_dir() => (parent.into(), false),
                _ => continue,
            },
        };
        if !folders.contains(&entry) {
            folders.push(entry);
        }
    }
    folders
}

#[cfg(target_os = "macos")]
fn watch(
    folders: Vec<(PathBuf, bool)>,
    changed: impl Fn(PathBuf) + Send + Sync + 'static,
) -> Result<Option<Stream>> {
    let folders: Vec<PathBuf> = folders.into_iter().map(|(folder, _)| folder).collect();
    match folders.is_empty() {
        true => Ok(None),
        false => Stream::new(&folders, changed).map(Some),
    }
}

#[cfg(not(target_os = "macos"))]
fn watch(
    folders: Vec<(PathBuf, bool)>,
    changed: impl Fn(PathBuf) + Send + Sync + 'static,
) -> Result<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event
            && !matches!(event.kind, notify::EventKind::Access(_))
        {
            event.paths.into_iter().for_each(&changed);
        }
    })?;
    for (folder, everything) in folders {
        let mode = match everything {
            true => RecursiveMode::Recursive,
            false => RecursiveMode::NonRecursive,
        };
        watcher.watch(&folder, mode)?;
    }
    Ok(watcher)
}

/// Watches files and folders until it is dropped.
pub struct FileWatcher {
    #[cfg(target_os = "macos")]
    _watcher: Option<Stream>,
    #[cfg(not(target_os = "macos"))]
    _watcher: RecommendedWatcher,
}

impl FileWatcher {
    /// Calls `changed` with the paths of each settled batch of changes.
    pub fn new(
        paths: &[PathBuf],
        mut changed: impl FnMut(Vec<PathBuf>) + Send + 'static,
    ) -> Result<Self> {
        let paths: Vec<PathBuf> = paths.iter().map(|p| real(p)).collect();
        let (sender, receiver) = mpsc::channel::<PathBuf>();
        let folders = folders_of(&paths);
        let watcher = watch(folders, move |path| {
            let Some(root) = paths.iter().find(|root| path.starts_with(root)) else {
                return;
            };
            let hidden = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'));
            if !hidden && !path.is_dir() && !is_own_write(&path) {
                let _ = sender.send(path);
            }
        })?;
        std::thread::spawn(move || {
            while let Ok(first) = receiver.recv() {
                let mut batch = vec![first];
                while let Ok(next) = receiver.recv_timeout(SETTLE) {
                    if !batch.contains(&next) {
                        batch.push(next);
                    }
                }
                changed(batch);
            }
        });
        Ok(Self { _watcher: watcher })
    }

    pub fn native(platform: Platform, paths: &[PathBuf], events: Sender<Event>) -> Result<Self> {
        Self::new(paths, move |batch| {
            if let Some(path) = batch.into_iter().next() {
                let _ = events.send(Event::NativeChanged(platform, path));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_arrive_settled_and_without_our_own_writes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("package.json");
        let folder = dir.path().join("Android");
        std::fs::write(&file, "{}").unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let (sender, receiver) = mpsc::channel();
        let _watcher = FileWatcher::new(&[file.clone(), folder.clone()], move |batch| {
            sender.send(batch).unwrap();
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write(folder.join("own"), "x").unwrap();
        wrote(&folder.join("own"));
        std::fs::write(dir.path().join("unrelated"), "x").unwrap();
        std::fs::write(folder.join("theirs"), "x").unwrap();
        let batch = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        let names: Vec<_> = batch.iter().filter_map(|p| p.file_name()).collect();
        assert!(names.contains(&"theirs".as_ref()), "{names:?}");
        assert!(!names.contains(&"unrelated".as_ref()), "{names:?}");
    }
}
