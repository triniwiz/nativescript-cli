use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::{Job, Platform};
use crate::config::{self, ConfigFile};
use crate::fsx;
use crate::ui;

const CLI_ONLY: [&str; 18] = [
    "main",
    "appPath",
    "appResourcesPath",
    "buildPath",
    "shared",
    "previewAppSchema",
    "overridePods",
    "projectName",
    "embed",
    "webpackConfigPath",
    "webpackPackageName",
    "bundlerConfigPath",
    "bundler",
    "nativeDependencies",
    "ignoredNativeDependencies",
    "cli",
    "hooks",
    "runtimeOptions",
];

const CLI_ONLY_IN_PLATFORM: [&str; 6] = [
    "id",
    "runtimePackageName",
    "SPMPackages",
    "NativeSource",
    "pluginBuildLocation",
    "discardUncaughtJsExceptions",
];

const ONCE_TOP_LEVEL: [&str; 8] = [
    "uncaughtErrorPolicy",
    "security",
    "wrapperLifetime",
    "moduleHttpCache",
    "appSchemeOrigins",
    "disableSourceMapURLRewrite",
    "showErrorDisplay",
    "enforceImportAttributes",
];

#[derive(PartialEq)]
enum Place {
    Top,
    Section,
    Dropped,
}

/// Where each runtime expects an option in the package.json it reads.
fn place(option: &str, android: bool) -> Option<Place> {
    use Place::*;
    let (ios, droid) = match option {
        "profiling" | "uncaughtErrorPolicy" | "security" | "wrapperLifetime"
        | "moduleHttpCache" | "appSchemeOrigins" => (Top, Top),
        "disableSourceMapURLRewrite" => (Section, Section),
        "showErrorDisplay" => (Top, Dropped),
        "jit" | "heapGrowth" => (Section, Dropped),
        "enforceImportAttributes" => (Dropped, Top),
        "v8Flags" | "codeCache" | "profilerOutputDir" | "gcThrottleTime"
        | "memoryCheckInterval" | "freeMemoryRatio" | "handleTimeZoneChanges"
        | "maxLogcatObjectSize" | "forceLog" | "enableLineBreakpoints"
        | "enableMultithreadedJavascript" | "interfaceProxies" | "warnRuntimeGeneratedClasses"
        | "moduleFetchConcurrency" => (Dropped, Section),
        _ => return None,
    };
    Some(if android { droid } else { ios })
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// What the runtime sees of the config, and the options that should move to `runtimeOptions`.
fn runtime_values(config: &Value, platform: Platform) -> (Map<String, Value>, Vec<String>) {
    let android = platform == Platform::Android;
    let runtime = if android { "android" } else { "ios" };
    let (mut data, mut section, mut misplaced) = (Map::new(), Map::new(), vec![]);
    if let Some(id) = config[platform.name()].get("id").or(config.get("id")) {
        data.insert("id".into(), id.clone());
    }
    for (key, value) in entries(config) {
        let key = key.as_str();
        if key == "id" || CLI_ONLY.contains(&key) || config::PLATFORMS.contains(&key) {
            continue;
        }
        data.insert(key.into(), value.clone());
        if ONCE_TOP_LEVEL.contains(&key) {
            misplaced.push(key.to_string());
        }
    }
    for (key, value) in entries(&config[runtime]) {
        if CLI_ONLY_IN_PLATFORM.contains(&key.as_str()) {
            continue;
        }
        section.insert(key.clone(), value.clone());
        if place(key, android) == Some(Place::Section) {
            misplaced.push(format!("{runtime}.{key}"));
        }
    }
    let discard = &config[runtime]["discardUncaughtJsExceptions"];
    if truthy(discard) {
        data.insert("discardUncaughtJsExceptions".into(), discard.clone());
    }
    for (key, value) in entries(&config["runtimeOptions"]) {
        match place(key, android) {
            Some(Place::Section) => section.insert(key.clone(), value.clone()),
            Some(Place::Dropped) => None,
            Some(Place::Top) | None => data.insert(key.clone(), value.clone()),
        };
    }
    if let Some(profiling) = config.get("profiling") {
        data.insert("profiling".into(), profiling.clone());
    }
    if !section.is_empty() {
        data.insert(runtime.into(), section.into());
    }
    (data, misplaced)
}

fn warn_misplaced(options: Vec<String>) {
    thread_local!(static WARNED: RefCell<HashSet<String>> = RefCell::default());
    let moves: Vec<String> = WARNED.with_borrow_mut(|warned| {
        options
            .into_iter()
            .filter(|option| warned.insert(option.clone()))
            .map(|option| {
                let key = option.trim_start_matches("ios.").trim_start_matches("android.");
                format!("  {option} -> runtimeOptions.{key}")
            })
            .collect()
    });
    if !moves.is_empty() {
        ui::warn(format!(
            "Runtime options belong under runtimeOptions in nativescript.config.(js|ts). Move:\n{}",
            moves.join("\n")
        ));
    }
}

fn destination(job: &Job) -> PathBuf {
    match job.platform {
        Platform::Android => {
            let source_set = if job.hosted { "nativescript" } else { "main" };
            job.module_dir()
                .join("src")
                .join(source_set)
                .join("assets/app/package.json")
        }
        _ => job.app_destination().join("app/package.json"),
    }
}

/// Writes the package.json the runtime boots from.
pub fn write(job: &Job, config_name: Option<&str>) -> Result<()> {
    let project = &job.project;
    if !matches!(config::detect(&project.dir, config_name), ConfigFile::Script(_)) {
        return Ok(());
    }
    ui::info("Updating runtime package.json with configuration values...");
    let config = config::read(&project.dir, config_name, &project.env)?.to_json();
    let (values, misplaced) = runtime_values(&config, job.platform);
    warn_misplaced(misplaced);

    let mut package = Map::new();
    if let Some(name) = project.package.get("name") {
        package.insert("name".into(), name.clone());
    }
    package.extend(values);
    package.insert("main".into(), "bundle".into());

    let installed = match job.platform {
        Platform::Ios | Platform::Android => {
            let name = project
                .config
                .str_at(&format!("{}.runtimePackageName", job.platform.name()))
                .map_or(format!("@nativescript/{}", job.platform.name()), Into::into);
            fsx::resolve_package(&name, &project.dir)
                .and_then(|dir| fsx::try_json(&dir.join("package.json")))
        }
        _ => None,
    };
    let mut package = Value::Object(package);
    if job.platform == Platform::Ios
        && let Some(installed) = &installed
    {
        package["ios"]["runtime"] = json!({"version": installed["version"]});
    }
    if job.platform.is_apple() && !job.release {
        package["logFormat"] = crate::ios::logs::FORMAT.into();
        package["forwardStdio"] = true.into();
    }
    if job.platform == Platform::Android
        && let Some(installed) = &installed
    {
        let mut runtime = Map::new();
        for key in ["version", "version_info", "gradle"] {
            if let Some(value) = installed.get(key) {
                runtime.insert(key.into(), value.clone());
            }
        }
        package["android"]["runtime"] = runtime.into();
    }

    let path = destination(job);
    if let Some(main) = fsx::try_json(&path)
        .and_then(|emitted| emitted["main"].as_str().map(String::from))
        .filter(|main| !main.is_empty())
    {
        package["main"] = main.into();
    }
    if let Some(stamp) = job.unique_bundle {
        let main = package["main"].as_str().unwrap_or("bundle");
        let suffix = format!(".{stamp}");
        if !main.ends_with(&suffix) {
            package["main"] = format!("{main}{suffix}").into();
        }
    }
    fsx::write(&path, fsx::to_json(&package, "\t"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_land_where_each_runtime_reads_them() {
        let config = json!({
            "id": "org.app",
            "appPath": "src",
            "custom": 1,
            "security": {"allow": true},
            "android": {"id": "org.droid", "v8Flags": "--x", "other": 2},
            "ios": {"SPMPackages": [], "jit": true, "discardUncaughtJsExceptions": true},
            "runtimeOptions": {"codeCache": true, "heapGrowth": 3, "profiling": "timeline"},
        });
        let (android, misplaced) = runtime_values(&config, Platform::Android);
        assert_eq!(
            Value::Object(android),
            json!({
                "id": "org.droid",
                "custom": 1,
                "security": {"allow": true},
                "profiling": "timeline",
                "android": {"v8Flags": "--x", "other": 2, "codeCache": true},
            })
        );
        assert_eq!(misplaced, ["security", "android.v8Flags"]);
        let (ios, _) = runtime_values(&config, Platform::Ios);
        assert_eq!(
            Value::Object(ios),
            json!({
                "id": "org.app",
                "custom": 1,
                "security": {"allow": true},
                "discardUncaughtJsExceptions": true,
                "profiling": "timeline",
                "ios": {"jit": true, "heapGrowth": 3},
            })
        );
    }
}
