use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use super::pbx::{Item, Node, quote};
use super::pbxfile::Options;
use super::project::pbxproj;
use super::xcodeproj::{APP_EXTENSION, Group, Signing, Target, XcodeProject};
use crate::fsx;
use crate::native::Job;
use crate::plugins::Dependency;
use crate::ui;

pub fn folders(dir: &Path) -> Vec<String> {
    fsx::list(dir)
        .into_iter()
        .filter(|name| !name.starts_with('.') && dir.join(name).is_dir())
        .collect()
}

/// A build setting from JSON, where text may already carry its own quotes.
pub fn setting(value: &Value) -> Node {
    let text = |value: &Value| match value {
        Value::String(text) if text.starts_with('"') && text.len() > 1 => text.clone(),
        Value::String(text) => quote(text),
        other => other.to_string(),
    };
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| Item::text(text(item)))
            .collect::<Vec<_>>()
            .into(),
        value => text(value).into(),
    }
}

pub fn add_phases(project: &mut XcodeProject, target: &str) {
    for (kind, name) in [
        ("PBXSourcesBuildPhase", "Sources"),
        ("PBXResourcesBuildPhase", "Resources"),
        ("PBXFrameworksBuildPhase", "Frameworks"),
    ] {
        project.add_phase(kind, name, target, None);
    }
}

/// Applies `extension.json` or `watchapp.json` to a target.
pub fn configure(project: &mut XcodeProject, target: &Target, json: &Value) {
    for framework in json["frameworks"].as_array().into_iter().flatten() {
        let options = Options {
            target: Some(target.id.clone()),
            ..Default::default()
        };
        project.add_framework(framework.as_str().unwrap_or_default(), &options);
    }
    if let Some(icon) = json["assetcatalogCompilerAppiconName"].as_str().filter(|i| !i.is_empty()) {
        project.set_target_setting(
            Some(&target.id),
            "ASSETCATALOG_COMPILER_APPICON_NAME",
            &quote(icon),
        );
    }
    let mut apply = |settings: &Value, build: Option<&str>| {
        for (name, value) in settings.as_object().into_iter().flatten() {
            project.set_product_setting(&target.name, build, name, setting(value));
        }
    };
    apply(&json["targetBuildConfigurationProperties"], None);
    let named = &json["targetNamedBuildConfigurationProperties"];
    for (build, settings) in named.as_object().into_iter().flatten() {
        match build.as_str() {
            "debug" => apply(settings, Some("Debug")),
            "release" => apply(settings, Some("Release")),
            _ => ui::warn(format!(
                "Ignoring targetNamedBuildConfigurationProperties: {build}. Only 'release', 'debug' are allowed."
            )),
        }
    }
}

/// Signs new targets the way the app is signed.
pub fn sign_like_app(project: &mut XcodeProject, app: &str, targets: &[Target]) {
    let signing = project.signing(app);
    for target in targets {
        match &signing {
            Some(Signing::Automatic { team }) => {
                project.sign_automatically(&target.id, team.as_deref());
            }
            Some(Signing::Manual(configurations)) => {
                if let Some(first) = configurations.first() {
                    project.sign_manually(&target.id, first);
                }
            }
            None => {}
        }
    }
}

fn add_extensions(job: &Job, folder: &Path) -> Result<()> {
    if !folder.exists() {
        return Ok(());
    }
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let mut added = vec![];
    for name in folders(folder) {
        let path = folder.join(&name);
        let relative = fsx::relative(&job.root, &path);
        let target = project.add_target(&name, "app_extension", &relative, None, None)?;
        add_phases(&mut project, &target.id);
        let files: Vec<PathBuf> = fsx::list(&path)
            .into_iter()
            .filter(|file| !file.starts_with('.'))
            .map(|file| path.join(file))
            .collect();
        let group = Group {
            in_main: true,
            target: Some(&target.id),
            ..Default::default()
        };
        project.add_group(&files, &name, &path, group);
        project.add_header_search_path(&path, Some(&name));
        let id = quote(&format!("{}.{name}", job.project.id("ios")));
        project.set_product_setting(&name, None, "PRODUCT_BUNDLE_IDENTIFIER", id);
        let json = path.join("extension.json");
        if json.exists() {
            configure(&mut project, &target, &fsx::read_json(&json)?);
        }
        added.push(target);
    }
    sign_like_app(&mut project, &job.project.name, &added);
    project.save()
}

/// Replaces the app extension targets with those the app and its plugins have now.
pub fn sync_extensions(job: &Job, plugins: &[Dependency]) -> Result<()> {
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    project.remove_targets(APP_EXTENSION);
    project.save()?;
    let own = job.project.resources_dir().join(job.platform.title());
    add_extensions(job, &own.join("extensions"))?;
    for plugin in plugins {
        let folder = plugin.platforms_dir(job.platform.plugin_folder());
        add_extensions(job, &folder.join("extensions"))?;
    }
    Ok(())
}
