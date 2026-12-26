use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};

use super::{Event, Job, Platform, Rebuilt, ipc};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::packages::semver;
use crate::proc::{self, run};
use crate::{config, fsx, ui};

const STOP_PATIENCE: Duration = Duration::from_secs(5);

fn capitalized(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The package that plugs the bundler into NativeScript.
fn package_name(job: &Job) -> String {
    match job.project.bundler() {
        "webpack" => job
            .project
            .config
            .str_at("webpackPackageName")
            .unwrap_or("@nativescript/webpack")
            .into(),
        other => format!("@nativescript/{other}"),
    }
}

fn package_json(job: &Job) -> Option<Value> {
    let dir = fsx::resolve_package(&package_name(job), &job.project.dir)?;
    fsx::try_json(&dir.join("package.json"))
}

fn is_modern(job: &Job) -> bool {
    job.project.bundler() == "rspack"
        || package_json(job)
            .and_then(|p| semver::coerce(p["version"].as_str()?))
            .is_some_and(|version| version.major() >= 5)
}

fn is_vite(job: &Job) -> bool {
    job.project.bundler() == "vite"
}

fn vite_supports(job: &Job, capability: &str) -> bool {
    is_vite(job)
        && package_json(job).is_some_and(|p| {
            p["nativescriptCli"][capability]
                .as_array()
                .is_some_and(|all| all.iter().any(|p| p == job.platform.name()))
        })
}

pub fn uses_dev_server_file(job: &Job) -> bool {
    vite_supports(job, "devServerFile")
}

pub fn is_vite_hot(job: &Job) -> bool {
    is_vite(job) && job.watch && job.hmr && !job.release
}

/// Fails when the Vite plugin needs a newer runtime than the project has.
pub fn check_runtime(job: &Job) -> Result<()> {
    if !is_vite(job) {
        return Ok(());
    }
    let Some(package) = package_json(job) else {
        return Ok(());
    };
    let platform = job.platform.name();
    let runtime = job.project.runtime(platform);
    let wanted = package["nativescriptCli"]["minRuntimeVersion"][platform]
        .as_str()
        .and_then(semver::coerce);
    let (Some(wanted), Some(version)) = (wanted, runtime.version) else {
        return Ok(());
    };
    if semver::coerce(&version).is_none_or(|installed| installed >= wanted) {
        return Ok(());
    }
    let name = runtime.name;
    let bundler = match package["version"].as_str() {
        Some(version) => format!("{} {version}", package_name(job)),
        None => package_name(job),
    };
    Err(fail(format!(
        "{bundler} requires {name} {wanted} or newer for {platform}, but the project has {name} {version} installed. Update the runtime with \"npm install --save-dev {name}@^{wanted}\" and run the command again."
    )))
}

fn executable(job: &Job) -> Result<PathBuf> {
    let resolve = |name: &str| fsx::resolve_package(name, &job.project.dir);
    let package = package_name(job);
    if is_vite(job) {
        if let Some(dir) = resolve("vite") {
            return Ok(dir.join("bin/vite.js"));
        }
        if resolve(&package).is_some() {
            return Err(fail("Unable to resolve 'vite'. Install it in the project."));
        }
    } else if is_modern(job)
        && let Some(dir) = resolve(&package)
    {
        return Ok(dir.join("dist/bin/index.js"));
    }
    if package != "@nativescript/webpack" {
        return Err(fail(format!(
            "Unable to resolve '{package}'. Install it in the project, or remove the bundler configuration to use @nativescript/webpack."
        )));
    }
    resolve("webpack")
        .map(|dir| dir.join("bin/webpack.js"))
        .ok_or_else(|| fail("Unable to resolve 'webpack'. Install @nativescript/webpack in the project."))
}

/// The module bundler plugins `require` to read the config through the CLI.
fn cli_library(ctx: &Ctx) -> Result<PathBuf> {
    let source = format!("{}{}", config::API, include_str!("../../assets/cli-lib.js"));
    let path = ctx
        .profile_dir()
        .join("cli-lib")
        .join(&fsx::sha256(&source)[..12])
        .join("nativescript-cli-lib.js");
    if !path.exists() {
        fsx::write(&path, source)?;
    }
    Ok(path)
}

fn flag(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        _ => true,
    }
}

