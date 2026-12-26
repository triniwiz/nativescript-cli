use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use serde_json::{Map, Value};

use crate::argv::Argv;
use crate::config::{ConfigEnv, PLATFORMS};
use crate::errors::fail;
use crate::fsx;
use crate::packages::Manager;
use crate::project::{self, Project};
use crate::registry::Registry;
use crate::settings::{self, UserSettings};
use crate::ui;

static EXTENDED: OnceLock<Registry> = OnceLock::new();

pub fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    EXTENDED.get().unwrap_or_else(|| REGISTRY.get_or_init(Registry::load))
}

/// Makes `registry` give the commands of extensions too.
pub fn extend_registry(extended: Registry) {
    let _ = EXTENDED.set(extended);
}

/// Everything a command can see: its options, its arguments and the project around it.
pub struct Ctx {
    pub options: Argv,
    pub command: String,
    pub args: Vec<String>,
    project: RefCell<Option<Project>>,
    manager: Cell<Option<Manager>>,
}

impl Ctx {
    pub fn new(options: Argv, command: &str, args: Vec<String>) -> Self {
        Self {
            options,
            command: command.into(),
            args,
            project: RefCell::new(None),
            manager: Cell::new(None),
        }
    }

    /// The same command line, seen by another command.
    pub fn with(&self, command: &str, args: Vec<String>) -> Self {
        Self::new(self.options.clone(), command, args)
    }

    pub fn version(&self) -> &'static str {
        registry().version
    }

    pub fn flag(&self, name: &str) -> bool {
        self.options.flag(name)
    }

    pub fn string(&self, name: &str) -> Option<&str> {
        self.options.string(name)
    }

    pub fn arg(&self, index: usize) -> Option<&str> {
        self.args.get(index).map(String::as_str)
    }

    pub fn number(&self, name: &str) -> Option<u64> {
        let value = self.options.get(name)?;
        value.as_u64().or_else(|| value.as_str()?.parse().ok())
    }

    /// `None` when absent, `Some("")` when given without a value.
    pub fn loose(&self, name: &str) -> Option<String> {
        match self.options.get(name)? {
            Value::Null | Value::Bool(false) => None,
            Value::Bool(true) => Some(String::new()),
            Value::String(s) if s == "false" => None,
            Value::String(s) if s == "true" => Some(String::new()),
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        }
    }

    pub fn list(&self, name: &str) -> Vec<String> {
        match self.options.get(name) {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(Into::into))
                .collect(),
            Some(Value::String(one)) => vec![one.clone()],
            _ => vec![],
        }
    }

    pub fn env(&self) -> Map<String, Value> {
        match self.options.get("env") {
            Some(Value::Object(env)) => env.clone(),
            _ => Map::new(),
        }
    }

    pub fn base_dir(&self) -> PathBuf {
        fsx::absolute(self.string("path").unwrap_or("."))
    }

    pub fn project_dir(&self) -> Option<PathBuf> {
        project::find_dir(&self.base_dir())
    }

    pub fn config_env(&self) -> ConfigEnv {
        let words = || {
            self.command
                .split('|')
                .filter(|w| !w.starts_with('*'))
                .map(str::to_lowercase)
        };
        let platform = words()
            .chain(self.args.iter().map(|a| a.to_lowercase()))
            .find(|w| PLATFORMS.contains(&w.as_str()));
        let command: Vec<String> = words().filter(|w| Some(w) != platform.as_ref()).collect();
        ConfigEnv {
            command: Some(command.join(" ")),
            platform,
            release: self.flag("release"),
            env: self.env(),
        }
    }

    pub fn project_at(&self, dir: &Path) -> Result<Project> {
        if let Some(project) = self.project.borrow().as_ref().filter(|p| p.dir == dir) {
            return Ok(project.clone());
        }
        let project = Project::load(dir, self.string("config"), &self.config_env())?;
        *self.project.borrow_mut() = Some(project.clone());
        Ok(project)
    }

    pub fn project(&self) -> Result<Project> {
        match self.project_dir() {
            Some(dir) => self.project_at(&dir),
            None => Err(fail(format!(
                "No project found at or above '{}' and neither was a --path specified.",
                self.string("path").map_or_else(
                    || fsx::absolute(".").display().to_string(),
                    Into::into
                )
            ))),
        }
    }

    pub fn reload_project(&self) -> Result<Project> {
        *self.project.borrow_mut() = None;
        self.project()
    }

    pub fn profile_dir(&self) -> PathBuf {
        settings::profile_dir(&self.options)
    }

    pub fn settings(&self) -> UserSettings {
        UserSettings::new(&self.profile_dir())
    }

    pub fn packages(&self) -> Manager {
        if let Some(manager) = self.manager.get() {
            return manager;
        }
        let configured = self
            .project_dir()
            .and_then(|dir| self.project_at(&dir).ok())
            .and_then(|p| p.config.str_at("cli.packageManager").map(String::from))
            .or_else(|| self.settings().string("packageManager"))
            .and_then(|name| Manager::parse(&name));
        let wants = |manager, flag| configured == Some(manager) || self.flag(flag);
        let manager = if wants(Manager::Yarn, "yarn") {
            Manager::Yarn
        } else if wants(Manager::Yarn2, "yarn2") {
            Manager::Yarn2
        } else if wants(Manager::Pnpm, "pnpm") {
            Manager::Pnpm
        } else {
            configured.unwrap_or(Manager::Npm)
        };
        self.manager.set(Some(manager));
        manager
    }

    /// Installs everything package.json lists, unless the user opted out of installs.
    pub fn install_all(&self, dir: &Path) -> Result<()> {
        if self.flag("disableNpmInstall") {
            return Ok(());
        }
        let mut flags = vec![];
        if self.flag("ignoreScripts") {
            flags.push("--ignore-scripts");
        }
        self.packages().install_all(dir, &flags)
    }

    pub fn run(&self, command: &str, args: &[&str]) -> Result<()> {
        let args = args.iter().map(|a| a.to_string()).collect();
        crate::dispatch::run_nested(&self.with(command, args))
    }

    pub fn trace_error(&self, what: &str, error: &anyhow::Error) {
        ui::trace(format!("{what} Error is: {error:#}"));
    }
}
