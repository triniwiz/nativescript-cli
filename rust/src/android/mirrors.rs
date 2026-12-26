use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::fsx;
use crate::native::sha1;

const MANIFEST: &str = ".ns-mirror.json";
const NATIVE: &str = "platforms/android";

/// A copy of a plugin's native code, so building it leaves node_modules alone.
pub struct Mirror {
    pub plugin: String,
    pub package: PathBuf,
    pub dir: PathBuf,
    pub excluded: Vec<String>,
}

fn posix(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

impl Mirror {
    fn upstream(&self) -> Vec<String> {
        let mut files: Vec<String> = fsx::files(&self.package.join(NATIVE))
            .iter()
            .filter_map(|f| Some(posix(f.strip_prefix(&self.package).ok()?)))
            .filter(|f| !self.excluded.iter().any(|e| *f == format!("{NATIVE}/{e}")))
            .collect();
        if self.package.join("package.json").exists() {
            files.push("package.json".into());
        }
        files.sort();
        files
    }

    fn known(&self) -> Map<String, Value> {
        fsx::try_json(&self.dir.join(MANIFEST))
            .filter(|manifest| manifest["pluginName"] == self.plugin.as_str())
            .and_then(|manifest| manifest["files"].as_object().cloned())
            .unwrap_or_default()
    }

    fn copy(&self, file: &str) -> Result<()> {
        let (from, to) = (self.package.join(file), self.dir.join(file));
        fsx::remove(&to)?;
        fsx::copy(&from, &to)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&from)?.permissions().mode() | 0o200;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(mode))?;
        }
        if let Some(time) = fsx::mtime(&from) {
            std::fs::File::options().write(true).open(&to)?.set_modified(time)?;
        }
        Ok(())
    }

    /// Brings the copy up to date, and returns whether anything changed.
    fn sync(&self) -> Result<bool> {
        let manifest = self.dir.join(MANIFEST);
        let known = self.known();
        let mut changed = known.is_empty() && self.dir.exists();
        if changed {
            fsx::remove(&self.dir)?;
        }
        let files = self.upstream();
        for gone in known.keys().filter(|file| !files.contains(file)) {
            changed = true;
            let path = self.dir.join(gone);
            fsx::remove(&path)?;
            for parent in path.ancestors().skip(1).take_while(|p| *p != self.dir) {
                if !fsx::is_empty_dir(parent) {
                    break;
                }
                fsx::remove(parent)?;
            }
        }
        let mut next = Map::new();
        for file in files {
            let hash = sha1(&self.package.join(&file)).unwrap_or_default();
            let current = known.get(&file).is_some_and(|k| k["sha1"] == hash.as_str());
            if !current || !self.dir.join(&file).exists() {
                fsx::remove(&manifest)?;
                changed = true;
                self.copy(&file)?;
            }
            next.insert(file, json!({"sha1": hash}));
        }
        if changed {
            super::aar::migrate_include_gradle(&self.dir.join(NATIVE))?;
        }
        let text = fsx::to_json(&json!({"pluginName": self.plugin, "files": next}), "\t");
        if std::fs::read_to_string(&manifest).ok().as_ref() != Some(&text) {
            fsx::write(&manifest, text)?;
        }
        Ok(changed)
    }
}

/// Syncs every mirror under `root` and returns the plugins that changed.
pub fn sync(root: &Path, mirrors: &[Mirror]) -> Result<Vec<String>> {
    for name in fsx::list(root) {
        let dir = root.join(name);
        if !mirrors.iter().any(|m| m.dir == dir) {
            fsx::remove(&dir)?;
        }
    }
    let mut changed = vec![];
    for mirror in mirrors {
        if mirror.sync()? {
            changed.push(mirror.plugin.clone());
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors_follow_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let (package, root) = (dir.path().join("p"), dir.path().join("mirrors"));
        let native = package.join(NATIVE);
        fsx::write(&package.join("package.json"), "{}").unwrap();
        fsx::write(&native.join("java/A.java"), "a").unwrap();
        fsx::write(&native.join("old.aar"), "a").unwrap();
        fsx::ensure_dir(&root.join("unknown")).unwrap();
        let mirrors = [Mirror {
            plugin: "p".into(),
            package,
            dir: root.join("p"),
            excluded: vec!["old.aar".into()],
        }];
        assert_eq!(sync(&root, &mirrors).unwrap(), ["p"]);
        assert_eq!(fsx::list(&root), ["p"]);
        assert!(!root.join("p/platforms/android/old.aar").exists());
        assert!(sync(&root, &mirrors).unwrap().is_empty());
        fsx::remove(&native.join("java/A.java")).unwrap();
        assert_eq!(sync(&root, &mirrors).unwrap(), ["p"]);
        assert!(!root.join("p/platforms").exists());
    }
}
