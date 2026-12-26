use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::aar::{self, Aar};
use super::mirrors::{self, Mirror};
use super::tools::Tools;
use super::{cleartext, gradle};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::changes::Changes;
use crate::native::{Job, Platform};
use crate::packages::semver;
use crate::plugins::{self, Dependency};
use crate::project::Project;
use crate::ui;

const MIN_RUNTIME: &str = "1.5.0";
const MIRRORS: &str = ".ns-plugins";
pub const RELEASE_NEEDS_KEYS: &str =
    "When producing a release build, you need to specify all --key-store-* options.";

pub fn manifest(job: &Job) -> PathBuf {
    job.module_dir().join("src/main/AndroidManifest.xml")
}

fn debug_manifest(job: &Job) -> PathBuf {
    job.module_dir().join("src/debug/AndroidManifest.xml")
}

fn source_dir(job: &Job) -> PathBuf {
    job.module_dir().join("src")
}

fn res_dir(job: &Job) -> PathBuf {
    source_dir(job).join("main/res")
}

/// The Gradle project's name: the last part of the app id.
pub fn gradle_name(job: &Job) -> String {
    job.id().rsplit('.').next().unwrap_or_default().into()
}

pub fn validate_names(project: &Project) -> Result<()> {
    let id = project.id(Platform::Android.name());
    let valid = Regex::new(r"^[a-zA-Z]+(\.[a-zA-Z0-9][a-zA-Z0-9_]*)+$").unwrap();
    if !valid.is_match(&id) {
        return Err(fail(format!(
            "Package name must look like: com.company.Name. Got: {id}"
        )));
    }
    if Regex::new(r"\b[Cc]lass\b").unwrap().is_match(&id) {
        return Err(fail("class is a reserved word"));
    }
    if project.name.is_empty() {
        return Err(fail("Project name cannot be empty"));
    }
    if project.name.starts_with(|c: char| c.is_ascii_digit()) {
        return Err(fail("Project name must not begin with a number"));
    }
    Ok(())
}

fn replace_in(path: &Path, replacements: &[(&str, &str)]) -> Result<()> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let replaced = replacements
        .iter()
        .fold(text.clone(), |text, (from, to)| text.replace(from, to));
    if replaced != text {
        fsx::write(path, replaced)?;
    }
    Ok(())
}

pub fn interpolate_manifest(job: &Job) -> Result<()> {
    replace_in(&manifest(job), &[("__PACKAGE__", &job.id())])
}

fn drop_newer_values(job: &Job, sdk: Option<u32>) -> Result<()> {
    let dir = res_dir(job);
    for name in fsx::list(&dir) {
        let version = name.strip_prefix("values-v").and_then(|v| {
            let digits: String = v.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u32>().ok()
        });
        if version.is_some_and(|version| sdk.is_none_or(|sdk| sdk < version)) {
            fsx::remove(&dir.join(name))?;
        }
    }
    Ok(())
}

/// Copies what `*` would match: everything but dot files.
fn copy_visible(from: &Path, to: &Path) -> Result<()> {
    fsx::ensure_dir(to)?;
    for name in fsx::list(from).iter().filter(|n| !n.starts_with('.')) {
        fsx::copy(&from.join(name), &to.join(name))?;
    }
    Ok(())
}

pub fn create(ctx: &Ctx, job: &Job, framework: &Path, version: &str) -> Result<()> {
    let runtime = job.project.config.str_at("android.runtimePackageName");
    let scoped = runtime.is_none_or(|name| name == "@nativescript/android");
    if scoped && semver::lt(version, MIN_RUNTIME) {
        return Err(fail(format!(
            "The NativeScript CLI requires Android runtime {MIN_RUNTIME} or later to work properly."
        )));
    }
    copy_visible(framework, &job.root)?;
    let tools = Tools::detect(Some(&job.project));
    drop_newer_values(job, tools.target_sdk_for(ctx)?)?;

    let source = job.project.android_manifest();
    if !source.exists() {
        ui::warn(format!("No manifest found in {}", source.display()));
    } else if !job.project.android_resources_migrated() {
        fsx::copy(&source, &manifest(job))?;
    }

    interpolate_manifest(job)?;
    let name = job.project.name.as_str();
    replace_in(
        &res_dir(job).join("values/strings.xml"),
        &[("__NAME__", name), ("__TITLE_ACTIVITY__", name)],
    )?;
    replace_in(
        &job.root.join("settings.gradle"),
        &[("__PROJECT_NAME__", &gradle_name(job))],
    )?;
    replace_in(
        &job.project.resources_dir().join("Android/app.gradle"),
        &[("__PACKAGE__", &job.id())],
    )
}

