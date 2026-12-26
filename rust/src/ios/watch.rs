use std::path::{Path, PathBuf};

use anyhow::Result;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde_json::{Map, Value};

use super::pbx::{Item, Node, quote};
use super::pbxfile::{Options, extension};
use super::project::pbxproj;
use super::spm::{self, Package};
use super::targets::{self, folders, setting};
use super::xcodeproj::{Group, Target, WATCH_APP, WATCH_EXTENSION, XcodeProject};
use crate::fsx;
use crate::native::Job;
use crate::ui;

const SOURCES: [&str; 9] = ["swift", "m", "mm", "c", "cpp", "cc", "cxx", "h", "hpp"];
const RESOURCES: [&str; 25] = [
    "png", "jpg", "jpeg", "gif", "svg", "pdf", "ttf", "otf", "woff", "woff2", "xcassets",
    "storyboard", "xib", "strings", "stringsdict", "json", "xml", "plist", "m4a", "mp3", "wav",
    "caf", "mp4", "mov", "bundle",
];
const IGNORED: [&str; 3] = ["watchapp.json", "extension.json", "node_modules"];

struct Exclude(GlobSet);

impl Exclude {
    fn new(patterns: &[String]) -> Self {
        let mut set = GlobSetBuilder::new();
        for pattern in patterns {
            if let Ok(glob) = GlobBuilder::new(pattern).literal_separator(true).build() {
                set.add(glob);
            }
        }
        Self(set.build().unwrap_or_default())
    }
}

/// One watch target being filled with sources and resources.
struct Builder<'a> {
    job: &'a Job,
    project: XcodeProject,
}

