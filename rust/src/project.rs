use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::config::{self, ConfigEnv, Js};
use crate::errors::fail;
use crate::fsx;
use crate::packages::semver;
use crate::ui;

#[derive(Debug, Clone)]
pub struct Project {
    pub dir: PathBuf,
    pub name: String,
    pub config: Js,
    pub package: Value,
    pub platforms_dir: PathBuf,
    pub env: ConfigEnv,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Runtime {
    pub name: String,
    pub version: Option<String>,
}

pub fn sanitize_name(name: &str) -> String {
    name.chars().filter(char::is_ascii_alphanumeric).collect()
}

pub fn default_app_id(name: &str) -> String {
    let name = match sanitize_name(name) {
        name if name.is_empty() => "the".into(),
        name if name.chars().all(|c| c.is_ascii_digit()) => format!("the{name}"),
        name => name,
    };
    format!("org.nativescript.{name}")
}

pub fn find_dir(from: &Path) -> Option<PathBuf> {
    from.ancestors()
        .find(|dir| {
            std::fs::read_to_string(dir.join("package.json")).is_ok_and(|text| {
                text.contains("@nativescript/core") || text.contains("tns-core-modules")
            })
        })
        .map(Into::into)
}

impl Project {
    pub fn load(dir: &Path, config_name: Option<&str>, env: &ConfigEnv) -> Result<Self> {
        let path = dir.join("package.json");
        let text = fsx::read_text(&path)?;
        let package = fsx::parse_json(&text).map_err(|error| {
            fail(format!(
                "The project file {} is corrupted. \nConsider restoring an earlier version from your source control or backup.\nAdditional technical info: {error}",
                path.display()
            ))
        })?;
        let config = config::read(dir, config_name, env)?;
        let name = match config.str_at("projectName") {
            Some(name) => name.into(),
            None => sanitize_name(&dir.file_name().unwrap_or_default().to_string_lossy()),
        };
        let platforms_dir = fsx::resolve(dir, config.str_at("buildPath").unwrap_or("platforms"));
        Ok(Self {
            dir: dir.into(),
            name,
            config,
            package,
            platforms_dir,
            env: env.clone(),
        })
    }

    pub fn app_relative(&self) -> String {
        match self.config.str_at("appPath") {
            Some(path) => path.into(),
            None if self.dir.join("src").exists() => "src".into(),
            None => "app".into(),
        }
    }

    pub fn app_dir(&self) -> PathBuf {
        fsx::resolve(&self.dir, self.app_relative())
    }

    pub fn resources_relative(&self) -> &str {
        self.config
            .str_at("appResourcesPath")
            .unwrap_or("App_Resources")
    }

    pub fn resources_dir(&self) -> PathBuf {
        fsx::resolve(&self.dir, self.resources_relative())
    }

    pub fn build_relative(&self) -> &str {
        self.config.str_at("buildPath").unwrap_or("platforms")
    }

    pub fn id(&self, platform: &str) -> String {
        self.config
            .str_at(&format!("{platform}.id"))
            .or_else(|| self.config.str_at("id"))
            .unwrap_or_default()
            .into()
    }

    pub fn is_shared(&self) -> bool {
        self.config.at("shared").is_some_and(Js::truthy)
    }

    pub fn bundler(&self) -> &str {
        self.config.str_at("bundler").unwrap_or("webpack")
    }

    pub fn webpack_config(&self) -> PathBuf {
        let path = self.config.str_at("webpackConfigPath");
        fsx::resolve(&self.dir, path.unwrap_or("webpack.config.js"))
    }

    pub fn bundler_config(&self) -> PathBuf {
        if let Some(path) = self.config.str_at("bundlerConfigPath") {
            return fsx::resolve(&self.dir, path);
        }
        if self.bundler() != "vite" {
            return self.webpack_config();
        }
        ["js", "mjs", "ts", "cjs", "mts", "cts"]
            .iter()
            .map(|e| self.dir.join(format!("vite.config.{e}")))
            .find(|p| p.exists())
            .unwrap_or_else(|| self.dir.join("vite.config.ts"))
    }

    pub fn android_resources_migrated(&self) -> bool {
        self.resources_dir().join("Android/src/main").exists()
    }

    pub fn android_manifest(&self) -> PathBuf {
        let dir = self.resources_dir().join("Android");
        if self.android_resources_migrated() {
            dir.join("src/main/AndroidManifest.xml")
        } else {
            dir.join("AndroidManifest.xml")
        }
    }