/// Tells Gradle where the app and its resources are.
pub fn write_gradle_properties(job: &Job) -> Result<()> {
    const HEADER: &str = "# App configuration";
    let path = job.root.join("gradle.properties");
    let properties = std::fs::read_to_string(&path).unwrap_or_default();
    if properties.contains(HEADER) {
        return Ok(());
    }
    fsx::write(
        &path,
        format!(
            "{properties}\n\n{HEADER}\nappPath = {}\nappResourcesPath = {}\n",
            job.project.app_relative(),
            job.project.resources_relative()
        ),
    )
}

pub fn check_changes(job: &Job, changes: &mut Changes) {
    if job.hosted {
        return;
    }
    let current = std::fs::read_to_string(debug_manifest(job)).ok();
    changes.resources |= cleartext::needed(job) != cleartext::present(current.as_deref());
}

fn allow_dev_server(job: &Job) -> Result<()> {
    let path = debug_manifest(job);
    let current = std::fs::read_to_string(&path).ok();
    let present = cleartext::present(current.as_deref());
    match (cleartext::needed(job), present) {
        (false, true) => fsx::remove(&path),
        (true, false) => fsx::write(
            &path,
            current.map_or_else(cleartext::manifest, |text| cleartext::allow(&text)),
        ),
        _ => Ok(()),
    }
}

pub fn prepare_resources(ctx: &Ctx, job: &Job) -> Result<()> {
    let source = job.project.resources_dir().join("Android");
    let migrated = job.project.android_resources_migrated();
    let own_res = if migrated { source.join("src/main/res") } else { source.clone() };
    for name in fsx::list(&own_res).iter().filter(|n| !n.starts_with("values")) {
        fsx::remove(&res_dir(job).join(name))?;
    }
    if migrated {
        copy_visible(&source.join("src"), &source_dir(job))?;
    } else {
        copy_visible(&source, &res_dir(job))?;
        fsx::remove(&res_dir(job).join("libs"))?;
    }
    let tools = Tools::detect(Some(&job.project));
    drop_newer_values(job, tools.compile_sdk_for(ctx)?)?;
    allow_dev_server(job)
}

fn has_android_code(dependency: &Dependency) -> bool {
    let truthy = |v: &Value| !matches!(v, Value::Null | Value::Bool(false));
    truthy(&dependency.nativescript["android"])
        || truthy(&dependency.nativescript["platforms"]["android"])
}

fn one_per_name(dependencies: Vec<Dependency>) -> Vec<Dependency> {
    let mut unique: Vec<Dependency> = vec![];
    for dependency in dependencies {
        match unique.iter_mut().find(|d| d.name == dependency.name) {
            Some(known) if known.depth > dependency.depth => *known = dependency,
            Some(_) => {}
            None => unique.push(dependency),
        }
    }
    unique
}

struct Entry {
    name: String,
    directory: String,
    dependencies: Vec<String>,
}

/// Dependencies before the plugins that use them.
fn sorted(mut entries: Vec<Entry>) -> Vec<Entry> {
    let mut done: Vec<Entry> = vec![];
    loop {
        let before = entries.len();
        let mut waiting = vec![];
        for entry in entries {
            let ready = |name: &String| done.iter().any(|d| d.name == *name);
            if entry.dependencies.iter().all(ready) {
                done.push(entry);
            } else {
                waiting.push(entry);
            }
        }
        if waiting.is_empty() || waiting.len() == before {
            done.extend(waiting);
            return done;
        }
        entries = waiting;
    }
}

/// The order plugins are built in: what @nativescript/core needs, core, and then the rest.
fn build_order(entries: &[Entry]) -> Vec<&str> {
    let mut core = HashSet::new();
    let mut queue = vec!["@nativescript/core"];
    while let Some(name) = queue.pop() {
        if let Some(entry) = entries.iter().find(|e| e.name == name)
            && core.insert(entry.name.as_str())
        {
            queue.extend(entry.dependencies.iter().map(String::as_str));
        }
    }
    let names = || entries.iter().map(|e| e.name.as_str());
    names()
        .filter(|n| core.contains(n))
        .chain(names().filter(|n| !core.contains(n)))
        .collect()
}

fn slashed(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.is_empty() {
        true => ".".into(),
        false => text.replace('\\', "/"),
    }
}

