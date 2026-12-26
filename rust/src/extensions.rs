//! Runs the commands that installed extensions add. They are JavaScript, so
//! Node.js hosts them and calls back with `--serve-extension` for what this
//! program knows how to do.

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::argv::OptionTable;
use crate::ctx::{Ctx, extend_registry, registry};
use crate::devices::{Device, Devices, Launch, Search};
use crate::dispatch;
use crate::errors::{CliError, EXIT_FAILURE, fail, fail_with_code};
use crate::native::Platform;
use crate::registry::Registry;
use crate::{cleanup, fsx, net, proc, ui};

pub const SERVE: &str = "--serve-extension";
const HOST: &str = concat!(
    include_str!("../assets/node/services.mjs"),
    include_str!("../assets/node/extension.mjs")
);

pub fn folder(profile: &Path) -> PathBuf {
    profile.join("extensions")
}

struct Extension {
    name: String,
    dir: PathBuf,
    manifest: Value,
}

impl Extension {
    fn read(folder: &Path, name: &str) -> Result<Self> {
        let dir = folder.join("node_modules").join(name);
        Ok(Self {
            name: name.into(),
            manifest: fsx::read_json(&dir.join("package.json"))?,
            dir,
        })
    }

    /// The module of each command, when the package tells.
    fn modules(&self) -> Option<Map<String, Value>> {
        let commands = self.manifest["nativescript"]["commands"].as_object()?;
        let path = |value: &Value| value.as_str().or(value["path"].as_str()).map(Value::from);
        Some(commands.iter().filter_map(|(name, v)| Some((name.clone(), path(v)?))).collect())
    }

    fn to_json(&self) -> Value {
        json!({ "name": self.name, "dir": self.dir, "modules": self.modules() })
    }

    /// Changes whenever the package does.
    fn stamp(&self) -> String {
        let main = self.manifest["main"].as_str().unwrap_or("index.js");
        let changed = [Path::new("package.json"), Path::new(main)].map(|file| {
            let time = std::fs::metadata(self.dir.join(file)).and_then(|m| m.modified()).ok();
            time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis())
        });
        format!("{}-{}-{}", self.manifest["version"], changed[0], changed[1])
    }

    /// Loads the package to see which commands it registers.
    fn discover(&self) -> Result<Vec<String>> {
        let outcome = host(json!({ "extensions": [self.to_json()] }))?;
        if let Some(error) = outcome.answer["error"].as_str() {
            return Err(fail(error));
        }
        Ok(strings(&outcome.answer["commands"]))
    }
}

fn strings(value: &Value) -> Vec<String> {
    let items = value.as_array().into_iter().flatten();
    items.filter_map(|v| v.as_str().map(String::from)).collect()
}

fn installed(folder: &Path) -> Vec<Extension> {
    let Some(manifest) = fsx::try_json(&folder.join("package.json")) else {
        return vec![];
    };
    let names = manifest["dependencies"].as_object().into_iter().flat_map(|d| d.keys());
    names
        .filter_map(|name| {
            Extension::read(folder, name)
                .inspect_err(|e| ui::warn(format!("Error while loading {name} is: {e:#}")))
                .ok()
        })
        .collect()
}

fn rejection(extension: &str, command: &str, reason: &str) -> String {
    format!("Extension {extension} is unable to register command '{command}': {reason}.")
}

/// What each extension registers. Asking the ones that don't declare it is slow, so that is kept.
fn all_commands(folder: &Path, extensions: &[Extension]) -> Vec<(String, String)> {
    let path = folder.join(".commands.json");
    let known = fsx::try_json(&path).unwrap_or_else(|| json!({}));
    let mut kept = Map::new();
    let mut found = vec![];
    for extension in extensions {
        let names = match extension.modules() {
            Some(modules) => modules.keys().cloned().collect(),
            None => {
                let stamp = extension.stamp();
                let entry = &known[&extension.name];
                let names = if entry["stamp"] == stamp.as_str() {
                    strings(&entry["commands"])
                } else {
                    match extension.discover() {
                        Ok(names) => names,
                        Err(error) => {
                            ui::warn(format!("Error while loading {} is: {error:#}", extension.name));
                            continue;
                        }
                    }
                };
                kept.insert(extension.name.clone(), json!({ "stamp": stamp, "commands": names }));
                names
            }
        };
        found.extend(names.into_iter().map(|name| (name, extension.name.clone())));
    }
    if known != Value::Object(kept.clone())
        && let Err(error) = fsx::write_json(&path, &kept.into())
    {
        ui::trace(format!("Unable to remember the commands of extensions: {error:#}"));
    }
    found
}

/// Makes the commands and help pages of installed extensions known.
pub fn register(profile: &Path) {
    let folder = folder(profile);
    let extensions = installed(&folder);
    if extensions.is_empty() {
        return;
    }
    let mut extended = Registry::load();
    for (command, extension) in all_commands(&folder, &extensions) {
        if let Err(reason) = extended.add(&command, &extension) {
            let declared = extensions.iter().any(|e| e.name == extension && e.modules().is_some());
            let message = rejection(&extension, &command, &reason);
            if declared { ui::warn(message) } else { ui::trace(message) }
        }
    }
    extended.docs = extensions
        .iter()
        .filter_map(|e| Some(e.dir.join(e.manifest["nativescript"]["docs"].as_str()?)))
        .collect();
    extend_registry(extended);
}

