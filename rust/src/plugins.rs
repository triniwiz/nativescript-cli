use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rayon::prelude::*;
use serde_json::{Value, json};

use crate::config::Js;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::packages::{installed_version, semver};
use crate::project::Project;
use crate::ui;

#[derive(Debug, Clone, PartialEq)]
pub struct Dependency {
    pub name: String,
    pub dir: PathBuf,
    pub version: String,
    pub depth: usize,
    /// The package's `nativescript` key; null when it has none.
    pub nativescript: Value,
    pub dependencies: Vec<String>,
}

impl Dependency {
    pub fn is_plugin(&self) -> bool {
        !matches!(self.nativescript, Value::Null | Value::Bool(false))
    }

    pub fn platforms_dir(&self, platform: &str) -> PathBuf {
        self.dir.join("platforms").join(platform)
    }

    pub fn to_json(&self) -> Value {
        let mut json = json!({
            "name": self.name,
            "directory": self.dir,
            "version": self.version,
            "depth": self.depth,
        });
        if self.is_plugin() {
            json["nativescript"] = self.nativescript.clone();
        }
        json
    }
}

fn keys(value: &Value) -> Vec<String> {
    value
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

fn strings(config: Option<&Js>) -> Vec<String> {
    match config {
        Some(Js::Array(items)) => items.iter().map(Js::display).collect(),
        _ => vec![],
    }
}

pub fn ignored(project: &Project) -> Vec<String> {
    strings(project.config.at("ignoredNativeDependencies"))
}

struct Queued {
    name: String,
    from: PathBuf,
    depth: usize,
    dir: Option<PathBuf>,
}

fn listed(project: &Project, ignored: &[String]) -> Result<Vec<Queued>> {
    let queued = |name: String, dir| Queued {
        name,
        from: project.dir.clone(),
        depth: 0,
        dir,
    };
    let Some(setting) = project.config.at("nativeDependencies") else {
        return Ok(keys(&project.package["dependencies"])
            .into_iter()
            .map(|name| queued(name, None))
            .collect());
    };
    let entries = match setting {
        Js::Array(items) if items.iter().all(|i| matches!(i, Js::String(s) if !s.is_empty())) => {
            strings(Some(setting))
        }
        _ => {
            return Err(fail(
                "nativeDependencies in the nativescript.config must be a list of package names or paths, or a function returning one.",
            ));
        }
    };
    let (mut found, mut missing) = (vec![], vec![]);
    let mut seen = HashSet::new();
    for entry in entries.into_iter().filter(|e| seen.insert(e.clone())) {
        let is_path = entry.starts_with('.') || Path::new(&entry).is_absolute();
        let dir = if is_path {
            Some(fsx::resolve(&project.dir, &entry)).filter(|d| d.join("package.json").exists())
        } else {
            fsx::resolve_package(&entry, &project.dir)
        };
        match dir {
            Some(dir) if is_path => {
                let dir = dir.canonicalize().unwrap_or(dir);
                let name = fsx::try_json(&dir.join("package.json"))
                    .and_then(|p| p["name"].as_str().map(String::from))
                    .unwrap_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().into());
                found.push(queued(name, Some(dir)));
            }
            Some(dir) => found.push(queued(entry, Some(dir))),
            None if ignored.contains(&entry) => {}
            None => missing.push(entry),
        }
    }
    if !missing.is_empty() {
        return Err(fail(format!(
            "Could not find {}, listed in nativeDependencies in the nativescript.config.(js|ts). Install what is missing or take it off the list.",
            missing.join(", ")
        )));
    }
    Ok(found)
}

/// Every package the app ships, breadth first, resolved the way Node would.
pub fn production(project: &Project) -> Result<Vec<Dependency>> {
    let ignored = ignored(project);
    let mut queue: VecDeque<Queued> = listed(project, &ignored)?.into();
    let mut seen = HashSet::new();
    let mut resolved: Vec<Dependency> = vec![];
    while let Some(next) = queue.pop_front() {
        let dir = next
            .dir
            .or_else(|| fsx::resolve_package(&next.name, &next.from))
            .or_else(|| fsx::resolve_package(&next.name, &project.dir));
        let Some(dir) = dir.filter(|dir| seen.insert(dir.clone())) else {
            continue;
        };
        let Some(package) = fsx::try_json(&dir.join("package.json")) else {
            continue;
        };
        let dependencies = keys(&package["dependencies"]);
        for name in &dependencies {
            queue.push_back(Queued {
                name: name.clone(),
                from: dir.clone(),
                depth: next.depth + 1,
                dir: None,
            });
        }
        resolved.push(Dependency {
            name: next.name,
            version: package["version"].as_str().unwrap_or_default().into(),
            depth: next.depth,
            nativescript: package["nativescript"].clone(),
            dependencies,
            dir,
        });
    }
    resolved.retain(|d| !ignored.contains(&d.name));
    Ok(resolved)
}

