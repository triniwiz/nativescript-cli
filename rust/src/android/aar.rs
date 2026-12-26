use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use include_dir::{Dir, include_dir};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::gradle::PluginBuild;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::{hashes, watch};
use crate::project::Project;
use crate::ui;

static TEMPLATE: Dir = include_dir!("$CARGO_MANIFEST_DIR/assets/gradle-plugin");
const SOURCE_SETS: [&str; 5] = ["res", "java", "assets", "jniLibs", "cpp"];
const DEFAULT_GRADLE: &str = "7.4.0";
const DEFAULT_GRADLE_PLUGIN: &str = "7.1.2";

pub fn short_name(plugin: &str) -> String {
    plugin.rsplit('/').next().unwrap_or(plugin).replace('-', "_")
}

fn scoped_name(plugin: &str) -> Option<String> {
    let (scope, _) = plugin.strip_prefix('@')?.split_once('/')?;
    let scope: String = scope
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let name = format!("{scope}_{}", short_name(plugin));
    Some(match name.starts_with(|c: char| c.is_ascii_digit()) {
        true => format!("_{name}"),
        false => name,
    })
}

/// Short names where they are unique, and names that carry the scope where they are not.
pub fn unique_names(plugins: &[String]) -> Result<BTreeMap<String, String>> {
    let mut sorted = plugins.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    for plugin in &sorted {
        let short = short_name(plugin);
        let shared = sorted.iter().filter(|p| short_name(p) == short).count() > 1;
        let name = match shared {
            true => scoped_name(plugin).unwrap_or(short),
            false => short,
        };
        if let Some((owner, _)) = names.iter().find(|(_, taken)| **taken == name) {
            return Err(fail(format!(
                "The plugins \"{owner}\" and \"{plugin}\" both need the Android aar name \"{name}\". Remove one of them from the project."
            )));
        }
        names.insert(plugin.clone(), name);
    }
    Ok(names)
}

fn source_sets(native: &Path) -> Vec<PathBuf> {
    fsx::list(native)
        .into_iter()
        .filter(|name| SOURCE_SETS.contains(&name.as_str()))
        .map(|name| native.join(name))
        .filter(|path| path.is_dir())
        .collect()
}

pub fn has_sources(native: &Path) -> bool {
    native.join("AndroidManifest.xml").exists() || !source_sets(native).is_empty()
}

struct Stale {
    aar: PathBuf,
    built_as: Option<PathBuf>,
}

/// One plugin whose Android sources have to become an aar.
#[derive(Debug, Clone)]
pub struct Aar {
    pub plugin: String,
    pub name: Option<String>,
    pub sources: PathBuf,
    pub output: PathBuf,
    pub temp: PathBuf,
    pub in_mirror: bool,
    pub facts: Option<PathBuf>,
    pub gradle_path: Option<String>,
    pub gradle_args: Option<String>,
    pub hosted_in: Option<PathBuf>,
}

fn same_content(a: &Path, b: &Path) -> bool {
    matches!((std::fs::read(a), std::fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

/// `scope { … }`, up to its closing brace.
fn scope<'a>(name: &str, source: &'a str) -> &'a str {
    let Some(start) = source.find(name) else {
        return "";
    };
    let mut depth = 0;
    for (i, c) in source[start..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[start..=start + i];
                }
            }
            _ => {}
        }
    }
    &source[start..]
}