struct Layout {
    mirrors: BTreeMap<String, PathBuf>,
    changed: Vec<String>,
}

impl Layout {
    fn in_platforms(&self) -> bool {
        !self.mirrors.is_empty()
    }

    fn package_dir<'a>(&'a self, dependency: &'a Dependency) -> &'a Path {
        self.mirrors.get(&dependency.name).unwrap_or(&dependency.dir)
    }

    fn native_dir(&self, dependency: &Dependency) -> PathBuf {
        self.package_dir(dependency).join("platforms/android")
    }
}

fn temp_plugins(job: &Job) -> PathBuf {
    job.project.platforms_dir.join("tempPlugin")
}

fn aar_for(job: &Job, dependency: &Dependency, name: Option<&String>) -> Aar {
    let native = dependency.platforms_dir("android");
    Aar {
        plugin: dependency.name.clone(),
        name: name.cloned(),
        output: native.clone(),
        sources: native,
        temp: temp_plugins(job),
        in_mirror: false,
        facts: Some(job.root.join(gradle::FACTS)),
        gradle_path: job.gradle_path.clone(),
        gradle_args: job.gradle_args.clone(),
        hosted_in: job.hosted.then(|| job.root.clone()),
    }
}

fn lay_out(
    job: &Job,
    native: &[&Dependency],
    names: &BTreeMap<String, String>,
) -> Result<Layout> {
    let root = job.root.join(MIRRORS);
    let mut layout = Layout {
        mirrors: BTreeMap::new(),
        changed: vec![],
    };
    match job.project.config.at("android.pluginBuildLocation") {
        None => {
            fsx::remove(&root)?;
            return Ok(layout);
        }
        Some(location) => match location.to_json().as_str() {
            Some("node_modules") => {
                fsx::remove(&root)?;
                return Ok(layout);
            }
            Some("platforms") => {}
            _ => {
                return Err(fail(format!(
                    "Invalid value {} for android.pluginBuildLocation in nativescript.config: use \"node_modules\" or \"platforms\".",
                    location.to_json()
                )));
            }
        },
    }
    let all: Vec<String> = native.iter().map(|d| d.name.clone()).collect();
    for (plugin, name) in aar::unique_names(&all)? {
        layout.mirrors.insert(plugin, root.join(name));
    }
    let mirrors: Vec<Mirror> = native
        .iter()
        .map(|dependency| Mirror {
            plugin: dependency.name.clone(),
            package: dependency.dir.clone(),
            dir: layout.mirrors[&dependency.name].clone(),
            excluded: match names.get(&dependency.name) {
                Some(name) => aar_for(job, dependency, Some(name)).stale_file_names(),
                None => vec![],
            },
        })
        .collect();
    layout.changed = mirrors::sync(&root, &mirrors)?;
    Ok(layout)
}

fn write_facts(
    ctx: &Ctx,
    job: &Job,
    layout: &Layout,
    entries: &[Entry],
    native: &[&Dependency],
    names: &BTreeMap<String, String>,
    dependencies_json: &str,
) -> Result<()> {
    let relative = |path: &Path| slashed(&fsx::relative(&job.root, path));
    let runtime = job.project.runtime("android");
    let mut runtime_facts = Map::from_iter([("name".to_string(), Value::from(runtime.name))]);
    if let Some(version) = runtime.version {
        runtime_facts.insert("version".into(), version.into());
    }
    let plugins: Vec<Value> = entries
        .iter()
        .filter_map(|entry| {
            let dependency = native.iter().find(|d| d.name == entry.name)?;
            let native_dir = layout.native_dir(dependency);
            let aar = names
                .get(&entry.name)
                .cloned()
                .unwrap_or_else(|| aar::short_name(&entry.name));
            Some(json!({
                "name": entry.name,
                "packageDir": relative(&dependency.dir),
                "nativeDir": relative(&native_dir),
                "aarName": aar,
                "aar": relative(&native_dir.join(format!("{aar}.aar"))),
                "dependencies": entry.dependencies,
                "options": {},
            }))
        })
        .collect();
    let facts = json!({
        "schemaVersion": 1,
        "minReaderSchemaVersion": 1,
        "cli": {"version": ctx.version()},
        "runtime": runtime_facts,
        "capabilities": [],
        "dependenciesJson": {"sha256": fsx::sha256(dependencies_json)},
        "project": {
            "root": relative(&job.project.dir),
            "appDir": relative(&job.project.app_dir()),
            "appResourcesDir": relative(&job.project.resources_dir()),
        },
        "plugins": plugins,
    });
    let path = job.root.join(gradle::FACTS);
    let text = fsx::to_json(&facts, "\t") + "\n";
    if std::fs::read_to_string(&path).ok().as_ref() != Some(&text) {
        fsx::write(&path, text)?;
    }
    Ok(())
}

