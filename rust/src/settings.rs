use std::path::PathBuf;

use anyhow::Result;
use serde_json::{Value, json};

use crate::argv::Argv;
use crate::fsx;

pub const PROFILE_DIR_NAME: &str = ".nativescript-cli";

pub fn home() -> PathBuf {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name).map(PathBuf::from).unwrap_or_default()
}

pub fn default_profile_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default()
    } else {
        home().join(".local/share")
    };
    base.join(PROFILE_DIR_NAME)
}

pub fn profile_dir(options: &Argv) -> PathBuf {
    options.string("profileDir").map_or_else(default_profile_dir, fsx::absolute)
}

pub struct UserSettings {
    path: PathBuf,
}

impl UserSettings {
    pub fn new(profile_dir: &std::path::Path) -> Self {
        Self {
            path: profile_dir.join("user-settings.json"),
        }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        let value = fsx::try_json(&self.path)?.get(key)?.clone();
        if value["modifiedByCacheMechanism"] == true {
            return value.get("value").cloned();
        }
        Some(value).filter(|v| !v.is_null())
    }

    pub fn string(&self, key: &str) -> Option<String> {
        self.get(key)?.as_str().map(Into::into)
    }

    pub fn set(&self, key: &str, value: Value) -> Result<()> {
        let mut all = fsx::try_json(&self.path)
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        all[key] = value;
        let staged = self.path.with_extension(format!("json.{}", std::process::id()));
        fsx::write(&staged, fsx::to_json(&all, "\t"))?;
        Ok(std::fs::rename(staged, &self.path)?)
    }
}