fn package_of(manifest: &str) -> Option<String> {
    let root = Regex::new(r"(?s)<manifest\b[^>]*>").unwrap().find(manifest)?;
    let package = Regex::new(r#"(?s)\spackage\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap();
    let found = package.captures(root.as_str())?;
    let name = found.get(1).or(found.get(2))?.as_str();
    (!name.is_empty()).then(|| name.into())
}

fn with_package(manifest: &str, name: &str) -> String {
    match package_of(manifest) {
        Some(_) => manifest.into(),
        None => manifest.replacen("<manifest", &format!("<manifest package=\"{name}\""), 1),
    }
}

struct GradleVersions {
    gradle: Option<String>,
    plugin: Option<String>,
}

impl GradleVersions {
    fn from(package: &Value) -> Option<Self> {
        let text = |v: &Value| v.as_str().map(String::from);
        if package["version_info"].is_object() {
            let info = &package["version_info"];
            return Some(Self {
                gradle: text(&info["gradle"]),
                plugin: text(&info["gradleAndroid"]),
            });
        }
        package["gradle"].is_object().then(|| Self {
            gradle: text(&package["gradle"]["version"]),
            plugin: text(&package["gradle"]["android"]),
        })
    }

    /// The versions the Android runtime builds with.
    fn find(ctx: &Ctx, project: Option<&Project>) -> Option<Self> {
        let name = project
            .and_then(|p| p.config.str_at("android.runtimePackageName"))
            .unwrap_or("@nativescript/android");
        let installed = project
            .and_then(|p| fsx::resolve_package(name, &p.dir))
            .and_then(|dir| fsx::try_json(&dir.join("package.json")));
        if let Some(versions) = installed.as_ref().and_then(Self::from) {
            return Some(versions);
        }
        let manager = ctx.packages();
        let version = project
            .and_then(|p| p.runtime("android").version)
            .or_else(|| manager.latest_version(name).ok())?;
        let package = format!("{name}@{version}");
        ["version_info", "gradle"].into_iter().find_map(|field| {
            let info = manager.view(&package, field).ok()?;
            Self::from(&json!({ field: info }))
        })
    }
}

impl Aar {
    fn aar_name(&self) -> String {
        self.name.clone().unwrap_or_else(|| short_name(&self.plugin))
    }

    fn target(&self) -> PathBuf {
        self.output.join(format!("{}.aar", self.aar_name()))
    }

    fn work_dir(&self) -> PathBuf {
        self.temp.join(self.aar_name())
    }

    /// The aar an earlier build of this plugin wrote under `name`.
    fn previous_output(&self, name: &str) -> Option<PathBuf> {
        let dir = self.temp.join(name);
        let aar = dir.join(format!("build/outputs/aar/{name}-release.aar"));
        let owner = Regex::new(r#"project\.ext\.PLUGIN_NAME\s*=\s*"([^"]*)""#).unwrap();
        let source = std::fs::read_to_string(dir.join("build.gradle")).ok()?;
        (aar.exists() && owner.captures(&source)?[1] == self.plugin).then_some(aar)
    }

    fn candidates(&self) -> Vec<String> {
        std::iter::once(short_name(&self.plugin))
            .chain(scoped_name(&self.plugin))
            .collect()
    }

    /// Aars of this plugin from before its aar got the name it has now.
    fn stale_in(&self, dir: &Path) -> Vec<Stale> {
        let (current, short) = (self.aar_name(), short_name(&self.plugin));
        self.candidates()
            .into_iter()
            .filter(|name| *name != current)
            .filter_map(|name| {
                let aar = dir.join(format!("{name}.aar"));
                let built_as = self.previous_output(&name);
                let ours = name == short || built_as.is_some();
                (aar.exists() && ours).then(|| Stale {
                    aar,
                    built_as: built_as.filter(|_| name != short),
                })
            })
            .collect()
    }

    pub fn stale_file_names(&self) -> Vec<String> {
        self.stale_in(&self.output)
            .iter()
            .filter_map(|s| Some(s.aar.file_name()?.to_string_lossy().into_owned()))
            .collect()
    }

    /// Aars in the published package that look like output of this CLI.
    pub fn shipped(&self) -> Vec<PathBuf> {
        let (current, short) = (self.aar_name(), short_name(&self.plugin));
        let mut names = vec![current.clone()];
        names.extend(self.candidates().into_iter().filter(|n| *n != current));
        names
            .into_iter()
            .filter_map(|name| {
                let aar = self.sources.join(format!("{name}.aar"));
                if !aar.exists() {
                    return None;
                }
                let known = match self.previous_output(&name) {
                    Some(previous) => same_content(&aar, &previous),
                    None => name != current && name != short,
                };
                (!known).then_some(aar)
            })
            .collect()
    }

    fn record(&self) -> Option<(PathBuf, Map<String, Value>)> {
        let content = fsx::try_json(&self.work_dir().join("plugin-data.json"))?;
        let map = content.as_object()?;
        match (map.get("aarOutputDir"), map.get("files")) {
            (Some(Value::String(dir)), Some(Value::Object(files))) => {
                Some((dir.into(), files.clone()))
            }
            _ => Some((self.sources.clone(), map.clone())),
        }
    }

    pub fn is_outdated(&self) -> bool {
        has_sources(&self.sources)
            && (!self.target().exists()
                || !self.stale_in(&self.output).is_empty()
                || self.record().is_none_or(|(output, _)| output != self.output))
    }

    fn needs_build(&self, files: &Map<String, Value>) -> bool {
        has_sources(&self.sources)
            && !(self.work_dir().exists()
                && self.target().exists()
                && self
                    .record()
                    .is_some_and(|(output, known)| output == self.output && known == *files))
    }

    fn write_project(&self, ctx: &Ctx, project: Option<&Project>) -> Result<()> {
        let (dir, name) = (self.work_dir(), self.aar_name());
        fsx::remove(&dir)?;
        let main = dir.join("src/main");
        fsx::ensure_dir(&main)?;
        let namespace = format!("org.nativescript.{name}");
        let manifest = match self.sources.join("AndroidManifest.xml") {
            path if path.exists() => with_package(&fsx::read_text(&path)?, &namespace),
            _ => format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"{namespace}\"/>"
            ),
        };
        fsx::write(&main.join("AndroidManifest.xml"), &manifest)?;
        for source in source_sets(&self.sources) {
            fsx::copy(&source, &main.join(source.file_name().unwrap_or_default()))?;
        }

        TEMPLATE.extract(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let wrapper = dir.join("gradlew");
            std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o755))?;
        }
        let versions = GradleVersions::find(ctx, project);
        let (gradle, plugin) = versions.map_or((None, None), |v| (v.gradle, v.plugin));
        let gradle = gradle.unwrap_or_else(|| DEFAULT_GRADLE.into());
        let plugin = plugin.unwrap_or_else(|| DEFAULT_GRADLE_PLUGIN.into());
        let namespace = package_of(&manifest).unwrap_or(namespace);
        for (file, extra) in [
            ("build.gradle", self.compile_scopes()),
            ("settings.gradle", String::new()),
            ("gradle/wrapper/gradle-wrapper.properties", String::new()),
        ] {
            let path = dir.join(file);
            let text = (fsx::read_text(&path)? + &extra)
                .replace("{{runtimeGradleVersion}}", &gradle)
                .replace("{{runtimeAndroidPluginVersion}}", &plugin)
                .replace("{{pluginName}}", &self.plugin)
                .replace("{{pluginNamespace}}", &namespace);
            fsx::write(&path, text)?;
        }
        Ok(())
    }

    /// The repositories and dependencies of the plugin's include.gradle.
    fn compile_scopes(&self) -> String {
        let Ok(include) = std::fs::read_to_string(self.sources.join("include.gradle")) else {
            return String::new();
        };
        if !include.contains("dependencies") {
            return String::new();
        }
        let scopes: Vec<&str> = ["repositories", "dependencies"]
            .into_iter()
            .map(|name| scope(name, &include))
            .filter(|scope| !scope.is_empty())
            .collect();
        format!("\n{}", scopes.join("\n"))
    }

    fn assemble(&self, ctx: &Ctx, project: Option<&Project>) -> Result<()> {
        let dir = self.work_dir();
        let build = PluginBuild {
            plugin: &self.plugin,
            dir: &dir,
            project,
            facts: self.facts.as_deref(),
            gradle_path: self.gradle_path.as_deref(),
            gradle_args: self.gradle_args.as_deref(),
            hosted_in: self.hosted_in.as_deref(),
        };
        let settings = json!({
            "pluginBuildSettings": {
                "gradlePath": self.gradle_path,
                "gradleArgs": self.gradle_args,
                "pluginDir": dir,
                "pluginName": self.plugin,
                "projectDir": project.map(|p| &p.dir),
            },
        });
        let hooks_dir = project.map_or_else(|| ctx.base_dir(), |p| p.dir.clone());
        ctx.hooked("buildAndroidPlugin", Some(&hooks_dir), settings, || build.run())
    }

    /// Returns whether there was anything to build.
    pub fn build(&self, ctx: &Ctx, project: Option<&Project>) -> Result<bool> {
        if self.plugin.is_empty() {
            ui::info("No plugin name provided, defaulting to 'myPlugin'.");
        }
        let renames = self.name.is_some() && has_sources(&self.sources);
        let stale_in = |dir| if renames { self.stale_in(dir) } else { vec![] };
        let stale = stale_in(&self.output);
        let mut excluded: Vec<PathBuf> =
            stale_in(&self.sources).into_iter().map(|s| s.aar).collect();
        excluded.push(self.sources.join(format!("{}.aar", self.aar_name())));
        let sources = || {
            let mut files = fsx::files(&self.sources);
            files.retain(|f| !excluded.contains(f));
            hashes(&files)
        };
        let files = sources();
        for Stale { aar, built_as } in stale.iter().filter(|_| !self.in_mirror) {
            if let Some(previous) = built_as.as_ref().filter(|p| !same_content(aar, p)) {
                return Err(fail(format!(
                    "{} has a name the CLI built {}'s aar under before, but differs from that build's output at {}. If it is an old build it would add duplicate classes to the app. Delete it or run `ns clean`.",
                    aar.display(),
                    self.plugin,
                    previous.display()
                )));
            }
        }
        let needed = self.needs_build(&files);
        if needed {
            self.write_project(ctx, project)?;
            self.assemble(ctx, project)?;
            let name = self.aar_name();
            let built = self
                .work_dir()
                .join(format!("build/outputs/aar/{name}-release.aar"));
            if !built.exists() {
                return Err(fail(format!("No built aar found at {}", built.display())));
            }
            fsx::copy(&built, &self.target())?;
            watch::wrote(&self.target());
            fsx::write_json(
                &self.work_dir().join("plugin-data.json"),
                &json!({"aarOutputDir": self.output, "files": files}),
            )?;
        }
        for Stale { aar, .. } in stale {
            fsx::remove(&aar)?;
            watch::wrote(&aar);
        }
        Ok(needed)
    }
}

