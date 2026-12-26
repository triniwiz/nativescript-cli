use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use crate::ctx::Ctx;
use crate::errors::{fail, fail_with_help};
use crate::fsx;
use crate::ios::signing;
use crate::native::prepare::{self, Mode};
use crate::native::{Job, KeyStore, Platform, platforms};
use crate::packages::semver;
use crate::plugins;
use crate::ui;
use crate::{doctor, migrate};

const NEEDS_KEYS: &str = "you need to specify all --key-store-* options.";
const AAB_RUNTIME: &str = "5.0.0";

pub fn platform_argument(ctx: &Ctx) -> Result<Platform> {
    match ctx.arg(0) {
        Some(name) if !name.is_empty() => Platform::expect(name),
        _ => Err(fail_with_help("No platform specified.")),
    }
}

/// Fails for `--release` or `--aab` without a complete key store.
pub fn require_keys(ctx: &Ctx, needed: &[(&str, &str)]) -> Result<()> {
    if KeyStore::from(ctx).is_some() {
        return Ok(());
    }
    match needed.iter().find(|(flag, _)| ctx.flag(flag)) {
        Some((_, what)) => Err(fail_with_help(format!("When producing {what}, {NEEDS_KEYS}"))),
        None => Ok(()),
    }
}

pub const RELEASE: (&str, &str) = ("release", "a release build");
pub const AAB: (&str, &str) = ("aab", "Android App Bundle");

pub fn check_signing(ctx: &Ctx, platform: Platform) -> Result<()> {
    if !platform.is_apple() {
        return Ok(());
    }
    signing::validate_options(ctx, &ctx.project()?.id(platform.name()))
}

pub fn check_aab_runtime(ctx: &Ctx) -> Result<()> {
    let version = ctx.project()?.runtime("android").version;
    let old = version
        .and_then(|v| semver::coerce(&v))
        .is_some_and(|v| semver::lt(&v.to_string(), AAB_RUNTIME));
    if ctx.flag("aab") && old {
        return Err(fail(format!(
            "Android App Bundle (--aab) option requires NativeScript Android Runtime (tns-android) version {AAB_RUNTIME} and above."
        )));
    }
    Ok(())
}

pub fn can_prepare(ctx: &Ctx) -> Result<bool> {
    let platform = platform_argument(ctx)?;
    let project = ctx.project()?;
    check_signing(ctx, platform)?;
    migrate::validate(ctx, &project, platform.name())?;
    doctor::require_for(ctx, &project, platform)?;
    Ok(true)
}

pub fn prepare(ctx: &Ctx) -> Result<()> {
    let platform = platform_argument(ctx)?;
    let job = Job::new(ctx, &ctx.project()?, platform);
    if !ctx.flag("watch") {
        return prepare::prepare(ctx, job, Mode::Once).map(drop);
    }
    let (sender, events) = std::sync::mpsc::channel();
    let prepared = prepare::prepare(ctx, job, Mode::Watch(&sender))?;
    prepare::keep_prepared(ctx, &prepared, &events)
}

fn built_platform(ctx: &Ctx) -> Result<Platform> {
    let name = ctx.command.rsplit('|').next().unwrap_or_default();
    Platform::expect(if name == "vision" { "visionos" } else { name })
}

pub fn can_build(ctx: &Ctx) -> Result<bool> {
    let platform = built_platform(ctx)?;
    let project = ctx.project()?;
    migrate::validate(ctx, &project, platform.name())?;
    if platform == Platform::Android {
        check_aab_runtime(ctx)?;
    } else if !platform.is_supported_here() {
        return Err(fail(format!(
            "Applications for platform {} can not be built on this OS",
            platform.title()
        )));
    }
    doctor::require_for(ctx, &project, platform)?;
    if platform == Platform::Android {
        require_keys(ctx, &[RELEASE])?;
    }
    check_signing(ctx, platform)?;
    Ok(true)
}

pub fn build(ctx: &Ctx) -> Result<()> {
    let platform = built_platform(ctx)?;
    let mut job = Job::new(ctx, &ctx.project()?, platform);
    job.watch = false;
    let prepared = prepare::prepare(ctx, job, Mode::Once)?;
    crate::native::build::build(ctx, &prepared.job)?;
    if platform == Platform::Android && ctx.flag("aab") {
        ui::info("What is Android App Bundle: https://docs.nativescript.org/tooling/publishing/android-app-bundle");
        if ctx.flag("release") {
            ui::info("How to use Android App Bundle for publishing: https://docs.nativescript.org/tooling/publishing/publishing-android-apps#android-app-bundle");
        }
    }
    Ok(())
}

fn embed_option(ctx: &Ctx, index: usize, key: &str) -> Result<Option<String>> {
    if let Some(given) = ctx.arg(index).filter(|a| !a.is_empty()) {
        return Ok(Some(given.into()));
    }
    let config = ctx.project()?.config;
    let platform = ctx.arg(0).unwrap_or_default().to_lowercase();
    let value = config
        .str_at(&format!("embed.{platform}.{key}"))
        .or_else(|| config.str_at(&format!("embed.{key}")));
    Ok(value.map(Into::into))
}

pub fn can_embed(ctx: &Ctx) -> Result<bool> {
    Ok(can_prepare(ctx)? && embed_option(ctx, 1, "hostProjectPath")?.is_some())
}

pub fn embed(ctx: &Ctx) -> Result<()> {
    let host = embed_option(ctx, 1, "hostProjectPath")?.unwrap_or_default();
    let resolved = match host.starts_with('.') {
        true => fsx::resolve(&ctx.project()?.dir, &host),
        false => fsx::absolute(&host),
    };
    if !resolved.exists() {
        ui::error(format!(
            "The host project path {} (resolved to: {}) does not exist.",
            ui::yellow(&host),
            ui::style("33;2", &resolved.to_string_lossy())
        ));
        return Ok(());
    }
    let mut nested = ctx.with(&ctx.command, ctx.args.clone());
    nested
        .options
        .set("hostProjectPath", Value::from(resolved.to_string_lossy()));
    if let Some(module) = embed_option(ctx, 2, "hostProjectModuleName")? {
        nested.options.set("hostProjectModuleName", module.into());
    }
    prepare(&nested)
}

fn install_everything(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    plugins::ensure_installed(ctx, &project)?;
    let mut errors = String::new();
    for platform in crate::native::ALL {
        let Some(version) = project.runtime(platform.name()).version else {
            continue;
        };
        let added = doctor::require_for(ctx, &project, platform)
            .and_then(|()| platforms::add_all(ctx, &[format!("{}@{version}", platform.name())]));
        if let Err(error) = added {
            errors.push_str(&format!("\nError: {error:#}"));
        }
    }
    if !errors.is_empty() {
        ui::error(errors);
    }
    Ok(())
}

pub fn install(ctx: &Ctx) -> Result<()> {
    const PREFIX: &str = "nativescript-dev-";
    let Some(module) = ctx.arg(0) else {
        return install_everything(ctx);
    };
    let module = match Path::new(module).exists() || module.starts_with(PREFIX) {
        true => module.to_string(),
        false => format!("{PREFIX}{module}"),
    };
    if ctx.flag("disableNpmInstall") {
        return Ok(());
    }
    let mut flags = vec!["--save-dev"];
    if ctx.flag("ignoreScripts") {
        flags.push("--ignore-scripts");
    }
    ctx.packages()
        .install_package(&module, &ctx.project()?.dir, &flags)
        .map(drop)
}