    /// name → version, in package.json order.
    pub fn dependencies(&self, key: &str) -> Vec<(String, String)> {
        self.package[key]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, version)| (name.clone(), version.as_str().unwrap_or("").into()))
            .collect()
    }

    pub fn depends_on(&self, name: &str) -> bool {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|key| !self.package[key][name].is_null())
    }

    pub fn flavor(&self) -> &'static str {
        let any = |names: &[&str]| names.iter().any(|n| self.depends_on(n));
        if any(&["@angular/core", "nativescript-angular", "@nativescript/angular"]) {
            "Angular"
        } else if any(&["nativescript-vue"]) {
            "Vue.js"
        } else if any(&["react-nativescript"]) {
            "React"
        } else if any(&["svelte-native"]) {
            "Svelte"
        } else if any(&["typescript", "nativescript-dev-typescript"]) {
            "Pure TypeScript"
        } else {
            "Pure JavaScript"
        }
    }

    pub fn runtime(&self, platform: &str) -> Runtime {
        let legacy = if platform == "android" { "tns-android" } else { "tns-ios" };
        if let Some(version) = self.package["nativescript"][legacy]["version"].as_str() {
            return Runtime {
                name: legacy.into(),
                version: Some(version.into()),
            };
        }

        let default = format!("@nativescript/{platform}");
        let name = match platform {
            "visionos" => default,
            _ => self
                .config
                .str_at(&format!("{platform}.runtimePackageName"))
                .map_or(default, Into::into),
        };
        let legacy_applies = matches!(platform, "android" | "ios");
        let found = self
            .dependencies("devDependencies")
            .into_iter()
            .find(|(n, _)| *n == name || (legacy_applies && n == legacy));
        let Some((name, range)) = found else {
            return Runtime { name, version: None };
        };

        let coerced = semver::coerce(&range);
        let exact = coerced.as_ref().is_some_and(|c| c.to_string() == range);
        if exact && !range.contains("tgz") {
            return Runtime {
                name,
                version: Some(range),
            };
        }
        let installed = fsx::resolve_package(&name, &self.dir)
            .and_then(|dir| fsx::try_json(&dir.join("package.json")))
            .and_then(|json| json["version"].as_str().map(String::from));
        Runtime {
            name,
            version: installed.or_else(|| coerced.map(|c| c.to_string())),
        }
    }

    pub fn update_package(&mut self, edit: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
        let path = self.dir.join("package.json");
        let mut package = fsx::read_json(&path)?;
        if let Some(map) = package.as_object_mut() {
            edit(map);
        }
        fsx::write_json(&path, &package)?;
        self.package = package;
        Ok(())
    }

    /// The shape JavaScript hooks and bundler shims see as `projectData`.
    pub fn to_json(&self) -> Value {
        let resources = self.resources_dir();
        let ids: Map<String, Value> = config::PLATFORMS
            .iter()
            .map(|p| (p.to_string(), self.id(p).into()))
            .collect();
        json!({
            "projectDir": self.dir,
            "projectName": self.name,
            "platformsDir": self.platforms_dir,
            "projectFilePath": self.dir.join("package.json"),
            "projectIdentifiers": ids,
            "packageJsonData": self.package,
            "dependencies": self.package["dependencies"],
            "devDependencies": self.package["devDependencies"],
            "projectType": self.flavor(),
            "nsConfig": self.config.to_json(),
            "appDirectoryPath": self.app_dir(),
            "appResourcesDirectoryPath": resources,
            "androidManifestPath": self.android_manifest(),
            "gradleFilesDirectoryPath": resources.join("Android"),
            "appGradlePath": resources.join("Android/app.gradle"),
            "infoPlistPath": resources.join("iOS/Info.plist"),
            "buildXcconfigPath": resources.join("iOS/build.xcconfig"),
            "podfilePath": resources.join("iOS/Podfile"),
            "isShared": self.is_shared(),
            "webpackConfigPath": self.webpack_config(),
            "bundlerConfigPath": self.bundler_config(),
            "bundler": self.bundler(),
            "$appRelative": self.app_relative(),
            "$resourcesRelative": self.resources_relative(),
            "$buildRelative": self.build_relative(),
        })
    }

    pub fn warn_missing_id(&self) {
        if self.id("ios").is_empty() && self.id("android").is_empty() {
            ui::error("Unable to determine app id.");
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn sample(package: Value, config: &str) -> (tempfile::TempDir, Project) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("my-app");
        fsx::write_json(&dir.join("package.json"), &package).unwrap();
        fsx::write(&dir.join("nativescript.config.ts"), config).unwrap();
        let project = Project::load(&dir, None, &ConfigEnv::default()).unwrap();
        (root, project)
    }

    #[test]
    fn identifiers_and_paths_come_from_the_config() {
        let (_root, project) = sample(
            json!({"dependencies": {"@nativescript/core": "9.0.0"}}),
            "export default { id: 'a.b', ios: { id: 'a.b.ios' }, appPath: 'src', buildPath: 'out' }",
        );
        assert_eq!(project.name, "myapp");
        assert_eq!(project.id("ios"), "a.b.ios");
        assert_eq!(project.id("android"), "a.b");
        assert!(project.platforms_dir.ends_with("my-app/out"));
        assert!(project.app_dir().ends_with("my-app/src"));
        assert_eq!(find_dir(&project.app_dir()), Some(project.dir.clone()));
    }

    #[test]
    fn runtime_versions_prefer_what_is_installed() {
        let (_root, project) = sample(
            json!({"devDependencies": {
                "@nativescript/android": "8.8.6",
                "@nativescript/ios": "~8.8.0"
            }}),
            "export default { id: 'a.b' }",
        );
        assert_eq!(project.runtime("android").version.as_deref(), Some("8.8.6"));
        assert_eq!(project.runtime("ios").version.as_deref(), Some("8.8.0"));
        fsx::write_json(
            &project.dir.join("node_modules/@nativescript/ios/package.json"),
            &json!({"version": "8.8.3"}),
        )
        .unwrap();
        assert_eq!(project.runtime("ios").version.as_deref(), Some("8.8.3"));
        assert_eq!(project.runtime("visionos").version, None);
    }

    #[test]
    fn default_ids_are_valid() {
        assert_eq!(default_app_id("my-app"), "org.nativescript.myapp");
        assert_eq!(default_app_id("42"), "org.nativescript.the42");
        assert_eq!(default_app_id("--"), "org.nativescript.the");
    }
}
