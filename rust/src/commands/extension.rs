use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::json;

use crate::ctx::Ctx;
use crate::{extensions, fsx, ui};

pub const INSTALL: &str =
    "You have to provide a valid name for extension that you want to install.";
pub const UNINSTALL: &str =
    "You have to provide a valid name for extension that you want to uninstall.";

fn dir(ctx: &Ctx) -> PathBuf {
    extensions::folder(&ctx.profile_dir())
}

fn ensure_manifest(dir: &Path) -> Result<()> {
    let path = dir.join("package.json");
    if path.exists() {
        return Ok(());
    }
    let about = "The place where all packages that extend CLI will be installed.";
    fsx::write_json(
        &path,
        &json!({
            "name": "nativescript-extensibility",
            "version": "1.0.0",
            "description": about,
            "license": "Apache-2.0",
            "readme": about,
            "repository": "none",
            "dependencies": {},
        }),
    )
}

pub fn list(ctx: &Ctx) -> Result<()> {
    let manifest = fsx::try_json(&dir(ctx).join("package.json")).unwrap_or_default();
    let rows: Vec<Vec<String>> = manifest["dependencies"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, version)| vec![name.clone(), version.as_str().unwrap_or_default().into()])
        .collect();
    if rows.is_empty() {
        ui::info("No extensions installed.");
    } else {
        ui::info("Installed extensions:");
        ui::info(ui::table(&["Name", "Version"], &rows));
    }
    Ok(())
}

pub fn install(ctx: &Ctx) -> Result<()> {
    let dir = dir(ctx);
    ensure_manifest(&dir)?;
    let name = ctx.arg(0).context("an extension name")?;
    let local = fsx::absolute(name);
    let spec = if local.exists() {
        local.display().to_string()
    } else {
        name.into()
    };
    let installed = ctx
        .packages()
        .install_package(&spec, &dir, &["--save", "--save-exact"])?;
    ui::info(format!("Successfully installed extension {}.", installed.name));
    extensions::verify(&ctx.profile_dir(), &installed.name)?;
    ui::info(format!("Successfully loaded extension {}.", installed.name));
    Ok(())
}

pub fn uninstall(ctx: &Ctx) -> Result<()> {
    let dir = dir(ctx);
    ensure_manifest(&dir)?;
    let name = ctx.arg(0).context("an extension name")?;
    ctx.packages().uninstall(name, &dir, true)?;
    ui::info(format!("Successfully uninstalled extension {name}"));
    Ok(())
}
