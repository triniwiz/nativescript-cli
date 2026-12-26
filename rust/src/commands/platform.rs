use anyhow::Result;

use crate::ctx::Ctx;
use crate::doctor;
use crate::errors::{fail, fail_with_help};
use crate::native::{ALL, Job, Platform, platforms};
use crate::ui;

fn some_platform(ctx: &Ctx, to: &str) -> Result<()> {
    if ctx.args.is_empty() {
        return Err(fail_with_help(format!(
            "No platform specified. Please specify {to}."
        )));
    }
    Ok(())
}

pub fn can_add(ctx: &Ctx) -> Result<bool> {
    some_platform(ctx, "a platform to add")?;
    let project = ctx.project()?;
    for name in &ctx.args {
        let platform = Platform::expect(name)?;
        if !platform.is_supported_here() {
            return Err(fail(format!(
                "Applications for platform {name} cannot be built on this OS"
            )));
        }
        doctor::require_for(ctx, &project, platform)?;
    }
    Ok(true)
}

pub fn can_remove(ctx: &Ctx) -> Result<bool> {
    some_platform(ctx, "a platform to remove")?;
    ctx.args.iter().try_for_each(|name| Platform::expect(name).map(drop))?;
    Ok(true)
}

fn require_environment(ctx: &Ctx, platform: Platform) -> Result<()> {
    let project = ctx.project()?;
    match platform {
        Platform::Android | Platform::Ios => {
            doctor::require(ctx, Some(&project), Some(platform.name()))
        }
        _ => Ok(()),
    }
}

pub fn can_update(ctx: &Ctx) -> Result<bool> {
    some_platform(ctx, "platforms to update")?;
    for name in &ctx.args {
        require_environment(ctx, Platform::expect(name)?)?;
    }
    Ok(true)
}

pub fn can_clean(ctx: &Ctx) -> Result<bool> {
    some_platform(ctx, "a platform to clean")?;
    let project = ctx.project()?;
    ctx.args.iter().try_for_each(|name| Platform::expect(name).map(drop))?;
    for name in &ctx.args {
        require_environment(ctx, platforms::expect_installed(&project, name)?)?;
    }
    Ok(true)
}

pub fn add(ctx: &Ctx) -> Result<()> {
    platforms::add_all(ctx, &ctx.args)
}

pub fn remove(ctx: &Ctx) -> Result<()> {
    platforms::remove_all(ctx, &ctx.args)
}

pub fn update(ctx: &Ctx) -> Result<()> {
    platforms::update_all(ctx, &ctx.args)
}

pub fn clean(ctx: &Ctx) -> Result<()> {
    platforms::clean_all(ctx, &ctx.args)
}

fn is_prepared(job: &Job) -> bool {
    match job.platform {
        Platform::Android => job.bundle_dir().exists(),
        _ => job.app_destination().join("app").exists(),
    }
}

pub fn list(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    let names = |all: &[Platform], text: fn(Platform) -> &'static str| {
        let names: Vec<&str> = all.iter().map(|p| text(*p)).collect();
        ui::list_of_names(&names, "and")
    };
    let installed = platforms::installed(&project);
    if installed.is_empty() {
        let available: Vec<Platform> =
            ALL.into_iter().filter(|p| p.is_supported_here()).collect();
        ui::info(format!(
            "Available platforms for this OS:  {}",
            names(&available, Platform::title)
        ));
        ui::info("No installed platforms found. Use $ ns platform add");
        return Ok(());
    }
    let prepared: Vec<Platform> = ALL
        .into_iter()
        .filter(|p| is_prepared(&Job::new(ctx, &project, *p)))
        .collect();
    ui::info(match prepared.is_empty() {
        true => "The project is not prepared for any platform".into(),
        false => format!(
            "The project is prepared for:  {}",
            names(&prepared, Platform::title)
        ),
    });
    ui::info(format!("Installed platforms:  {}", names(&installed, Platform::name)));
    Ok(())
}