/// Loads an extension that was just installed, as every later start will.
pub fn verify(profile: &Path, name: &str) -> Result<()> {
    let load = || -> Result<()> {
        let extension = Extension::read(&folder(profile), name)?;
        let commands = match extension.modules() {
            Some(modules) => modules.keys().cloned().collect(),
            None => extension.discover()?,
        };
        let mut known = Registry::load();
        for command in commands {
            if let Err(reason) = known.add(&command, name) {
                ui::warn(rejection(name, &command, &reason));
            }
        }
        Ok(())
    };
    load().map_err(|error| {
        ui::warn(format!("Error while loading {name} is: {error:#}"));
        fail(format!(
            "Unable to load extension {name}. You will not be able to use the functionality that it adds. Error: {error:#}"
        ))
    })
}

struct Outcome {
    answer: Value,
    status: i32,
}

fn host(request: Value) -> Result<Outcome> {
    let dir = tempfile::tempdir()?;
    let (file, result) = (dir.path().join("request"), dir.path().join("result"));
    let mut full = json!({
        "version": registry().version,
        "colors": ui::colors(),
        "logLevel": ui::level_name(),
        "cli": std::env::current_exe()?,
        "options": {},
        "args": [],
    });
    let known = full.as_object_mut().expect("built above");
    known.extend(request.as_object().cloned().unwrap_or_default());
    fsx::write(&file, full.to_string())?;
    let mut child = proc::run("node")
        .args(["--no-warnings", "--input-type=module", "-e", HOST])
        .args([&file, &result])
        .command()
        .spawn()
        .context("Unable to start Node.js, which extensions need")?;
    cleanup::kill(child.id());
    let status = child.wait()?.code().unwrap_or(EXIT_FAILURE);
    cleanup::keep(child.id());
    Ok(Outcome {
        answer: fsx::try_json(&result).unwrap_or(Value::Null),
        status,
    })
}