fn config_name(ctx: &Ctx) -> String {
    std::env::var("NATIVESCRIPT_CONFIG_NAME")
        .ok()
        .or_else(|| ctx.string("config").map(Into::into))
        .unwrap_or_else(|| "false".into())
}

fn env_data(ctx: &Ctx, job: &Job) -> Result<Map<String, Value>> {
    let project = &job.project;
    let mut env = job.env.clone();
    let mut set = |key: &str, value: Value| {
        env.insert(key.into(), value);
    };
    set(job.platform.name(), true.into());
    for (key, value) in [
        ("appId", job.id()),
        ("appPath", project.app_relative()),
        ("appResourcesPath", project.resources_relative().into()),
        ("buildPath", project.build_relative().into()),
    ] {
        if !value.is_empty() {
            set(key, value.into());
        }
    }
    set(
        "nativescriptLibPath",
        cli_library(ctx)?.to_string_lossy().into(),
    );
    if !flag(env.get("verbose")) {
        env.insert("verbose".into(), ui::enabled(ui::Level::Debug).into());
    }
    if !flag(env.get("production")) {
        env.insert("production".into(), job.release.into());
    }
    env.insert("config".into(), config_name(ctx).into());
    env.insert("skipSnapshotTools".into(), job.skip_native.into());
    match env.get("sourceMap").and_then(Value::as_str) {
        Some("true") => drop(env.insert("sourceMap".into(), true.into())),
        Some("false") => drop(env.insert("sourceMap".into(), false.into())),
        _ if !env.contains_key("sourceMap") && !job.release => {
            env.insert("sourceMap".into(), true.into());
        }
        _ => {}
    }
    if let Some(stamp) = job.unique_bundle {
        env.insert("uniqueBundle".into(), stamp.into());
    }
    Ok(env)
}

fn env_flags(job: &Job, env: &Map<String, Value>) -> Vec<String> {
    let snapshots = job.release && job.platform == Platform::Android;
    let mut names: Vec<&String> = env.keys().collect();
    if flag(env.get("snapshot")) && !snapshots {
        ui::warn(
            "Stripping the snapshot flag. Bear in mind that snapshot is only available in Android release builds.",
        );
        names.retain(|name| *name != "snapshot");
    }
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    names
        .into_iter()
        .flat_map(|name| match &env[name] {
            Value::Bool(true) => vec![format!("--env.{name}")],
            Value::Bool(false) | Value::Null => vec![],
            Value::Array(all) => all.iter().map(|v| format!("--env.{name}={}", text(v))).collect(),
            one => vec![format!("--env.{name}={}", text(one))],
        })
        .collect()
}

fn node(ctx: &Ctx, job: &Job) -> proc::Run {
    let mut command = run("node").cwd(&job.project.dir);
    if cfg!(target_arch = "x86_64") {
        command = command.arg("--max_old_space_size=4096");
    }
    if !ctx.packages().is_pnpm_like() {
        command = command.arg("--preserve-symlinks");
    }
    command
}