fn texts(json: &Value, key: &str) -> Vec<String> {
    json[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

fn is_bundle(name: &str) -> bool {
    matches!(extension(name), "xcassets" | "bundle")
}

fn known(name: &str, extensions: &[&str]) -> bool {
    extensions.contains(&extension(name).to_lowercase().as_str())
}

impl Builder<'_> {
    fn relative(&self, path: &Path) -> String {
        fsx::relative(&self.job.root, path).to_string_lossy().into_owned()
    }

    fn excluded(&self, path: &Path, exclude: &Exclude) -> bool {
        let relative = self.relative(path);
        let excluded = exclude.0.is_match(&relative);
        if excluded {
            ui::trace(format!("Excluding {relative}"));
        }
        excluded
    }

    fn files(&self, dir: &Path, exclude: &Exclude) -> Vec<PathBuf> {
        let mut found = vec![];
        for name in fsx::list(dir).into_iter().filter(|n| !n.starts_with('.')) {
            let path = dir.join(name);
            if self.excluded(&path, exclude) {
                continue;
            }
            match path.is_dir() {
                true => found.extend(self.files(&path, exclude)),
                false => found.push(path),
            }
        }
        found
    }

    fn add_sources(&mut self, from: &Path, target: &str, group: &str, exclude: &Exclude) {
        for file in self.files(from, exclude) {
            if known(&file.to_string_lossy(), &SOURCES) {
                self.project.add_source(&self.relative(&file), Some(target), group);
            }
        }
    }

    /// Adds a folder's resources; `all` takes files of every kind.
    fn add_resources(&mut self, from: &Path, target: &str, group: &str, exclude: &Exclude, all: bool) {
        for name in fsx::list(from) {
            if name.starts_with('.') || (!all && IGNORED.contains(&name.as_str())) {
                continue;
            }
            let path = from.join(&name);
            if self.excluded(&path, exclude) {
                continue;
            }
            if path.is_dir() && !is_bundle(&name) {
                self.add_resources(&path, target, group, exclude, all);
            } else if all || known(&name, &RESOURCES) {
                self.project.add_resource(&self.relative(&path), Some(target), group);
            }
        }
    }

    fn add_custom(&mut self, base: &Path, given: &str, target: &str, group: &str, exclude: &Exclude, source: bool) {
        let path = fsx::resolve(base, given);
        if !path.exists() {
            ui::warn(match source {
                true => format!("Custom source file/folder not found, skipping: {given}"),
                false => format!("Custom resource not found, skipping: {given}"),
            });
            return;
        }
        if self.excluded(&path, exclude) {
            return;
        }
        let relative = self.relative(&path);
        match (path.is_dir(), source) {
            (true, true) => self.add_sources(&path, target, group, exclude),
            (true, false) if !is_bundle(given) => {
                self.add_resources(&path, target, group, exclude, true);
            }
            (_, true) => self.project.add_source(&relative, Some(target), group),
            (_, false) => self.project.add_resource(&relative, Some(target), group),
        }
    }

    fn add_target(&mut self, folder: &Path, kind: &str, parent: Option<&str>, product: Option<&str>) -> Result<Target> {
        let name = folder.file_name().unwrap_or_default().to_string_lossy();
        let relative = fsx::relative(&self.job.root, folder);
        let target = self.project.add_target(&name, kind, &relative, parent, product)?;
        self.add_phases(&target.id);
        self.project.add_header_search_path(folder, Some(&name));
        Ok(target)
    }

    fn add_phases(&mut self, target: &str) {
        targets::add_phases(&mut self.project, target);
        self.project
            .add_phase("PBXCopyFilesBuildPhase", "Embed Frameworks", target, Some((10, "")));
    }

    fn set(&mut self, target: &str, name: &str, value: impl Into<Node>) {
        self.project.set_product_setting(target, None, name, value);
    }

    fn configure(&mut self, target: &Target, id: &str, folder: &Path, config: &Value, config_file: &Path, alone: bool) -> Result<()> {
        let name = &target.name;
        let parent = id.rsplit_once('.').map_or("", |(parent, _)| parent);
        for (key, value) in [
            ("PRODUCT_BUNDLE_IDENTIFIER", id),
            ("SDKROOT", "watchos"),
            ("TARGETED_DEVICE_FAMILY", "4"),
            ("WATCHOS_DEPLOYMENT_TARGET", "5.2"),
            ("WK_APP_BUNDLE_IDENTIFIER", parent),
        ] {
            self.set(name, key, quote(value));
        }
        if alone {
            self.set(name, "PRODUCT_BINARY_SOURCE_PATH", "\"\"");
            self.set(name, "PRODUCT_TYPE_HAS_STUB_BINARY", "NO");
        }
        let (resources, sources) = (format!("{name}Resources"), format!("{name}Src"));
        for group in [&resources, &sources] {
            let options = Group {
                in_main: true,
                target: Some(&target.id),
                ..Default::default()
            };
            let path = self.project.path.clone();
            self.project.add_group(&[], group, &path, options);
        }
        let mut base = folder.to_path_buf();
        if let Some(dir) = config["basedir"].as_str() {
            let dir = fsx::resolve(folder, dir);
            match dir.exists() {
                true => base = dir,
                false => ui::warn(format!(
                    "Basedir not found, using config directory: {}",
                    dir.display()
                )),
            }
        }
        let mut no_resources = texts(config, "resourcesExclude");
        let no_sources = Exclude::new(&texts(config, "srcExclude"));
        if let Some(plist) = config["infoPlistPath"].as_str() {
            let plist = fsx::resolve(&base, plist);
            if plist.exists() {
                self.set(name, "INFOPLIST_FILE", quote(&plist.to_string_lossy()));
                no_resources.push(self.relative(&plist));
            } else {
                ui::warn(format!("Custom Info.plist not found at: {}", plist.display()));
            }
        }
        if let Some(privacy) = config["xcprivacyPath"].as_str() {
            let privacy = fsx::resolve(&base, privacy);
            if privacy.exists() {
                let relative = self.relative(&privacy);
                self.project.add_resource(&relative, Some(&target.id), &resources);
                no_resources.push(relative);
            } else {
                ui::warn(format!(
                    "Custom xcprivacy file not found at: {}",
                    privacy.display()
                ));
            }
        }
        let no_resources = Exclude::new(&no_resources);
        if config_file.exists() {
            targets::configure(&mut self.project, target, config);
        }
        if config["importSourcesFromMainFolder"] != false {
            self.add_sources(folder, &target.id, &sources, &no_sources);
        }
        if config["importResourcesFromMainFolder"] != false {
            self.add_resources(folder, &target.id, &resources, &no_resources, false);
        }
        for path in texts(config, "resources") {
            self.add_custom(&base, &path, &target.id, &resources, &no_resources, false);
        }
        for path in texts(config, "src") {
            self.add_custom(&base, &path, &target.id, &sources, &no_sources, true);
        }
        self.link_packages(&config["SPMPackages"], &base, std::slice::from_ref(name));
        for module in config["modules"].as_array().into_iter().flatten() {
            self.add_module(module, config, target, &base, &no_sources, &no_resources)?;
        }
        Ok(())
    }

    fn link_packages(&mut self, packages: &Value, base: &Path, targets: &[String]) {
        let packages = Package::parse_all(packages, base);
        let wanted: Vec<(String, &Package)> = packages
            .iter()
            .flat_map(|package| targets.iter().map(move |t| (t.clone(), package)))
            .collect();
        spm::add(&mut self.project, &self.job.root, &wanted);
    }

    fn add_module(
        &mut self,
        module: &Value,
        config: &Value,
        target: &Target,
        base: &Path,
        no_sources: &Exclude,
        no_resources: &Exclude,
    ) -> Result<()> {
        let path = module["path"].as_str().map(|path| fsx::resolve(base, path));
        let Some(path) = path.filter(|p| p.exists()) else {
            ui::warn(format!(
                "Module path not found, skipping module: {}",
                module["path"].as_str().unwrap_or("null")
            ));
            return Ok(());
        };
        if path.extension().is_some_and(|e| e == "framework" || e == "xcframework") {
            let relative = self.relative(&path);
            let options = Options {
                target: Some(target.id.clone()),
                custom_framework: true,
                embed: module["embed"] != false,
                ..Default::default()
            };
            self.project.add_framework(&relative, &options);
            let dir = relative.rsplit_once('/').map_or(".", |(dir, _)| dir);
            let paths = vec![Item::text("\"$(inherited)\""), Item::text(quote(dir))];
            self.set(&target.name, "FRAMEWORK_SEARCH_PATHS", paths);
        } else if path.is_dir() {
            self.add_source_module(module, config, target, &path, base, no_sources, no_resources)?;
        } else {
            ui::warn(format!("Unknown module type for: {}", path.display()));
        }
        for header in texts(module, "headerSearchPaths") {
            let path = fsx::resolve(base, header);
            self.project.add_header_search_path(&path, Some(&target.name));
        }
        let mut flags = match self.project.product_setting(&target.name, "OTHER_LDFLAGS") {
            Some(node) => node.texts(),
            None => vec!["\"$(inherited)\"".into()],
        };
        let count = flags.len();
        for flag in texts(module, "linkerFlags").iter().map(|f| quote(f)) {
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
        if flags.len() > count {
            let flags: Vec<Item> = flags.into_iter().map(Item::text).collect();
            self.set(&target.name, "OTHER_LDFLAGS", flags);
        }
        Ok(())
    }

    /// Builds a folder of sources as a target of its own that `parent` links.
    #[allow(clippy::too_many_arguments)]
    fn add_source_module(
        &mut self,
        module: &Value,
        config: &Value,
        parent: &Target,
        path: &Path,
        base: &Path,
        no_sources: &Exclude,
        no_resources: &Exclude,
    ) -> Result<()> {
        let folder = path.file_name().unwrap_or_default().to_string_lossy();
        let name = module["name"].as_str().unwrap_or(&folder).to_string();
        let kind = module["targetType"].as_str().unwrap_or("framework");
        let relative = fsx::relative(&self.job.root, path);
        let target = self.project.add_target(&name, kind, &relative, Some(&parent.id), None)?;
        self.project.add_framework(
            &format!("{name}.framework"),
            &Options {
                target: Some(parent.id.clone()),
                basename: Some(name.clone()),
                explicit_type: Some("wrapper.framework"),
                custom_framework: true,
                no_link: module["link"] == false,
                embed: module["embed"] == true,
                sign: module["sign"] == true,
                weak: module["weak"] == true,
            },
        );
        self.add_phases(&target.id);
        let files = self.files(path, no_sources);
        if !files.is_empty() {
            let options = Group {
                in_main: true,
                target: Some(&target.id),
                ..Default::default()
            };
            self.project.add_group(&files, &name, path, options);
        }
        for framework in module["frameworks"].as_array().into_iter().flatten() {
            let path = framework.as_str().or(framework["path"].as_str());
            self.project.add_framework(
                path.unwrap_or_default(),
                &Options {
                    target: Some(target.id.clone()),
                    custom_framework: framework["customFramework"] == true,
                    embed: framework["embed"] == true,
                    sign: framework["sign"] == true,
                    weak: framework["weak"] == true,
                    ..Default::default()
                },
            );
        }
        let sources = format!("{name}Src");
        for path in texts(module, "src") {
            self.add_custom(base, &path, &target.id, &sources, no_sources, true);
        }
        let resources = format!("{}Resources", parent.name);
        for path in texts(module, "resources") {
            self.add_custom(base, &path, &target.id, &resources, no_resources, false);
        }
        for dependency in texts(module, "dependencies") {
            if let Some(on) = self.project.target(&dependency) {
                self.project.add_dependency(&target.id, &on.id);
            }
        }
        let shared = config["SPMPackages"].as_array().cloned().unwrap_or_default();
        let packages: Vec<Value> = module["SPMPackages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|package| match package.as_str() {
                Some(name) => shared.iter().find(|p| p["name"] == name).cloned(),
                None => Some(package.clone()),
            })
            .collect();
        self.link_packages(&packages.into(), base, std::slice::from_ref(&name));
        let mut settings = Map::new();
        for source in [
            &config["sharedModulesBuildConfigurationProperties"],
            &module["buildConfigurationProperties"],
        ] {
            settings.extend(source.as_object().cloned().unwrap_or_default());
        }
        for (key, value) in settings {
            self.set(&name, &key, setting(&value));
        }
        Ok(())
    }
}

/// The only folder in a watch folder, with the settings it carries.
fn described(folder: &Path, file: &str) -> Result<Option<(PathBuf, PathBuf, Value)>> {
    let Some(name) = folders(folder).into_iter().next() else {
        return Ok(None);
    };
    let folder = folder.join(name);
    let file = folder.join(file);
    let config = match file.exists() {
        true => fsx::read_json(&file)?,
        false => Value::Null,
    };
    Ok(Some((folder, file, config)))
}

pub fn exists(job: &Job) -> bool {
    job.project
        .resources_dir()
        .join(job.platform.title())
        .join("watchapp")
        .exists()
}

/// Rebuilds the watch app's targets from App_Resources.
pub fn sync(job: &Job) -> Result<()> {
    let own = job.project.resources_dir().join(job.platform.title());
    let Some((folder, file, config)) = described(&own.join("watchapp"), "watchapp.json")? else {
        return Ok(());
    };
    let extension = described(&own.join("watchextension"), "extension.json")?;
    let mut builder = Builder {
        job,
        project: XcodeProject::open(&pbxproj(job)?)?,
    };
    builder.project.remove_targets(WATCH_APP);
    let app = builder.project.first_target();
    let kind = config["targetType"].as_str().unwrap_or("watch_app");
    let watch = builder.add_target(&folder, kind, app.as_deref(), Some("watch_app"))?;
    let id = format!("{}.watchkitapp", job.project.id("ios"));
    builder.configure(&watch, &id, &folder, &config, &file, extension.is_none())?;
    let mut added = vec![watch];
    if let Some((folder, file, config)) = extension {
        builder.project.remove_targets(WATCH_EXTENSION);
        let kind = config["targetType"].as_str().unwrap_or("watch_extension");
        let target = builder.add_target(&folder, kind, Some(&added[0].id), None)?;
        let id = format!("{id}.watchkitextension");
        builder.configure(&target, &id, &folder, &config, &file, false)?;
        added.push(target);
    }
    let names: Vec<String> = added.iter().map(|t| t.name.clone()).collect();
    let key = format!("{}.watchApp.SPMPackages", job.platform.name());
    if let Some(packages) = job.project.config.at(&key) {
        builder.link_packages(&packages.to_json(), &job.project.dir, &names);
    }
    targets::sign_like_app(&mut builder.project, &job.project.name, &added);
    builder.project.save()?;
    ui::warn("The support for Apple Watch App is currently in Beta. For more information about the current development state and any known issues, please check the relevant GitHub issue: https://github.com/NativeScript/nativescript-cli/issues/4589");
    Ok(())
}
