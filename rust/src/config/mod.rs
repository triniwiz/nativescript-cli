pub mod edit;
pub mod eval;
pub mod value;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use oxc::allocator::Allocator;
use oxc::codegen::Codegen;
use oxc::parser::Parser;
use oxc::semantic::SemanticBuilder;
use oxc::transformer::{TransformOptions, Transformer};
use serde_json::{Map, Value as Json, json};

pub use value::Js;

use crate::errors::fail;
use crate::ui;

pub const CONFIG_TS: &str = "nativescript.config.ts";
pub const CONFIG_JS: &str = "nativescript.config.js";
/// `defineConfig` and `mergeConfig`, as JavaScript.
pub const API: &str = include_str!("../../assets/config-api.js");
pub const CONFIG_LEGACY: &str = "nsconfig.json";
pub const PLATFORMS: [&str; 4] = ["android", "ios", "visionos", "tvos"];

#[derive(Debug, Clone, Default)]
pub struct ConfigEnv {
    pub command: Option<String>,
    pub platform: Option<String>,
    pub release: bool,
    pub env: Map<String, Json>,
}

impl ConfigEnv {
    pub fn to_json(&self, project_dir: &Path) -> Json {
        let unit_testing = self
            .env
            .get("unitTesting")
            .is_some_and(|v| !matches!(v, Json::Null | Json::Bool(false)));
        let mut json = json!({
            "release": self.release,
            "test": self.command.as_deref() == Some("test") || unit_testing,
            "env": self.env,
            "projectDir": project_dir,
        });
        if let Some(command) = &self.command {
            json["command"] = command.as_str().into();
        }
        if let Some(platform) = &self.platform {
            json["platform"] = platform.as_str().into();
        }
        json
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigFile {
    Script(PathBuf),
    Legacy(PathBuf),
    Missing,
}

pub fn detect(project_dir: &Path, name: Option<&str>) -> ConfigFile {
    let named = std::env::var("NATIVESCRIPT_CONFIG_NAME")
        .ok()
        .or_else(|| name.map(Into::into))
        .filter(|n| !n.is_empty() && n != "false");
    let candidates = |extension: &str, default: &str| -> Option<PathBuf> {
        named
            .iter()
            .map(|n| match n.ends_with(extension) {
                true => n.clone(),
                false => format!("{n}{extension}"),
            })
            .chain([default.to_string()])
            .map(|n| project_dir.join(n))
            .find(|p| p.exists())
    };

    let ts = candidates(".ts", CONFIG_TS);
    let js = candidates(".js", CONFIG_JS);
    if let (Some(ts), Some(_)) = (&ts, &js) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        let dir = ts.parent().unwrap_or(project_dir).display().to_string();
        WARNED.call_once(|| {
            ui::warn(format!(
                "You have both a {CONFIG_JS} and {CONFIG_TS} file in {dir}. Defaulting to {CONFIG_TS}."
            ))
        });
    }
    match ts.or(js) {
        Some(path) => ConfigFile::Script(path),
        None => candidates(".json", CONFIG_LEGACY).map_or(ConfigFile::Missing, ConfigFile::Legacy),
    }
}

fn strip_types(source: &str, path: &Path) -> Result<String> {
    let allocator = Allocator::default();
    let kind = eval::source_type(&path.to_string_lossy());
    let parsed = Parser::new(&allocator, source, kind).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let details: Vec<String> = parsed.diagnostics.iter().map(|d| d.to_string()).collect();
        bail!("{} does not parse: {}", path.display(), details.join("; "));
    }
    let mut program = parsed.program;
    let scoping = SemanticBuilder::new()
        .build(&program)
        .semantic
        .into_scoping();
    Transformer::new(&allocator, path, &TransformOptions::default())
        .build_with_scoping(scoping, &mut program);
    Ok(Codegen::new().build(&program).code)
}

fn package_dependencies(dir: &Path) -> Vec<String> {
    read_json(&dir.join("package.json"))
        .and_then(|p| Some(p["dependencies"].as_object()?.keys().cloned().collect()))
        .unwrap_or_default()
}