fn dist_relative(platform: Platform) -> String {
    std::env::var("NS_VITE_DIST_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| format!(".ns-vite-build/{}", platform.name()))
}

static PASSED_ON: Mutex<Vec<(String, String)>> = Mutex::new(vec![]);

/// Adds a variable to the environment bundlers get from now on.
pub fn pass_on(name: &str, value: &str) {
    let mut passed = PASSED_ON.lock().unwrap();
    passed.retain(|(known, _)| known != name);
    passed.push((name.into(), value.into()));
}

pub fn is_passed_on(name: &str) -> bool {
    PASSED_ON.lock().unwrap().iter().any(|(known, _)| known == name)
}

fn with_env(
    ctx: &Ctx,
    job: &Job,
    env: &Map<String, Value>,
    mut command: proc::Run,
) -> Result<proc::Run> {
    let data = Value::Object(env.clone()).to_string();
    let mut config_env = job.project.env.clone();
    config_env.platform = Some(job.platform.name().into());
    config_env.release = job.release;
    command = command
        .env("NATIVESCRIPT_WEBPACK_ENV", &data)
        .env("NATIVESCRIPT_BUNDLER_ENV", &data)
        .env(
            "NATIVESCRIPT_CONFIG_ENV",
            config_env.to_json(&job.project.dir).to_string(),
        )
        .env("NATIVESCRIPT_CONFIG_NAME", config_name(ctx))
        .env(
            "NATIVESCRIPT_RESOLVED_CONFIG",
            job.project.config.to_json().to_string(),
        );
    for (name, value) in &*PASSED_ON.lock().unwrap() {
        command = command.env(name, value);
    }
    if job.hosted {
        command = command
            .env("USER_PROJECT_PLATFORMS_ANDROID", &job.root)
            .env("USER_PROJECT_PLATFORMS_ANDROID_MODULE", &job.module)
            .env("USER_PROJECT_PLATFORMS_IOS", &job.root);
    }
    if is_vite(job) {
        command = command.env("NS_VITE_DIST_DIR", dist_relative(job.platform));
        if is_vite_hot(job) {
            command = command.env("NS_HMR_PORT", dev_server_port(job.platform)?.to_string());
            if uses_dev_server_file(job) {
                command = command.env("NS_HMR_TOKEN", dev_server_token(job.platform));
            }
        }
    }
    Ok(command)
}

fn build_command(ctx: &Ctx, job: &Job) -> Result<proc::Run> {
    let config = job.project.bundler_config();
    if !config.exists() {
        return Err(fail(format!(
            "The bundler configuration file {} does not exist. Ensure the file exists, or update the path in nativescript.config.(js|ts).",
            config.display()
        )));
    }
    let env = env_data(ctx, job)?;
    let flags = env_flags(job, &env);
    let mut command = node(ctx, job).arg(executable(job)?);
    if is_vite(job) || is_modern(job) {
        command = command.arg("build");
    }
    command = command.arg(format!("--config={}", config.display()));
    if is_vite(job) {
        let mode = if job.release { "production" } else { "development" };
        command = command.arg(format!("--mode={mode}"));
        if job.watch {
            command = command.arg("--watch");
        }
        command = command.arg("--").args(flags);
    } else {
        command = command.args(flags);
        if job.watch {
            command = command.arg("--watch");
        }
    }
    with_env(ctx, job, &env, command)
}

/// Bundles the app once into the native project.
pub fn compile(ctx: &Ctx, job: &Job) -> Result<()> {
    let code = build_command(ctx, job)?.status()?;
    if code != 0 {
        bail!("Executing {} failed with exit code {code}.", job.project.bundler());
    }
    if is_vite(job) {
        Vite::new(job).copy_all()?;
    }
    Ok(())
}

/// Copies what Vite writes to its own folder into the native project.
#[derive(Clone)]
struct Vite {
    dist: PathBuf,
    destination: PathBuf,
}

impl Vite {
    fn new(job: &Job) -> Self {
        Self {
            dist: job.project.dir.join(dist_relative(job.platform)),
            destination: job.bundle_dir(),
        }
    }

    fn target(&self, file: &str) -> Option<PathBuf> {
        let path = fsx::resolve(&self.destination, file);
        (path != self.destination && path.starts_with(&self.destination)).then_some(path)
    }

    fn copy_all(&self) -> Result<()> {
        if !self.dist.exists() {
            bail!("Vite output directory does not exist: {}", self.dist.display());
        }
        fsx::remove(&self.destination)?;
        fsx::copy(&self.dist, &self.destination)
    }

    /// Returns the files that could not be copied.
    fn copy_some(&self, files: &[String]) -> Vec<String> {
        let mut failed = vec![];
        for file in files {
            let source = self.dist.join(file);
            if !source.exists() {
                continue;
            }
            if let Err(error) = fsx::copy(&source, &self.destination.join(file)) {
                ui::warn(format!("Failed to copy {file} to the native app: {error:#}"));
                failed.push(file.clone());
            }
        }
        failed
    }

    fn remove(&self, files: &[String]) {
        for (file, target) in files.iter().filter_map(|f| Some((f, self.target(f)?))) {
            if let Err(error) = fsx::remove(&target) {
                ui::warn(format!("Failed to remove {file} from the native app: {error:#}"));
            }
        }
    }
}

fn incremental(files: &[String]) -> Vec<String> {
    let code = |f: &&String| [".mjs", ".js", ".map"].iter().any(|e| f.ends_with(e));
    let asset = |f: &&String| {
        ["assets/", "static/", "fonts/", "images/"]
            .iter()
            .any(|dir| f.contains(dir))
    };
    let mut seen = HashSet::new();
    files
        .iter()
        .filter(code)
        .chain(files.iter().filter(asset))
        .filter(|f| seen.insert(f.as_str()))
        .cloned()
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

enum Outcome {
    /// Nothing for the app to do.
    Nothing,
    /// The first bundle is in place.
    Ready,
    Rebuilt(Rebuilt),
    Restart(String),
    Failed(anyhow::Error),
}

/// Turns the messages of one bundler process into what changed.
struct Interpreter {
    platform: Platform,
    bundler: String,
    bundle_dir: PathBuf,
    hmr: bool,
    single_process: bool,
    vite: Option<Vite>,
    ready: bool,
    counted_first: bool,
    expected_hash: String,
    uncopied: Vec<String>,
}

impl Interpreter {
    fn new(job: &Job, single_process: bool) -> Self {
        Self {
            platform: job.platform,
            bundler: capitalized(job.project.bundler()),
            bundle_dir: job.bundle_dir(),
            hmr: job.hmr,
            single_process,
            vite: is_vite(job).then(|| Vite::new(job)),
            ready: false,
            counted_first: false,
            expected_hash: String::new(),
            uncopied: vec![],
        }
    }

    fn placed(&self, files: &[String]) -> Vec<PathBuf> {
        files.iter().map(|f| self.bundle_dir.join(f)).collect()
    }

    fn vite_built(&mut self, vite: &Vite, message: &Value) -> Outcome {
        let emitted = strings(&message["emittedFiles"]);
        let removed = strings(&message["removedFiles"]);
        vite.remove(&removed);
        let partial =
            message["buildType"] == "incremental" && !(emitted.is_empty() && removed.is_empty());
        if partial {
            vite.copy_some(&incremental(&emitted));
        } else if let Err(error) = vite.copy_all() {
            ui::warn(format!("Failed to copy Vite bundle: {error:#}"));
        }
        if !self.ready {
            return Outcome::Ready;
        }
        if emitted.is_empty() && !removed.is_empty() {
            return Outcome::Nothing;
        }
        ui::info("Vite build completed! Files copied to native platform.");
        Outcome::Rebuilt(Rebuilt {
            files: self.placed(&emitted),
            hot_only: message["isHMR"] == true,
            hash: message["hash"].as_str().unwrap_or_default().into(),
            ..Default::default()
        })
    }

    fn vite_synced(&mut self, vite: &Vite, message: &Value) -> Outcome {
        if !self.ready {
            return Outcome::Nothing;
        }
        let inside = |files: Vec<String>| -> Vec<String> {
            files.into_iter().filter(|f| vite.target(f).is_some()).collect()
        };
        let removed = inside(strings(&message["removedFiles"]));
        let requested = inside(strings(&message["files"]));
        if removed.is_empty() && requested.is_empty() {
            return Outcome::Nothing;
        }
        let mut files = std::mem::take(&mut self.uncopied);
        files.retain(|f| !removed.contains(f) && !requested.contains(f));
        files.extend(requested);
        vite.remove(&removed);
        self.uncopied = vite.copy_some(&files);
        files.retain(|f| !self.uncopied.contains(f));
        if files.is_empty() && removed.is_empty() {
            return Outcome::Nothing;
        }
        Outcome::Rebuilt(Rebuilt {
            files: self.placed(&files),
            removed: self.placed(&removed),
            hot_only: true,
            sync_only: true,
            ..Default::default()
        })
    }

    fn vite_failed(&self, message: &Value) -> Outcome {
        if let Some(text) = message["message"].as_str().filter(|t| !t.trim().is_empty()) {
            ui::error(text);
        }
        if self.ready {
            ui::warn("The Vite rebuild failed; the app keeps the last good build. Fix the errors and save.");
        } else if ui::is_ci() {
            return Outcome::Failed(anyhow!(
                "The Vite build failed, so the app was not built or launched."
            ));
        } else {
            ui::warn("The Vite build failed, so the app was not built or launched. Fix the errors and save; the run continues on the next clean build. Changes to .d.ts or tsconfig files may need a restart.");
        }
        Outcome::Nothing
    }

    /// `{type: "compilation"}`, from @nativescript/webpack 5 and rspack.
    fn compiled(&self, message: &Value) -> Outcome {
        if message["type"] != "compilation" {
            return Outcome::Nothing;
        }
        let emitted = strings(&message["data"]["emittedAssets"]);
        if emitted.is_empty() {
            return Outcome::Nothing;
        }
        let last_hash = emitted
            .iter()
            .find(|f| f.ends_with("hot-update.js"))
            .and_then(|f| f.rsplit('/').next())
            .and_then(|f| f.strip_suffix(".hot-update.js")?.split_once('.'))
            .map(|(_, hash)| hash.to_string());
        Outcome::Rebuilt(Rebuilt {
            stale: self.placed(&strings(&message["data"]["staleAssets"])),
            files: self.placed(&emitted),
            hot_only: self.hmr,
            hash: last_hash
                .or_else(|| message["hash"].as_str().map(Into::into))
                .unwrap_or_default(),
            ..Default::default()
        })
    }

    /// `{emittedFiles, chunkFiles, hash}`, from older webpack plugins.
    fn emitted(&mut self, message: &Value) -> Outcome {
        let hash = message["hash"].as_str().unwrap_or_default();
        if !self.counted_first {
            self.counted_first = true;
            self.expected_hash = if self.hmr { hash.into() } else { String::new() };
            return Outcome::Nothing;
        }
        let previous = self.expected_hash.clone();
        let mut emitted = strings(&message["emittedFiles"]);
        let (mut fallback, mut current) = (vec![], String::new());
        if self.hmr {
            let chunks = strings(&message["chunkFiles"]);
            current = emitted
                .iter()
                .find_map(|f| f.strip_suffix(".hot-update.js")?.rsplit_once('.'))
                .map(|(_, hash)| hash.to_string())
                .unwrap_or_default();
            if hash.is_empty() || previous == current {
                emitted.retain(|f| !chunks.contains(f));
            }
            self.expected_hash = hash.into();
            fallback = chunks;
            fallback.extend(emitted.iter().filter(|f| !f.contains("hot-update")).cloned());
        }
        let hot_only = emitted.iter().all(|f| f.contains("hot-update"));
        if emitted.is_empty() || (hot_only && previous == hash) {
            return Outcome::Nothing;
        }
        Outcome::Rebuilt(Rebuilt {
            files: self.placed(&emitted),
            fallback: self.placed(&fallback),
            hot_only,
            hash: current,
            ..Default::default()
        })
    }

    fn read(&mut self, message: &Value) -> Outcome {
        if message["type"] == "nativescript:restart" {
            let reason = message["reason"].as_str().filter(|r| !r.is_empty());
            return Outcome::Restart(reason.unwrap_or("the Vite dev server requested it").into());
        }
        if let Some(vite) = self.vite.clone() {
            if message["emittedFiles"].is_array() {
                return self.vite_built(&vite, message);
            }
            if self.single_process && message["type"] == "nativescript:sync-files" {
                return self.vite_synced(&vite, message);
            }
            if message["type"] == "nativescript:build-error" {
                return self.vite_failed(message);
            }
            return Outcome::Nothing;
        }
        if message.get("version").is_some() && message.get("type").is_some() {
            return if self.ready { self.compiled(message) } else { Outcome::Ready };
        }
        if message.as_str() == Some(&format!("{} compilation complete.", self.bundler)) {
            ui::info(format!("{} build done!", self.bundler));
            return if self.ready { Outcome::Nothing } else { Outcome::Ready };
        }
        if message["emittedFiles"].is_array() {
            return self.emitted(message);
        }
        Outcome::Nothing
    }
}

/// A bundler that keeps rebuilding until it is dropped.
pub struct Watcher {
    children: Vec<Arc<Mutex<Child>>>,
    stopping: Arc<Mutex<bool>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        *self.stopping.lock().unwrap() = true;
        for child in &self.children {
            let mut child = child.lock().unwrap();
            proc::terminate(&mut child, STOP_PATIENCE);
            crate::cleanup::keep(child.id());
        }
    }
}

fn forward(mut from: impl std::io::Read + Send + 'static, mut to: impl Write + Send + 'static) {
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(read @ 1..) = from.read(&mut buffer) {
            let _ = to.write_all(&buffer[..read]).and_then(|()| to.flush());
        }
    });
}