fn reinstall_advice(project_dir: &Path) -> String {
    let locks: Vec<&str> = [
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
    ]
    .into_iter()
    .filter(|file| project_dir.join(file).exists())
    .collect();
    let locks = match locks.is_empty() {
        true => String::new(),
        false => format!(" and {}", locks.join(", ")),
    };
    format!("\nProbably you need to update your dependencies, remove node_modules{locks} and try again.")
}

fn drop_duplicate_frameworks(
    mut plugins: Vec<Dependency>,
    project_dir: &Path,
    platform: &str,
) -> Result<Vec<Dependency>> {
    let mut by_framework: Vec<(String, Vec<(Dependency, PathBuf)>)> = vec![];
    for plugin in &plugins {
        let dir = plugin.platforms_dir(platform);
        for file in fsx::list(&dir).into_iter().filter(|f| f.ends_with(".framework")) {
            let entry = (plugin.clone(), dir.join(&file));
            match by_framework.iter_mut().find(|(name, _)| *name == file) {
                Some((_, all)) => all.push(entry),
                None => by_framework.push((file, vec![entry])),
            }
        }
    }
    for (framework, uses) in by_framework.into_iter().filter(|(_, uses)| uses.len() > 1) {
        let first = &uses[0].0;
        if uses.iter().any(|(d, _)| d.name != first.name) {
            let locations: Vec<String> = uses.iter().map(|(_, l)| l.display().to_string()).collect();
            return Err(fail(format!(
                "Detected the framework {framework} is installed from multiple plugins at locations:\n{}\n{}",
                locations.join("\n"),
                reinstall_advice(project_dir)
            )));
        }
        if uses.iter().any(|(d, _)| d.version != first.version) {
            let paths: String = uses
                .iter()
                .map(|(d, _)| format!("* Path: {}, version: {}\n", d.dir.display(), d.version))
                .collect();
            return Err(fail(format!(
                "Cannot use the same framework {framework} multiple times in your application.\nThis framework comes from {} plugin, which is installed multiple times in node_modules:\n{paths}{}",
                first.name,
                reinstall_advice(project_dir)
            )));
        }
        let locations: Vec<String> = uses.iter().map(|(d, _)| d.dir.display().to_string()).collect();
        ui::warn(format!(
            "Detected the framework {framework} is installed multiple times from the same versions of plugin ({}) at locations: {}",
            first.version,
            locations.join(", ")
        ));
        let kept = uses.iter().map(|(d, _)| d).min_by_key(|d| d.depth).unwrap();
        ui::info(ui::green(&format!(
            "CLI will use only the native code from '{}'.",
            kept.dir.display()
        )));
        plugins.retain(|p| p.name != kept.name || p.dir == kept.dir);
    }
    Ok(plugins)
}

/// The production dependencies with a `nativescript` key, one per name.
pub fn production_plugins(project: &Project, platform: &str) -> Result<Vec<Dependency>> {
    plugins_among(production(project)?, project, platform)
}

pub fn plugins_among(
    dependencies: Vec<Dependency>,
    project: &Project,
    platform: &str,
) -> Result<Vec<Dependency>> {
    let mut plugins: Vec<Dependency> = dependencies
        .into_iter()
        .filter(Dependency::is_plugin)
        .collect();
    if platform == "ios" {
        plugins = drop_duplicate_frameworks(plugins, &project.dir, platform)?;
    }
    let mut names = HashSet::new();
    plugins.retain(|p| names.insert(p.name.clone()));
    Ok(plugins)
}

pub fn ensure_installed(ctx: &Ctx, project: &Project) -> Result<()> {
    let missing = ["dependencies", "devDependencies"]
        .iter()
        .flat_map(|key| keys(&project.package[key]))
        .any(|name| fsx::resolve_package(&name, &project.dir).is_none());
    if missing || ctx.flag("force") {
        ctx.install_all(&project.dir)?;
    }
    fsx::ensure_dir(&project.dir.join("node_modules"))
}