fn run_with_node(source: &str, path: &Path, env: &Json) -> Result<Js> {
    let typescript = path.extension().is_some_and(|e| e == "ts");
    let commonjs = !typescript && source.contains("module.exports");
    let code = if typescript {
        strip_types(source, path)?
    } else {
        source.to_string()
    };
    let request = json!({
        "file": path,
        "code": code,
        "format": if commonjs { "commonjs" } else { "module" },
        "env": env,
        "api": API,
        "dependencies": package_dependencies(path.parent().unwrap_or(Path::new("."))),
    });

    let mut child = Command::new("node")
        .args(["--no-warnings", "--input-type=module", "-e"])
        .arg(include_str!("../../assets/eval-config.mjs"))
        .current_dir(path.parent().unwrap_or(Path::new(".")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Node.js is required to evaluate this config")?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(fail(format!(
            "Unable to evaluate {}:\n{}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(Js::from_json(&serde_json::from_slice(&output.stdout)?))
}

fn evaluate(source: &str, path: &Path, env: &Json) -> Result<Js> {
    match eval::evaluate(source, &path.to_string_lossy(), &Js::from_json(env)) {
        Ok(config) if !matches!(config.at("nativeDependencies"), Some(Js::Function(_))) => {
            Ok(config)
        }
        Ok(_) => run_with_node(source, path, env),
        Err(eval::Dynamic(reason)) => {
            ui::trace(format!("Evaluating {} with Node: {reason}.", path.display()));
            run_with_node(source, path, env)
        }
    }
}

fn read_json(path: &Path) -> Option<Json> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn merge_missing(target: &mut Json, source: &Json) {
    if let (Json::Object(target), Json::Object(source)) = (target, source) {
        for (key, value) in source {
            match target.get_mut(key) {
                Some(existing) => merge_missing(existing, value),
                None => {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

pub fn read_legacy(project_dir: &Path, path: Option<&Path>) -> Js {
    let nsconfig = path.and_then(read_json).unwrap_or_else(|| json!({}));
    let mut config = json!({});

    let app = nsconfig["appPath"].as_str().unwrap_or_else(|| {
        if project_dir.join("src").exists() { "src" } else { "app" }
    });
    if let Some(Json::Object(embedded)) = read_json(&project_dir.join(app).join("package.json")) {
        let supported = [
            "android",
            "ios",
            "profiling",
            "cssParser",
            "discardUncaughtJsExceptions",
            "main",
        ];
        let picked: Map<String, Json> = embedded
            .into_iter()
            .filter(|(k, _)| supported.contains(&k.as_str()))
            .collect();
        merge_missing(&mut config, &picked.into());
    }

    if nsconfig["id"].is_null()
        && let Some(package) = read_json(&project_dir.join("package.json"))
    {
        match &package["nativescript"]["id"] {
            Json::String(id) => merge_missing(&mut config, &json!({ "id": id })),
            Json::Object(ids) => {
                for (platform, id) in ids {
                    merge_missing(&mut config, &json!({ platform.as_str(): { "id": id } }));
                }
            }
            _ => {}
        }
    }

    merge_missing(&mut config, &nsconfig);
    Js::from_json(&config)
}

pub fn read(project_dir: &Path, name: Option<&str>, env: &ConfigEnv) -> Result<Js> {
    match detect(project_dir, name) {
        ConfigFile::Script(path) => {
            let source = std::fs::read_to_string(&path)
                .with_context(|| format!("Unable to read {}", path.display()))?;
            let dir = path.parent().unwrap_or(project_dir);
            evaluate(&source, &path, &env.to_json(dir))
        }
        ConfigFile::Legacy(path) => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                ui::warn(format!(
                    "You are using the deprecated {CONFIG_LEGACY} file. Just be aware that NativeScript now has an improved nativescript.config.(js|ts) file for when you're ready to upgrade this project."
                ))
            });
            Ok(read_legacy(project_dir, Some(&path)))
        }
        ConfigFile::Missing => Ok(read_legacy(project_dir, None)),
    }
}

pub fn write_default(project_dir: &Path, app_id: &str) -> Result<()> {
    let path = project_dir.join(CONFIG_TS);
    if path.exists() {
        return Ok(());
    }
    let app = ["src", "app"]
        .into_iter()
        .find(|p| project_dir.join(p).exists())
        .unwrap_or("app");
    std::fs::write(
        path,
        format!(
            "import {{ defineConfig }} from 'nativescript';

export default defineConfig({{
  id: '{app_id}',
  appPath: '{app}',
  appResourcesPath: 'App_Resources',
}});"
        ),
    )?;
    Ok(())
}

/// Returns false when the config is valid but has to be edited by hand.
pub fn set(
    project_dir: &Path,
    name: Option<&str>,
    env: &ConfigEnv,
    key: &str,
    value: &Js,
) -> Result<bool> {
    let path = match detect(project_dir, name) {
        ConfigFile::Script(path) => path,
        ConfigFile::Legacy(path) => {
            let mut json = read_json(&path).unwrap_or_else(|| json!({}));
            let pointer = key.split('.').fold(&mut json, |node, part| {
                if !node.is_object() {
                    *node = json!({});
                }
                &mut node[part]
            });
            *pointer = value.to_json();
            std::fs::write(&path, serde_json::to_string_pretty(&json)? + "\n")?;
            return Ok(true);
        }
        ConfigFile::Missing => {
            write_default(project_dir, "")?;
            project_dir.join(CONFIG_TS)
        }
    };
    let file = path.file_name().unwrap().to_string_lossy().into_owned();
    let source = std::fs::read_to_string(&path)?;
    let by_hand = |reason: String| {
        ui::error(reason);
        ui::info(format!("Set {key} to {} in {file} by hand.", value.display()));
        Ok(false)
    };

    let updated = match edit::set_value(&source, &file, key, value) {
        Ok(updated) => updated,
        Err(edit::EditError::Callback) => {
            return by_hand(format!(
                "{file} exports a defineConfig callback, which the CLI cannot edit."
            ));
        }
        Err(edit::EditError::Unsupported(reason)) => {
            return by_hand(format!("Failed to update {file}: {reason}."));
        }
    };

    let dir = path.parent().unwrap_or(project_dir);
    let written = evaluate(&updated, &path, &env.to_json(dir))?;
    if written.at(key) != Some(value) {
        return by_hand(format!("Failed to update {file}."));
    }
    std::fs::write(&path, updated)?;
    Ok(true)
}

/// Wraps a plain object config in `defineConfig`. `None` when there is nothing to wrap.
pub fn define(project_dir: &Path, name: Option<&str>) -> Option<(PathBuf, String)> {
    let ConfigFile::Script(path) = detect(project_dir, name) else {
        return None;
    };
    let source = std::fs::read_to_string(&path).ok()?;
    let updated = edit::define_config(&source, &path.to_string_lossy())?;
    Some((path, updated))
}