/// Drops the productFlavors that current Gradle plugins reject from include.gradle.
pub fn migrate_include_gradle(native: &Path) -> Result<bool> {
    let path = native.join("include.gradle");
    let Ok(source) = std::fs::read_to_string(&path) else {
        return Ok(false);
    };
    let flavors = scope("productFlavors", &source);
    if flavors.is_empty() {
        return Ok(false);
    }
    fsx::write(&path, source.replacen(flavors, "", 1))?;
    watch::wrote(&path);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clashing_names_get_their_scope() {
        let all = ["@a/geo-loc", "@b-c/geo-loc", "other", "@1x/z"].map(String::from);
        let names = unique_names(&all).unwrap();
        assert_eq!(names["@a/geo-loc"], "a_geo_loc");
        assert_eq!(names["@b-c/geo-loc"], "b_c_geo_loc");
        assert_eq!(names["other"], "other");
        assert_eq!(names["@1x/z"], "z");
        assert!(unique_names(&["a-b".into(), "a_b".into()]).is_err());
    }

    #[test]
    fn only_the_wanted_scopes_are_taken_from_include_gradle() {
        let source = "android { productFlavors { a { } } }\ndependencies { x { y } }\nend";
        assert_eq!(scope("dependencies", source), "dependencies { x { y } }");
        let dir = tempfile::tempdir().unwrap();
        fsx::write(&dir.path().join("include.gradle"), source).unwrap();
        assert!(migrate_include_gradle(dir.path()).unwrap());
        assert!(!migrate_include_gradle(dir.path()).unwrap());
        assert_eq!(
            fsx::read_text(&dir.path().join("include.gradle")).unwrap(),
            "android {  }\ndependencies { x { y } }\nend"
        );
    }

    #[test]
    fn manifests_always_name_a_package() {
        assert_eq!(package_of("<manifest package='a.b'>").as_deref(), Some("a.b"));
        assert_eq!(
            with_package("<manifest xmlns:x=\"y\"/>", "o.n"),
            "<manifest package=\"o.n\" xmlns:x=\"y\"/>"
        );
        let own = "<manifest\n package=\"a.b\"/>";
        assert_eq!(with_package(own, "o.n"), own);
    }
}