pub fn run(ctx: &Ctx, owner: &str) -> Result<i32> {
    let (project, missing) = match ctx.project() {
        Ok(project) => (Some(project.to_json()), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    let extensions = installed(&folder(&ctx.profile_dir()));
    let Outcome { answer, status } = host(json!({
        "extensions": extensions.iter().map(Extension::to_json).collect::<Vec<_>>(),
        "owner": owner,
        "command": ctx.command,
        "args": ctx.args,
        "commandLine": std::env::args().skip(1).collect::<Vec<_>>(),
        "options": ctx.options.to_json(),
        "projectDir": ctx.project_dir(),
        "projectData": project,
        "projectError": missing,
        "profileDir": ctx.profile_dir(),
        "packageManager": ctx.packages().name(),
    }))?;
    if let Some(message) = answer["error"].as_str() {
        return Err(failure(message, &answer));
    }
    if answer["refused"] == true {
        return Err(dispatch::refused(ctx));
    }
    Ok(status)
}

fn failure(message: &str, answer: &Value) -> anyhow::Error {
    let code = answer["code"].as_i64().and_then(|code| code.try_into().ok());
    CliError {
        message: message.into(),
        suggest_help: answer["suggestHelp"] == true,
        code: code.unwrap_or(EXIT_FAILURE),
    }
    .into()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Call {
    topic: String,
    command: String,
    args: Vec<String>,
    command_line: Vec<String>,
    /// The options of the extension's command.
    table: OptionTable,
    /// The options as the extension left them.
    options: Map<String, Value>,
    #[serde(flatten)]
    data: Map<String, Value>,
}

impl Call {
    fn text(&self, key: &str) -> Option<&str> {
        self.data.get(key)?.as_str()
    }

    fn flag(&self, key: &str) -> bool {
        self.data.get(key) == Some(&Value::Bool(true))
    }

    fn platform(&self) -> Result<Option<Platform>> {
        self.text("platform").map(Platform::expect).transpose()
    }

    fn context(&self) -> Result<Ctx> {
        let mut table = registry().globals.clone();
        match registry().find(&self.command).filter(|c| c.extension.is_none()) {
            Some(own) => table.extend(own.own_options()),
            None => table.extend(self.table.clone()),
        }
        let mut options = dispatch::parse(&self.command_line, &table)?;
        if self.topic != "options" {
            for (name, value) in &self.options {
                if options.get(name) != Some(value) {
                    options.set(name, value.clone());
                }
            }
        }
        Ok(Ctx::new(options, &self.command, self.args.clone()))
    }

    fn answer(&self) -> Result<Value> {
        let ctx = self.context()?;
        if let Some(proxy) = crate::commands::proxy::configured(&ctx) {
            net::use_proxy(proxy);
        }
        match self.topic.as_str() {
            "options" => {
                if !self.flag("allowUnknownOptions") {
                    dispatch::warn_about_options(&ctx.options)?;
                }
                Ok(json!({ "values": ctx.options.to_json(), "explicit": ctx.options.explicit() }))
            }
            "hooks" => {
                match self.text("point") {
                    Some("before") => ctx.before(&ctx.command, None, Value::Null).map(drop),
                    _ => ctx.after(&ctx.command, None, Value::Null),
                }?;
                Ok(Value::Null)
            }
            "command" => match dispatch::run_command(&ctx) {
                0 => Ok(Value::Null),
                code => Err(fail_with_code("", code)),
            },
            "prompt" => self.prompt(),
            "open" => proc::open_url(self.text("target").unwrap_or_default()).map(|()| Value::Null),
            "setting" => {
                let key = self.text("key").unwrap_or_default();
                if let Some(value) = self.data.get("value") {
                    ctx.settings().set(key, value.clone())?;
                }
                Ok(ctx.settings().get(key).unwrap_or_default())
            }
            "devices" => self.devices(&ctx),
            "device" => self.on_device(&ctx),
            other => Err(fail(format!("Unknown request '{other}' from an extension."))),
        }
    }

    fn prompt(&self) -> Result<Value> {
        let message = self.text("message").unwrap_or_default();
        Ok(match self.text("kind") {
            Some("confirm") if !ui::is_interactive() => match self.data.get("fallback") {
                Some(Value::Bool(fallback)) => (*fallback).into(),
                _ => return Err(fail(ui::NOT_INTERACTIVE)),
            },
            Some("confirm") => ui::confirm(message, self.flag("fallback")).into(),
            Some("password") => ui::password(message)?.into(),
            Some("select") => ui::select(message, &strings(&self.data["choices"]))?.into(),
            _ => match self.text("fallback") {
                Some(fallback) => ui::prompt_or(message, fallback)?.into(),
                None => ui::prompt(message)?.into(),
            },
        })
    }

    fn devices(&self, ctx: &Ctx) -> Result<Value> {
        let search = Search {
            platform: self.platform()?,
            device: self.text("device").map(Into::into),
            emulator: self.flag("emulator"),
            start_emulator: self.flag("startEmulator"),
            one_platform: self.flag("onePlatform"),
            sdk: self.text("sdk").map(Into::into),
            ..Search::by_options(ctx)
        };
        let found = Devices::find(ctx, search)?;
        let devices: Vec<Value> = found.targets().iter().map(|d| d.info.to_json()).collect();
        Ok(json!({ "platform": found.platform.map(Platform::title), "devices": devices }))
    }

    fn on_device(&self, ctx: &Ctx) -> Result<Value> {
        let id = self.text("device").unwrap_or_default();
        let Device { host, .. } = Devices::attached(ctx, self.platform()?, id)?;
        let app = self.text("app").unwrap_or_default();
        let project = self.text("project");
        match self.text("action") {
            Some("apps") => return Ok(host.apps()?.into()),
            Some("install") => {
                host.install(ctx, Path::new(self.text("package").unwrap_or_default()), app)
            }
            Some("uninstall") => host.uninstall(app),
            Some("start") => host.start(&Launch {
                app: app.into(),
                project: project.map(Into::into),
                only_launch: !self.flag("follow"),
                ..Default::default()
            }),
            Some("stop") => host.stop(app, project),
            other => Err(fail(format!("Unknown action {other:?} on a device."))),
        }?;
        Ok(Value::Null)
    }
}

/// Keeps showing what the app prints for as long as the extension runs.
fn follow() -> i32 {
    #[cfg(unix)]
    let parent = || unsafe { libc::getppid() };
    #[cfg(not(unix))]
    let parent = || 0;
    let extension = parent();
    while parent() == extension {
        std::thread::park_timeout(Duration::from_secs(1));
    }
    0
}

/// Answers one call of an extension that is running. The answer goes next to the call.
pub fn serve(file: &Path) -> i32 {
    let mut follows = false;
    let answer = fsx::read_json(file)
        .and_then(|call| Ok(serde_json::from_value::<Call>(call)?))
        .and_then(|call| {
            follows = call.flag("follow");
            if let Some(level) = call.options.get("log").and_then(Value::as_str) {
                ui::set_level(level);
            }
            call.answer()
        });
    let answer = match answer {
        Ok(value) => json!({ "value": value }),
        Err(error) => {
            follows = false;
            let known = error.downcast_ref::<CliError>();
            json!({
                "error": format!("{error:#}"),
                "suggestHelp": known.is_some_and(|e| e.suggest_help),
                "code": known.map_or(EXIT_FAILURE, |e| e.code),
            })
        }
    };
    let next_to = |extension: &str| {
        let mut path = file.as_os_str().to_owned();
        path.push(extension);
        PathBuf::from(path)
    };
    let staged = next_to(".new");
    let written = fsx::write(&staged, answer.to_string())
        .and_then(|()| Ok(std::fs::rename(&staged, next_to(".out"))?));
    match written {
        Ok(()) if follows => follow(),
        Ok(()) => 0,
        Err(error) => dispatch::report(&error, ""),
    }
}