fn warn_about_shipped_aars(aar: &Aar) {
    let files: Vec<String> = aar
        .shipped()
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| format!("platforms/android/{}", name.to_string_lossy()))
        .collect();
    let (what, them) = match files.len() {
        0 => return,
        1 => ("looks like an aar", "it"),
        _ => ("look like aars", "them"),
    };
    ui::warn(format!(
        "{} ships {}, which {what} the NativeScript CLI builds from the plugin's sources. The CLI replaces {them} with its own build. Plugin authors: leave {them} out of the published package (package.json \"files\" or .npmignore).",
        aar.plugin,
        files.join(" and ")
    ));
}

/// Builds the plugins whose native code changed, and tells Gradle about all of them.
pub fn prepare_plugins(ctx: &Ctx, job: &Job) -> Result<()> {
    let mut dependencies = one_per_name(plugins::production(&job.project)?);
    let with_sources: Vec<String> = dependencies
        .iter()
        .filter(|d| d.is_plugin() && aar::has_sources(&d.platforms_dir("android")))
        .map(|d| d.name.clone())
        .collect();
    let names = aar::unique_names(&with_sources)?;
    for dependency in dependencies.iter().filter(|d| names.contains_key(&d.name)) {
        warn_about_shipped_aars(&aar_for(job, dependency, names.get(&dependency.name)));
    }

    let native: Vec<&Dependency> = dependencies.iter().filter(|d| has_android_code(d)).collect();
    let layout = lay_out(job, &native, &names)?;
    let entries = sorted(
        native
            .iter()
            .map(|dependency| Entry {
                name: dependency.name.clone(),
                directory: fsx::relative(&job.root, layout.package_dir(dependency))
                    .to_string_lossy()
                    .into_owned(),
                dependencies: dependency
                    .dependencies
                    .iter()
                    .filter(|name| native.iter().any(|n| n.name == **name))
                    .cloned()
                    .collect(),
            })
            .collect(),
    );
    let listed: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({"name": e.name, "directory": e.directory, "dependencies": e.dependencies})
        })
        .collect();
    let text = fsx::to_json(&listed.into(), "    ");
    fsx::write(&job.root.join("dependencies.json"), &text)?;
    write_facts(ctx, job, &layout, &entries, &native, &names, &text)?;

    let order = build_order(&entries);
    let position = |d: &Dependency| order.iter().position(|name| *name == d.name);
    dependencies.sort_by_key(position);
    let native_names: HashSet<String> = entries.iter().map(|e| e.name.clone()).collect();
    for plugin in plugins::plugins_among(dependencies.clone(), &job.project, "android")? {
        let mut aar = aar_for(job, &plugin, names.get(&plugin.name));
        let is_native = native_names.contains(&plugin.name);
        if layout.in_platforms() && is_native {
            aar.output = layout.native_dir(&plugin);
            aar.in_mirror = true;
        }
        let listed = !layout.in_platforms() || is_native;
        let outdated = layout.changed.contains(&plugin.name)
            || (listed && names.contains_key(&plugin.name) && aar.is_outdated());
        crate::native::prepare::when_plugin_changed(job, &plugin, outdated, || {
            if !listed {
                return Ok(());
            }
            if aar.build(ctx, Some(&job.project))? {
                ui::info(format!("Built aar for {}", plugin.name));
            }
            if !layout.in_platforms() {
                aar::migrate_include_gradle(&aar.sources)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, dependencies: &[&str]) -> Entry {
        Entry {
            name: name.into(),
            directory: String::new(),
            dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
        }
    }

    #[test]
    fn plugins_come_after_what_they_depend_on() {
        let entries = sorted(vec![
            entry("a", &["b"]),
            entry("b", &["@nativescript/core"]),
            entry("z", &[]),
            entry("@nativescript/core", &["widgets"]),
            entry("widgets", &[]),
            entry("loop1", &["loop2"]),
            entry("loop2", &["loop1"]),
        ]);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["z", "widgets", "@nativescript/core", "b", "a", "loop1", "loop2"]
        );
        assert_eq!(
            build_order(&entries)[..3],
            ["widgets", "@nativescript/core", "z"]
        );
    }
}