/// The plugins package.json lists directly.
pub fn installed(ctx: &Ctx, project: &Project) -> Result<Vec<Dependency>> {
    ensure_installed(ctx, project)?;
    Ok(keys(&project.package["dependencies"])
        .into_iter()
        .filter_map(|name| {
            let Some(dir) = fsx::resolve_package(&name, &project.dir) else {
                ui::warn(format!(
                    "Could not find module {}. It may have been removed or is not installed. Skipping.",
                    ui::yellow(&name)
                ));
                return None;
            };
            let package = fsx::try_json(&dir.join("package.json"))?;
            Some(Dependency {
                version: package["version"].as_str().unwrap_or_default().into(),
                nativescript: package["nativescript"].clone(),
                dependencies: keys(&package["dependencies"]),
                depth: 0,
                name,
                dir,
            })
        })
        .filter(Dependency::is_plugin)
        .collect())
}

fn installed_platforms(project: &Project) -> Vec<&'static str> {
    crate::config::PLATFORMS
        .into_iter()
        .filter(|p| project.platforms_dir.join(p).exists())
        .collect()
}

pub fn add(ctx: &Ctx, project: &Project, spec: &str) -> Result<()> {
    ensure_installed(ctx, project)?;
    let tarball = fsx::absolute(spec);
    let spec = if spec.contains(".tgz") && tarball.exists() {
        tarball.display().to_string()
    } else {
        spec.to_string()
    };
    if ctx.flag("disableNpmInstall") {
        return Ok(());
    }
    let mut flags = vec!["--save"];
    if ctx.flag("ignoreScripts") {
        flags.push("--ignore-scripts");
    }
    let manager = ctx.packages();
    let name = ctx
        .hooked(
            "install",
            &project.dir,
            json!({"packageName": spec, "pathToSave": project.dir, "config": {"save": true}}),
            || manager.install_package(&spec, &project.dir, &flags),
        )?
        .name;
    let package = fsx::resolve_package(&name, &project.dir)
        .and_then(|dir| fsx::try_json(&dir.join("package.json")))
        .unwrap_or(Value::Null);
    if package["nativescript"].is_null() {
        manager.uninstall(&name, &project.dir, true)?;
        return Err(fail(format!(
            "{spec} is not a valid NativeScript plugin. Verify that the plugin package.json file contains a nativescript key and try again."
        )));
    }
    if let Some(required) = package["nativescript"]["platforms"].as_object() {
        for platform in installed_platforms(project) {
            let current = project.runtime(platform).version.unwrap_or_default();
            match required.get(platform).and_then(Value::as_str) {
                None => ui::warn(format!("{name} is not supported for {platform}.")),
                Some(wanted) if semver::lt(&current, wanted) => ui::warn(format!(
                    "{name} requires at least version {wanted} of platform {platform}. Currently installed version is {current}."
                )),
                Some(_) => {}
            }
        }
    }
    ui::info(format!("Successfully installed plugin {name}."));
    Ok(())
}

pub fn remove(ctx: &Ctx, project: &Project, name: &str) -> Result<()> {
    ctx.packages().uninstall(name, &project.dir, true)?;
    let platforms = installed_platforms(project);
    for platform in &platforms {
        ui::info(format!("Successfully removed plugin {name} for {platform}."));
    }
    if platforms.is_empty() {
        ui::info(format!("Successfully removed plugin {name}"));
    }
    Ok(())
}

pub mod scan {
    use super::*;

    const BUNDLER_CONFIGS: [(&str, &str); 2] = [
        ("webpack", "nativescript.webpack.js"),
        ("vite", "nativescript.vite.mjs"),
    ];

    type Used = HashMap<String, (PathBuf, Option<String>)>;

    fn listed(package: &Value) -> Vec<String> {
        let mut names = keys(&package["dependencies"]);
        names.extend(keys(&package["devDependencies"]));
        names
    }

    fn collect(modules: &Path, found: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>) {
        for entry in fsx::list(modules).into_iter().filter(|e| !e.starts_with('.')) {
            let dirs = if entry.starts_with('@') {
                let scope = modules.join(&entry);
                fsx::list(&scope).into_iter().map(|n| scope.join(n)).collect()
            } else {
                vec![modules.join(&entry)]
            };
            for dir in dirs.into_iter().filter(|d| d.join("package.json").exists()) {
                let real = dir.canonicalize().unwrap_or(dir);
                if seen.insert(real.clone()) {
                    found.push(real.clone());
                    collect(&real.join("node_modules"), found, seen);
                }
            }
        }
    }

