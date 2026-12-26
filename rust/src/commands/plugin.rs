use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Value, json};

use crate::android::aar::{Aar, migrate_include_gradle};
use crate::ctx::Ctx;
use crate::errors::{fail, fail_with_help};
use crate::fsx;
use crate::net;
use crate::packages;
use crate::plugins;
use crate::proc::run as exec;
use crate::ui::{self, Status};

const SEED: &str = "https://github.com/NativeScript/nativescript-plugin-seed/archive/master.tar.gz";

fn named(ctx: &Ctx) -> Result<String> {
    match ctx.arg(0) {
        Some(name) if !name.is_empty() => Ok(name.to_lowercase()),
        _ => Err(fail_with_help("You must specify plugin name.")),
    }
}

fn installed_names(ctx: &Ctx) -> Result<Vec<String>> {
    let plugins = plugins::installed(ctx, &ctx.project()?)?;
    Ok(plugins.into_iter().map(|p| p.name).collect())
}

fn has(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n.to_lowercase() == name)
}

pub fn can_add(ctx: &Ctx) -> Result<bool> {
    let name = named(ctx)?;
    if has(&installed_names(ctx)?, &name) {
        return Err(fail(format!("Plugin \"{name}\" is already installed.")));
    }
    Ok(true)
}

fn must_be_installed(names: &[String], name: &str) -> Result<bool> {
    if has(names, name) {
        return Ok(true);
    }
    Err(fail(format!("Plugin \"{name}\" is not installed.")))
}

pub fn can_remove(ctx: &Ctx) -> Result<bool> {
    let name = named(ctx)?;
    let names = match installed_names(ctx) {
        Ok(names) => names,
        Err(_) => ctx
            .project()?
            .dependencies("dependencies")
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
    };
    must_be_installed(&names, &name)
}

pub fn can_update(ctx: &Ctx) -> Result<bool> {
    match ctx.arg(0) {
        Some(name) => must_be_installed(&installed_names(ctx)?, &name.to_lowercase()),
        None => Ok(true),
    }
}

pub fn add(ctx: &Ctx) -> Result<()> {
    plugins::add(ctx, &ctx.project()?, ctx.arg(0).unwrap_or_default())
}

pub fn remove(ctx: &Ctx) -> Result<()> {
    plugins::remove(ctx, &ctx.project()?, ctx.arg(0).unwrap_or_default())
}

pub fn update(ctx: &Ctx) -> Result<()> {
    let names = match ctx.args.is_empty() {
        true => installed_names(ctx)?,
        false => ctx.args.clone(),
    };
    for name in names {
        plugins::remove(ctx, &ctx.reload_project()?, &name)?;
        plugins::add(ctx, &ctx.reload_project()?, &name)?;
    }
    Ok(())
}

fn plugin_dir(ctx: &Ctx) -> PathBuf {
    fsx::absolute(ctx.string("path").unwrap_or("."))
}

pub fn can_build(ctx: &Ctx) -> Result<bool> {
    if plugin_dir(ctx).join("platforms/android").exists() {
        return Ok(true);
    }
    Err(fail("No plugin found at the current directory, or the plugin does not need to have its platforms/android components built into an `.aar`."))
}

pub fn build(ctx: &Ctx) -> Result<()> {
    let dir = plugin_dir(ctx);
    let native = dir.join("platforms/android");
    let package = fsx::try_json(&dir.join("package.json")).unwrap_or(Value::Null);
    let name = package["name"].as_str().unwrap_or_default();
    let work = tempfile::Builder::new().prefix("android-project-").tempdir()?.keep();
    let host = work.canonicalize()?.join("host");
    let own = dir.canonicalize()?;
    fsx::write_json(
        &host.join("dependencies.json"),
        &json!([{"name": name, "directory": fsx::relative(&host, &own), "dependencies": []}]),
    )?;
    let aar = Aar {
        plugin: name.into(),
        name: None,
        sources: native.clone(),
        output: native.clone(),
        temp: work.clone(),
        in_mirror: false,
        facts: None,
        gradle_path: ctx.string("gradlePath").map(Into::into),
        gradle_args: ctx.string("gradleArgs").map(Into::into),
        hosted_in: Some(host),
    };
    if aar.build(ctx, None)? {
        ui::info(format!(
            "{name} successfully built aar at {}.\nTemporary Android project can be found at {}.",
            native.display(),
            work.display()
        ));
    }
    if migrate_include_gradle(&native)? {
        ui::info(format!("{name} include gradle updated."));
    }
    Ok(())
}

