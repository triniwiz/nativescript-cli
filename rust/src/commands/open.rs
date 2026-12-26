use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::ctx::Ctx;
use crate::proc::run;
use crate::settings::home;
use crate::ui;

fn studio() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NATIVESCRIPT_ANDROID_STUDIO_PATH") {
        return Some(path.into());
    }
    let candidates = if cfg!(target_os = "macos") {
        vec![
            PathBuf::from("/Applications/Android Studio.app"),
            home().join("Applications/Android Studio.app"),
        ]
    } else if cfg!(windows) {
        vec![r"C:\Program Files\Android\Android Studio\bin\studio64.exe".into()]
    } else {
        vec!["/usr/local/android-studio/bin/studio.sh".into()]
    };
    candidates.into_iter().find(|p| p.exists())
}

fn prepared(ctx: &Ctx, dir: &Path, platform: &str) -> Result<()> {
    if !dir.exists() {
        ctx.run("prepare", &[platform])?;
    }
    Ok(())
}

pub fn android(ctx: &Ctx) -> Result<()> {
    let dir = ctx.project()?.platforms_dir.join("android");
    prepared(ctx, &dir, "android")?;
    let Some(studio) = studio() else {
        ui::error("Android Studio is not installed, or is not in a standard location. Use NATIVESCRIPT_ANDROID_STUDIO_PATH.");
        return Ok(());
    };
    if cfg!(target_os = "macos") {
        run("open").arg("-a").arg(studio).arg(dir).detach()
    } else {
        run(studio).arg(dir).detach()
    }
}

fn xcode(ctx: &Ctx, platform: &str) -> Result<()> {
    if !cfg!(target_os = "macos") {
        ui::error("Opening a project in XCode requires macOS.");
        return Ok(());
    }
    let project = ctx.project()?;
    let dir = project.platforms_dir.join(platform);
    prepared(ctx, &dir, platform)?;
    let workspace = dir.join(format!("{}.xcworkspace", project.name));
    let target = match workspace.exists() {
        true => workspace,
        false => dir.join(format!("{}.xcodeproj", project.name)),
    };
    if !target.exists() {
        ui::error(format!("Unable to open project file: {}", target.display()));
        return Ok(());
    }
    run("open").arg(target).detach()
}

pub fn ios(ctx: &Ctx) -> Result<()> {
    xcode(ctx, "ios")
}

pub fn visionos(ctx: &Ctx) -> Result<()> {
    xcode(ctx, "visionos")
}