    fn required_by(project_dir: &Path) -> (Vec<PathBuf>, HashMap<PathBuf, String>) {
        let mut queue: VecDeque<(String, PathBuf, Option<String>)> = project_dir
            .ancestors()
            .filter_map(|dir| Some((dir, fsx::try_json(&dir.join("package.json"))?)))
            .flat_map(|(dir, package)| {
                listed(&package).into_iter().map(move |name| (name, dir.to_path_buf(), None))
            })
            .collect();
        let (mut order, mut seen, mut parents) = (vec![], HashSet::new(), HashMap::new());
        while let Some((name, from, parent)) = queue.pop_front() {
            let Some(dir) = fsx::resolve_package(&name, &from).filter(|d| seen.insert(d.clone()))
            else {
                continue;
            };
            if let Some(parent) = parent {
                parents.insert(dir.clone(), parent);
            }
            let package = fsx::try_json(&dir.join("package.json")).unwrap_or(Value::Null);
            for dependency in keys(&package["dependencies"]) {
                queue.push_back((dependency, dir.clone(), Some(name.clone())));
            }
            order.push(dir);
        }
        (order, parents)
    }

    fn status(name: &str, dir: &Path, used: &Used, absent: &str) -> Value {
        match used.get(name) {
            Some((current, _)) if current == dir => json!({"included": true}),
            Some((current, version)) => json!({
                "included": false,
                "reason": format!(
                    "the app uses {} instead",
                    version.clone().unwrap_or_else(|| current.display().to_string())
                ),
            }),
            None => json!({"included": false, "reason": absent}),
        }
    }

    fn merge(target: &mut Value, extra: Value) {
        if let (Some(target), Value::Object(extra)) = (target.as_object_mut(), extra) {
            target.extend(extra);
        }
    }