pub fn list(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    let table = |key: &str| {
        let rows: Vec<Vec<String>> = project
            .dependencies(key)
            .into_iter()
            .map(|(name, version)| vec![name, version])
            .collect();
        (rows.is_empty(), ui::table(&["Plugin", "Version"], &rows))
    };
    ui::info("Dependencies:");
    ui::info(table("dependencies").1);
    match table("devDependencies") {
        (true, _) => ui::info("There are no dev dependencies."),
        (false, table) => {
            ui::info("Dev Dependencies:");
            ui::info(table);
        }
    }
    ui::warn("NOTE:");
    for (what, key) in [("dependencies", "dependencies"), ("dev dependencies", "devDependencies")] {
        ui::warn(format!(
            "If you want to check the {what} of installed plugin use {}",
            ui::cyan(&format!("npm view <pluginName> grep {key}"))
        ));
    }
    Ok(())
}

fn joined(value: &Value) -> String {
    let names: Vec<&str> = value.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if names.is_empty() { "-".into() } else { names.join(", ") }
}

fn cells(plugin: &Value) -> Vec<String> {
    let text = |key: &str| plugin[key].as_str().unwrap_or_default().to_string();
    vec![
        text("name"),
        text("version"),
        joined(&plugin["native"]["platforms"]),
        joined(&plugin["bundlerConfig"]["bundlers"]),
    ]
}

fn why(plugin: &Value) -> String {
    let both = !plugin["native"].is_null() && !plugin["bundlerConfig"].is_null();
    let reasons: Vec<String> = [("native", "native"), ("bundler", "bundlerConfig")]
        .into_iter()
        .filter_map(|(what, key)| {
            let reason = plugin[key]["reason"].as_str()?;
            Some(if both { format!("{what}: {reason}") } else { reason.into() })
        })
        .collect();
    let text = reasons.join("; ");
    match plugin["requiredBy"].as_str() {
        Some(parent) => format!("{text} (dependency of {parent})"),
        None => text,
    }
}

pub fn scan(ctx: &Ctx) -> Result<()> {
    let found = plugins::scan::run(&ctx.project()?)?;
    if ctx.flag("json") {
        ui::info(fsx::to_json(&found.into(), "  "));
        return Ok(());
    }
    if found.is_empty() {
        ui::info("No installed package has native code or a bundler config.");
        return Ok(());
    }
    let either = |p: &Value, value: bool| {
        p["native"]["included"] == value || p["bundlerConfig"]["included"] == value
    };
    let (missing, rest): (Vec<&Value>, Vec<&Value>) = found.iter().partition(|p| either(p, false));
    let (included, unrelated): (Vec<&Value>, Vec<&Value>) =
        rest.into_iter().partition(|p| either(p, true));
    let head = ["Package", "Version", "Native code", "Bundler config", "Why"];
    if !missing.is_empty() {
        ui::info(ui::bold(&format!("\nNot included in the app ({})", missing.len())));
        let rows: Vec<_> = missing
            .iter()
            .map(|p| cells(p).into_iter().chain([why(p)]).collect())
            .collect();
        ui::info(ui::table(&head, &rows));
    }
    if !included.is_empty() {
        ui::info(ui::bold(&format!("\nIncluded in the app ({})", included.len())));
        let rows: Vec<_> = included.iter().map(|p| cells(p)).collect();
        ui::info(ui::table(&head[..4], &rows));
    }
    if !unrelated.is_empty() {
        let names: Vec<&str> = unrelated.iter().filter_map(|p| p["name"].as_str()).collect();
        ui::info(format!(
            "\nOnly have a config for a bundler the app doesn't use: {}",
            names.join(", ")
        ));
    }
    if missing.iter().any(|p| p["native"]["included"] == false) {
        ui::info(format!(
            "\nOnly the packages your app uses need to be included. To include a package's native code, add it to dependencies in package.json, or to nativeDependencies in the nativescript.config:\n{}",
            ui::cyan("  nativeDependencies: (dependencies) => [...dependencies, '<package>'],")
        ));
    }
    if missing.iter().any(|p| p["bundlerConfig"]["included"] == false) {
        ui::info("\nBy default, bundler configs apply for the packages in the app's package.json. What webpack.config.js (useDependencyConfigs) or vite.config.ts (dependencyConfigs) select instead isn't shown here.");
    }
    Ok(())
}

