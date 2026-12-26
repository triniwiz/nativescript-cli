use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

pub fn read_text(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("Unable to read {}", path.display()))
}

pub fn parse_json(text: &str) -> Result<Value> {
    let mut bytes = text.trim_start_matches('\u{feff}').as_bytes().to_vec();
    Ok(simd_json::serde::from_slice(&mut bytes)?)
}

pub fn read_json(path: &Path) -> Result<Value> {
    parse_json(&read_text(path)?)
        .with_context(|| format!("{} is not valid JSON", path.display()))
}

pub fn try_json(path: &Path) -> Option<Value> {
    parse_json(&fs::read_to_string(path).ok()?).ok()
}

pub fn write(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    fs::write(path, contents).with_context(|| format!("Unable to write {}", path.display()))
}

fn indentation(existing: Option<&str>) -> String {
    existing
        .and_then(|text| Regex::new(r"^\{[\n\r]*([ \t]+)").unwrap().captures(text.trim()))
        .map(|c| c[1].to_string())
        .filter(|i| i.starts_with(' '))
        .unwrap_or_else(|| "\t".into())
}

pub fn to_json(value: &Value, indent: &str) -> String {
    use serde::Serialize;
    let mut out = vec![];
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    value.serialize(&mut serializer).expect("JSON values serialize");
    String::from_utf8(out).expect("JSON is UTF-8")
}

/// Keeps the indentation of the file it replaces, and package.json's final newline.
pub fn write_json(path: &Path, value: &Value) -> Result<()> {
    let existing = fs::read_to_string(path).ok();
    let mut text = to_json(value, &indentation(existing.as_deref()));
    if path.file_name().is_some_and(|n| n == "package.json") {
        let crlf = existing.is_some_and(|e| e.contains("\r\n"));
        text.push_str(if crlf { "\r\n" } else { "\n" });
    }
    write(path, text)
}

pub fn ensure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("Unable to create {}", path.display()))
}

pub fn remove(path: &Path) -> Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(_) => return Ok(()),
    };
    match result {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("Unable to delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Copies a file or a whole tree onto `to`, replacing what is there.
pub fn copy(from: &Path, to: &Path) -> Result<()> {
    if from == to {
        return Ok(());
    }
    if !from.is_dir() {
        if let Some(parent) = to.parent() {
            ensure_dir(parent)?;
        }
        fs::copy(from, to)
            .with_context(|| format!("Unable to copy {} to {}", from.display(), to.display()))?;
        return Ok(());
    }
    ensure_dir(to)?;
    for entry in WalkDir::new(from).min_depth(1) {
        let entry = entry?;
        let target = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            ensure_dir(&target)?;
        } else if entry.file_type().is_symlink() {
            link(&fs::read_link(entry.path())?, &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("Unable to copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

pub fn link(target: &Path, at: &Path) -> Result<()> {
    remove(at)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, at)?;
    #[cfg(windows)]
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, at)?;
    } else {
        std::os::windows::fs::symlink_file(target, at)?;
    }
    Ok(())
}

pub fn list(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub fn files(dir: &Path) -> Vec<PathBuf> {
    files_where(dir, |_| true)
}

pub fn files_where(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    WalkDir::new(dir)
        .sort_by_file_name()
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || keep(e.path()))
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .collect()
}

pub fn is_empty_dir(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
}

pub fn size(path: &Path) -> u64 {
    WalkDir::new(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(data: impl AsRef<[u8]>) -> String {
    hex(&Sha256::digest(data.as_ref()))
}

pub fn file_sha256(path: &Path) -> Result<String> {
    Ok(sha256(fs::read(path)?))
}

pub fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// `path.resolve(base, path)`: lexical, so it works for paths that do not exist.
pub fn resolve(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

pub fn absolute(path: impl AsRef<Path>) -> PathBuf {
    resolve(&std::env::current_dir().unwrap_or_default(), path)
}

pub fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in shared..from.len() {
        out.push("..");
    }
    out.extend(&to[shared..]);
    out
}

/// The nearest `node_modules/<name>/package.json` at or above `from`.
pub fn resolve_package(name: &str, from: &Path) -> Option<PathBuf> {
    from.ancestors()
        .filter(|dir| dir.file_name().is_none_or(|n| n != "node_modules"))
        .map(|dir| dir.join("node_modules").join(name))
        .find(|dir| dir.join("package.json").is_file())
        .map(|dir| dir.canonicalize().unwrap_or(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_keeps_the_indentation_it_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.json");
        fs::write(&path, "{\n  \"a\": 1\n}\n").unwrap();
        write_json(&path, &json!({"a": 2, "b": []})).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"a\": 2,\n  \"b\": []\n}\n"
        );
        let other = dir.path().join("x/other.json");
        write_json(&other, &json!({"a": 2})).unwrap();
        assert_eq!(fs::read_to_string(&other).unwrap(), "{\n\t\"a\": 2\n}");
    }

    #[test]
    fn paths_resolve_lexically() {
        assert_eq!(resolve(Path::new("/a/b"), "../c/./d"), Path::new("/a/c/d"));
        assert_eq!(resolve(Path::new("/a/b"), "/x"), Path::new("/x"));
        assert_eq!(
            relative(Path::new("/a/b/c"), Path::new("/a/d")),
            Path::new("../../d")
        );
    }

    #[test]
    fn trees_copy_with_their_links() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        write(&from.join("a/b.txt"), "x").unwrap();
        link(Path::new("a/b.txt"), &from.join("l")).unwrap();
        copy(&from, &to).unwrap();
        assert_eq!(fs::read_link(to.join("l")).unwrap(), Path::new("a/b.txt"));
        assert_eq!(files(&to).len(), 2);
        remove(&to).unwrap();
        assert!(!to.exists());
    }
}