    pub fn run(project: &Project) -> Result<Vec<Value>> {
        let root = project.dir.canonicalize()?;
        let mut packaged = Used::new();
        for d in production(project)? {
            packaged.entry(d.name).or_insert((d.dir, Some(d.version)));
        }
        let direct: Used = listed(&project.package)
            .into_iter()
            .filter_map(|name| {
                let dir = fsx::resolve_package(&name, &root)?;
                let version = installed_version(&name, &root);
                Some((name, (dir, version)))
            })
            .collect();
        let (required, parents) = required_by(&root);

        let (mut dirs, mut seen) = (vec![], HashSet::from([root.clone()]));
        for dir in root.ancestors() {
            collect(&dir.join("node_modules"), &mut dirs, &mut seen);
        }
        for dir in required.into_iter().chain(packaged.values().map(|(d, _)| d.clone())) {
            if seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        }

        let ignored = ignored(project);
        let not_packaged = |name: &str| {
            if ignored.iter().any(|i| i == name) {
                "in ignoredNativeDependencies"
            } else if project.config.at("nativeDependencies").is_some() {
                "not in nativeDependencies"
            } else if !project.package["devDependencies"][name].is_null() {
                "only in devDependencies"
            } else {
                "not in dependencies"
            }
        };
        let app_bundler = if project.bundler() == "vite" { "vite" } else { "webpack" };

        let mut plugins: Vec<Value> = dirs
            .par_iter()
            .filter_map(|dir| {
                let bundlers: Vec<&str> = BUNDLER_CONFIGS
                    .iter()
                    .filter(|(_, file)| dir.join(file).exists())
                    .map(|(bundler, _)| *bundler)
                    .collect();
                let swift = || {
                    std::fs::read_to_string(dir.join("nativescript.config.ts"))
                        .is_ok_and(|text| text.contains("SPMPackages"))
                };
                let mut platforms: Vec<&str> = ["android", "ios"]
                    .into_iter()
                    .filter(|p| dir.join("platforms").join(p).exists() || (*p == "ios" && swift()))
                    .collect();
                if bundlers.is_empty() && platforms.is_empty() {
                    return None;
                }
                let package = fsx::try_json(&dir.join("package.json")).unwrap_or(Value::Null);
                if package["nativescript"].is_null() {
                    platforms.clear();
                }
                if bundlers.is_empty() && platforms.is_empty() {
                    return None;
                }
                let name = package["name"].as_str().map_or_else(
                    || dir.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    Into::into,
                );
                let mut plugin = json!({"name": name});
                if let Some(version) = package.get("version") {
                    plugin["version"] = version.clone();
                }
                plugin["directory"] = json!(dir);
                if let Some(parent) = parents.get(dir) {
                    plugin["requiredBy"] = parent.as_str().into();
                }
                if !platforms.is_empty() {
                    let mut native = json!({"platforms": platforms});
                    merge(&mut native, status(&name, dir, &packaged, not_packaged(&name)));
                    plugin["native"] = native;
                }
                if !bundlers.is_empty() {
                    let mut config = json!({"bundlers": bundlers});
                    if bundlers.contains(&app_bundler) {
                        merge(
                            &mut config,
                            status(&name, dir, &direct, "not in the app's package.json"),
                        );
                    }
                    plugin["bundlerConfig"] = config;
                }
                Some(plugin)
            })
            .collect();
        plugins.sort_by_key(|p| (p["name"].to_string(), p["directory"].to_string()));
        Ok(plugins)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::tests::sample;

    fn package(project: &Project, path: &str, json: Value) {
        fsx::write_json(&project.dir.join(path).join("package.json"), &json).unwrap();
    }

    fn app(config: &str) -> (tempfile::TempDir, Project) {
        let (root, project) = sample(
            json!({"dependencies": {"a": "1", "b": "1"}, "devDependencies": {"dev": "1"}}),
            config,
        );
        package(
            &project,
            "node_modules/a",
            json!({"version": "1.0.0", "dependencies": {"c": "2"}, "nativescript": {}}),
        );
        package(&project, "node_modules/b", json!({"version": "1.0.0", "dependencies": {"c": "1"}}));
        package(&project, "node_modules/a/node_modules/c", json!({"version": "2.0.0", "nativescript": {}}));
        package(&project, "node_modules/c", json!({"version": "1.0.0", "nativescript": {}}));
        package(&project, "node_modules/dev", json!({"version": "1.0.0", "nativescript": {}}));
        (root, project)
    }

    fn summary(all: &[Dependency]) -> Vec<String> {
        all.iter().map(|d| format!("{}@{}", d.name, d.version)).collect()
    }

    #[test]
    fn dependencies_resolve_breadth_first_from_their_parent() {
        let (_root, project) = app("export default { id: 'a.b' }");
        assert_eq!(
            summary(&production(&project).unwrap()),
            ["a@1.0.0", "b@1.0.0", "c@2.0.0", "c@1.0.0"]
        );
        assert_eq!(
            summary(&production_plugins(&project, "android").unwrap()),
            ["a@1.0.0", "c@2.0.0"]
        );
    }

    #[test]
    fn the_config_can_pick_and_ignore_dependencies() {
        let (_root, project) =
            app("export default { nativeDependencies: ['dev'], ignoredNativeDependencies: ['x'] }");
        assert_eq!(summary(&production(&project).unwrap()), ["dev@1.0.0"]);
        let (_root, project) = app("export default { nativeDependencies: ['nope'] }");
        let error = production(&project).unwrap_err().to_string();
        assert!(error.starts_with("Could not find nope, listed in"), "{error}");
        let (_root, project) = app("export default { ignoredNativeDependencies: ['c'] }");
        assert_eq!(summary(&production(&project).unwrap()), ["a@1.0.0", "b@1.0.0"]);
    }

    #[test]
    fn frameworks_from_two_plugins_are_an_error() {
        let (_root, project) = app("export default { id: 'a.b' }");
        for path in ["a", "c"] {
            let dir = format!("node_modules/{path}/platforms/ios/X.framework");
            fsx::ensure_dir(&project.dir.join(dir)).unwrap();
        }
        let error = production_plugins(&project, "ios").unwrap_err().to_string();
        assert!(error.contains("installed from multiple plugins"), "{error}");
    }

    #[test]
    fn scanning_explains_what_is_left_out() {
        let (_root, project) = app("export default { id: 'a.b' }");
        for path in ["a", "dev"] {
            let dir = format!("node_modules/{path}/platforms/android");
            fsx::ensure_dir(&project.dir.join(dir)).unwrap();
        }
        let found = scan::run(&project).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["native"]["included"], true);
        assert_eq!(found[1]["native"]["reason"], "only in devDependencies");
    }
}