pub fn can_create(ctx: &Ctx) -> Result<bool> {
    match ctx.arg(0) {
        Some(name) if !name.is_empty() => Ok(true),
        _ => Err(fail_with_help("You must specify the plugin repository name.")),
    }
}

fn download_seed(template: Option<&str>, dir: &Path) -> Result<()> {
    let status = Status { silent: false };
    match template {
        Some(template) => {
            ui::markdown("Make sure your custom template is compatible with the Plugin Seed at https://github.com/NativeScript/nativescript-plugin-seed/");
            let _spinner = status.spin("");
            packages::extract(template, dir)
        }
        None => {
            ui::markdown("Downloading the latest version of NativeScript Plugin Seed...");
            let _spinner = status.spin("");
            let staging = tempfile::tempdir()?;
            let archive = staging.path().join("seed.tar.gz");
            net::download(SEED, &archive, None)?;
            packages::unpack(std::fs::File::open(archive)?, dir)
        }
    }
}

fn answer(given: Option<&str>, message: &str, default: &str) -> Result<String> {
    match given {
        Some(given) if !given.is_empty() => Ok(given.into()),
        _ if ui::is_interactive() => ui::prompt_or(message, default),
        _ => Ok(default.into()),
    }
}

fn configure_seed(ctx: &Ctx, dir: &Path, repository: &str) -> Result<()> {
    ui::markdown("Executing initial plugin configuration script...");
    let source = dir.join("src");
    {
        let _spinner = Status { silent: false }.spin("");
        ctx.install_all(&source)?;
    }
    let username = answer(
        ctx.string("username"),
        "What is your GitHub username?\n(will be used to update the Github URLs in the plugin's package.json)",
        "NativeScriptDeveloper",
    )?;
    let prefix = "nativescript-";
    let default = match repository.to_lowercase().starts_with(prefix) {
        true => &repository[prefix.len()..],
        false => repository,
    };
    let name = answer(
        ctx.string("pluginName"),
        "What will be the name of your plugin?\n(use lowercase characters and dashes only)",
        default,
    )?;
    let demo = |option: &str, kind: &str| {
        let message = format!("Do you want to include {kind} application linked with your plugin to make development easier?");
        let wanted = ctx.loose(option).is_some_and(|v| !v.is_empty()) || ui::confirm(&message, true);
        if wanted { "y" } else { "n" }
    };
    let typescript = demo("includeTypeScriptDemo", "a \"TypeScript NativeScript\"");
    let angular = demo("includeAngularDemo", "an \"Angular NativeScript\"");
    let all_given = ["username", "pluginName", "includeAngularDemo", "includeTypeScriptDemo"]
        .iter()
        .all(|o| ctx.loose(o).is_some_and(|v| !v.is_empty()));
    if !ui::is_interactive() && !all_given {
        ui::markdown("Using default values for plugin creation options since your shell is not interactive.");
    }
    exec("node")
        .arg(Path::new("scripts").join("postclone"))
        .args([
            format!("gitHubUsername={username}"),
            format!("pluginName={name}"),
            "initGit=y".into(),
            format!("includeTypeScriptDemo={typescript}"),
            format!("includeAngularDemo={angular}"),
        ])
        .cwd(source)
        .inherit()
}

pub fn create(ctx: &Ctx) -> Result<()> {
    let repository = ctx.arg(0).unwrap_or_default();
    let dir = fsx::resolve(&ctx.base_dir(), repository);
    fsx::ensure_dir(&dir)?;
    if !fsx::is_empty_dir(&dir) {
        return Err(fail(format!("Path already exists and is not empty {}", dir.display())));
    }
    let done = download_seed(ctx.string("template"), &dir)
        .and_then(|()| configure_seed(ctx, &dir, repository));
    if let Err(error) = done {
        fsx::remove(&dir)?;
        return Err(error);
    }
    ui::markdown(&format!("Solution for `{repository}` was successfully created."));
    Ok(())
}
