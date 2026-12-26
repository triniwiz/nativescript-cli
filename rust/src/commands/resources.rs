use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::images::{self, Kind, Request};
use crate::project::Project;
use crate::ui;

pub const IMAGE: &str =
    "You have to provide path to image to generate other images based on it.";

fn generate(ctx: &Ctx, kind: Kind) -> Result<()> {
    let image = fsx::absolute(ctx.arg(0).unwrap_or_default());
    images::generate(
        &ctx.project()?,
        kind,
        &Request {
            image: &image,
            background: ctx.string("background"),
            platform: None,
        },
    )
}

pub fn icons(ctx: &Ctx) -> Result<()> {
    if ctx.string("hostProjectPath").is_some() {
        return Ok(());
    }
    generate(ctx, Kind::Icons)
}

pub fn splashes(ctx: &Ctx) -> Result<()> {
    generate(ctx, Kind::Splashes)
}

pub fn can_update(ctx: &Ctx) -> Result<bool> {
    let project = ctx.project()?;
    let asked = if ctx.args.is_empty() { vec!["android".into()] } else { ctx.args.clone() };
    for platform in asked {
        if !platform.eq_ignore_ascii_case("android") {
            return Err(fail(format!(
                "The {platform} does not need to have its resources updated."
            )));
        }
        if project.android_resources_migrated() {
            return Err(fail(
                "The App_Resources have already been updated for the Android platform.",
            ));
        }
    }
    Ok(true)
}

fn restructure(from: &Path, to: &Path, backup: &Path) -> Result<()> {
    let main = to.join("src/main");
    for dir in ["res", "java", "assets"] {
        fsx::ensure_dir(&main.join(dir))?;
    }
    for name in fsx::list(from) {
        let source = from.join(&name);
        let target = match name.as_str() {
            "AndroidManifest.xml" => main.join(&name),
            "libs" => to.join(&name),
            _ if source.is_dir() => main.join("res").join(&name),
            _ => to.join(&name),
        };
        fsx::copy(&source, &target)?;
    }
    if !main.join("AndroidManifest.xml").exists() {
        return Err(fail(format!("{} has no AndroidManifest.xml.", from.display())));
    }
    std::fs::rename(from, backup)?;
    Ok(std::fs::rename(to, from)?)
}

/// Moves App_Resources/Android to the src/main layout, keeping the old one beside it.
pub fn migrate_android(resources: &Path, backup_dir: Option<&Path>) -> Result<()> {
    let original = resources.join("Android");
    let staged = resources.join("Android-Updated");
    let backup = backup_dir.unwrap_or(resources).join("Android-Pre-v4");
    if let Err(error) = restructure(&original, &staged, &backup) {
        if !original.exists() {
            std::fs::rename(&backup, &original).with_context(|| {
                format!("Backup of original content is inside \"{}\".", backup.display())
            })?;
        }
        fsx::remove(&staged)?;
        ui::info("Failed to update resources. They should be in their initial state.");
        return Err(fail(format!("{error:#}")));
    }
    ui::info("Successfully updated your project's application resources '/Android' directory structure.\nThe previous version of your Android application resources has been renamed to '/Android-Pre-v4'");
    Ok(())
}

pub fn update(ctx: &Ctx) -> Result<()> {
    migrate_android(&ctx.project()?.resources_dir(), None)
}

fn fonts_dir(project: &Project) -> Option<PathBuf> {
    [project.config.str_at("appPath").unwrap_or(""), "app", "src"]
        .iter()
        .map(|dir| project.dir.join(dir).join("fonts"))
        .find(|dir| dir.exists())
}

fn font_family(path: &Path) -> Option<(String, u16)> {
    let data = std::fs::read(path).ok()?;
    let face = ttf_parser::Face::parse(&data, 0).ok()?;
    let named = |id| {
        face.names()
            .into_iter()
            .filter(|n| n.name_id == id && n.is_unicode())
            .find_map(|n| n.to_string())
    };
    let family = named(ttf_parser::name_id::TYPOGRAPHIC_FAMILY)
        .or_else(|| named(ttf_parser::name_id::FAMILY))?;
    Some((family, face.weight().to_number()))
}

pub fn fonts(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    let Some(dir) = fonts_dir(&project) else {
        ui::warn("No fonts folder found.");
        return Ok(());
    };
    let rows: Vec<Vec<String>> = fsx::list(&dir)
        .into_iter()
        .filter(|file| file.ends_with(".ttf") || file.ends_with(".otf"))
        .map(|file| {
            let stem = &file[..file.len() - 4];
            let (family, weight) =
                font_family(&dir.join(&file)).unwrap_or_else(|| (stem.to_string(), 400));
            let css = format!("font-family: \"{family}\", \"{stem}\"; font-weight: {weight};");
            vec![file, css]
        })
        .collect();
    if rows.is_empty() {
        ui::warn("No custom fonts found.");
        return Ok(());
    }
    ui::info(ui::table(&["Font", "CSS Properties"], &rows));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_resources_move_under_src_main() {
        let root = tempfile::tempdir().unwrap();
        let android = root.path().join("Android");
        for file in ["AndroidManifest.xml", "app.gradle", "drawable-hdpi/a.png", "libs/x.jar"] {
            fsx::write(&android.join(file), file).unwrap();
        }
        migrate_android(root.path(), None).unwrap();
        for file in [
            "Android/src/main/AndroidManifest.xml",
            "Android/app.gradle",
            "Android/src/main/res/drawable-hdpi/a.png",
            "Android/libs/x.jar",
            "Android-Pre-v4/AndroidManifest.xml",
        ] {
            assert!(root.path().join(file).exists(), "{file}");
        }
    }

    #[test]
    fn a_failed_move_leaves_the_resources_alone() {
        let root = tempfile::tempdir().unwrap();
        fsx::write(&root.path().join("Android/app.gradle"), "x").unwrap();
        assert!(migrate_android(root.path(), None).is_err());
        assert_eq!(fsx::list(root.path()), ["Android"]);
        assert!(root.path().join("Android/app.gradle").exists());
    }
}