impl Watcher {
    fn exit_code(child: &Arc<Mutex<Child>>) -> i32 {
        loop {
            if let Ok(Some(status)) = child.lock().unwrap().try_wait() {
                return status.code().unwrap_or(-1);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs `interpreter` over the child's messages, and waits for the first bundle.
    fn follow(
        &mut self,
        command: std::process::Command,
        mut interpreter: Interpreter,
        events: &Sender<Event>,
        exited: String,
    ) -> Result<()> {
        let (mut child, channel) = ipc::spawn(command)?;
        crate::cleanup::kill(child.id());
        if let Some(output) = child.stdout.take() {
            forward(output, std::io::stdout());
        }
        if let Some(output) = child.stderr.take() {
            forward(output, std::io::stderr());
        }
        let child = Arc::new(Mutex::new(child));
        self.children.push(child.clone());
        let mut noticed = interpreter.vite.is_none();
        let (first, ready) = mpsc::channel::<Result<()>>();
        let (events, stopping) = (events.clone(), self.stopping.clone());
        std::thread::spawn(move || {
            let platform = interpreter.platform;
            for message in channel.messages() {
                if *stopping.lock().unwrap() {
                    return;
                }
                match interpreter.read(&message) {
                    Outcome::Nothing => {}
                    Outcome::Ready => {
                        interpreter.ready = true;
                        let _ = first.send(Ok(()));
                    }
                    Outcome::Failed(error) => {
                        let _ = first.send(Err(error));
                    }
                    Outcome::Rebuilt(rebuilt) => {
                        let _ = events.send(Event::Rebuilt(platform, rebuilt));
                    }
                    Outcome::Restart(reason) => {
                        let _ = events.send(Event::RestartApp(platform, reason));
                    }
                }
            }
            if *stopping.lock().unwrap() {
                return;
            }
            let code = Self::exit_code(&child);
            if crate::cleanup::is_interrupted() {
                return;
            }
            if interpreter.ready {
                let _ = events.send(Event::BundlerExited(platform, code));
            } else {
                let _ = first.send(Err(anyhow!(exited.replace("{code}", &code.to_string()))));
            }
        });
        let started = Instant::now();
        loop {
            match ready.recv_timeout(Duration::from_secs(1)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("The bundler stopped."),
            }
            if !noticed && started.elapsed() > Duration::from_secs(60) {
                noticed = true;
                ui::info("Still waiting for the first Vite build...");
            }
        }
    }

    pub fn start(ctx: &Ctx, job: &Job, events: &Sender<Event>) -> Result<Self> {
        let mut watcher = Self {
            children: vec![],
            stopping: Arc::default(),
        };
        let hot = is_vite_hot(job);
        if hot && vite_supports(job, "singleProcessDev") {
            let (command, port) = serve_command(ctx, job, true)?;
            announce(job, port);
            watcher.follow(
                command,
                Interpreter::new(job, true),
                events,
                "The Vite dev server exited with code {code} before it wrote the app's bundle.".into(),
            )?;
            ui::info(format!("Vite dev server ready (HMR for {}).", job.platform.name()));
            return Ok(watcher);
        }
        let server = hot.then(|| watcher.serve(ctx, job, events));
        let mut command = build_command(ctx, job)?.command();
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        watcher.follow(
            command,
            Interpreter::new(job, false),
            events,
            format!(
                "Executing {} failed with exit code {{code}}.",
                job.project.bundler()
            ),
        )?;
        match server {
            Some(Ok(port)) => await_port(job, port),
            Some(Err(error)) => ui::warn(format!(
                "Failed to start the Vite dev server: {error:#}. HMR may be unavailable."
            )),
            None => {}
        }
        Ok(watcher)
    }

    fn serve(&mut self, ctx: &Ctx, job: &Job, events: &Sender<Event>) -> Result<u16> {
        let (command, port) = serve_command(ctx, job, false)?;
        announce(job, port);
        let (child, channel) = ipc::spawn(command)?;
        crate::cleanup::kill(child.id());
        let child = Arc::new(Mutex::new(child));
        self.children.push(child.clone());
        let (events, stopping, platform) = (events.clone(), self.stopping.clone(), job.platform);
        std::thread::spawn(move || {
            for message in channel.messages() {
                if message["type"] == "nativescript:restart" {
                    let reason = message["reason"].as_str().filter(|r| !r.is_empty());
                    let reason = reason.unwrap_or("the Vite dev server requested it").into();
                    let _ = events.send(Event::RestartApp(platform, reason));
                }
            }
            if *stopping.lock().unwrap() {
                return;
            }
            let code = Self::exit_code(&child);
            if !crate::cleanup::is_interrupted() {
                ui::warn(format!(
                    "Vite dev server for {} exited with code {code}.",
                    platform.name()
                ));
            }
        });
        Ok(port)
    }
}

fn announce(job: &Job, port: u16) {
    ui::info(format!(
        "Starting Vite dev server (HMR) for {} on port {port}…",
        job.platform.name()
    ));
}

fn serve_command(
    ctx: &Ctx,
    job: &Job,
    single_process: bool,
) -> Result<(std::process::Command, u16)> {
    let port = dev_server_port(job.platform)?;
    let env = env_data(ctx, job)?;
    let run = node(ctx, job)
        .arg(executable(job)?)
        .arg("serve")
        .arg(format!("--config={}", job.project.bundler_config().display()))
        .args(["--mode=development", "--"])
        .args(env_flags(job, &env));
    let mut run = with_env(ctx, job, &env, run)?;
    if single_process {
        run = run.env("NS_VITE_SINGLE_PROCESS", "1");
    }
    let mut command = run.command();
    if crate::shortcuts::own_terminal() {
        command.stdin(Stdio::null());
    }
    Ok((command, port))
}

fn is_listening(port: u16) -> bool {
    TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1)).is_ok()
}

fn await_port(job: &Job, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if is_listening(port) {
            ui::info(format!(
                "Vite dev server ready on port {port} (HMR for {}).",
                job.platform.name()
            ));
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    ui::warn(format!(
        "Vite dev server port {port} not observed open within the readiness probe window; continuing (it may bind shortly)."
    ));
}

fn is_free(port: u16) -> bool {
    let bindable = !matches!(
        TcpListener::bind(("0.0.0.0", port)),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse
    );
    bindable && !is_listening(port)
}

/// The port of the platform's dev server, chosen once.
pub fn dev_server_port(platform: Platform) -> Result<u16> {
    static PORTS: Mutex<Option<HashMap<Platform, u16>>> = Mutex::new(None);
    let mut ports = PORTS.lock().unwrap();
    let ports = ports.get_or_insert_default();
    if let Some(port) = ports.get(&platform) {
        return Ok(*port);
    }
    let preferred = std::env::var("NS_HMR_PORT")
        .ok()
        .and_then(|port| port.parse().ok())
        .filter(|port| *port > 0)
        .unwrap_or(5173u16);
    let strict = std::env::var("NS_HMR_STRICT_PORT").is_ok_and(|v| v == "1" || v == "true");
    for port in preferred..=u16::MAX {
        if !ports.values().any(|taken| *taken == port) && is_free(port) {
            if port != preferred {
                ui::info(format!(
                    "Vite dev server port {preferred} is in use; using port {port} for {} instead.",
                    platform.name()
                ));
            }
            ports.insert(platform, port);
            return Ok(port);
        }
        if strict {
            return Err(fail(format!(
                "Vite dev server port {preferred} is in use and NS_HMR_STRICT_PORT is set. Free the port, or pick another one with NS_HMR_PORT."
            )));
        }
    }
    Err(fail(format!(
        "Unable to find a free port for the Vite dev server (tried {preferred}-65535). Set NS_HMR_PORT to a free port."
    )))
}

pub fn dev_server_token(platform: Platform) -> String {
    use base64::Engine;
    static TOKENS: Mutex<Option<HashMap<Platform, String>>> = Mutex::new(None);
    TOKENS
        .lock()
        .unwrap()
        .get_or_insert_default()
        .entry(platform)
        .or_insert_with(|| {
            let mut bytes = [0u8; 24];
            getrandom::fill(&mut bytes).expect("the system has a source of randomness");
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        })
        .clone()
}

/// The path a bundled file has inside the app on the device.
pub fn relative_to_bundle<'a>(job: &Job, file: &'a Path) -> Option<&'a Path> {
    file.strip_prefix(job.bundle_dir()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn interpreter(hmr: bool) -> Interpreter {
        Interpreter {
            platform: Platform::Ios,
            bundler: "Webpack".into(),
            bundle_dir: "/app".into(),
            hmr,
            single_process: false,
            vite: None,
            ready: false,
            counted_first: false,
            expected_hash: String::new(),
            uncopied: vec![],
        }
    }

    fn rebuilt(outcome: Outcome) -> Rebuilt {
        match outcome {
            Outcome::Rebuilt(rebuilt) => rebuilt,
            _ => panic!("expected a rebuild"),
        }
    }

    #[test]
    fn current_plugins_report_compilations() {
        let mut messages = interpreter(true);
        let message = json!({
            "type": "compilation", "version": 1, "hash": "next",
            "data": {
                "emittedAssets": ["bundle.abc.hot-update.js", "bundle.js"],
                "staleAssets": ["old.js"],
            },
        });
        assert!(matches!(messages.read(&message), Outcome::Ready));
        messages.ready = true;
        let result = rebuilt(messages.read(&message));
        assert_eq!(result.hash, "abc");
        assert_eq!(result.stale, [PathBuf::from("/app/old.js")]);
        assert!(result.hot_only);
    }

    #[test]
    fn older_plugins_report_emitted_files_and_expected_hashes() {
        let mut messages = interpreter(true);
        let first = json!({"emittedFiles": ["bundle.js"], "chunkFiles": [], "hash": "h1"});
        assert!(matches!(messages.read(&first), Outcome::Nothing));
        assert!(matches!(
            messages.read(&json!("Webpack compilation complete.")),
            Outcome::Ready
        ));
        messages.ready = true;
        let result = rebuilt(messages.read(&json!({
            "emittedFiles": ["bundle.js", "bundle.h1.hot-update.js"],
            "chunkFiles": ["bundle.js"],
            "hash": "h2",
        })));
        assert_eq!(result.files, [PathBuf::from("/app/bundle.h1.hot-update.js")]);
        assert_eq!(result.fallback, [PathBuf::from("/app/bundle.js")]);
        assert_eq!(result.hash, "h1");
        assert!(result.hot_only);
    }
}
