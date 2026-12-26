use std::path::{Path, PathBuf};

use anyhow::Result;

use super::changes::{PrepareInfo, REQUIRES_PLATFORM};
use super::{ALL, Job, Platform};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::packages::{semver, split_spec};
use crate::project::Project;
use crate::ui;
use crate::{android, ios};

fn dir(project: &Project, platform: Platform) -> PathBuf {
    project.platforms_dir.join(platform.name())
}

pub fn is_installed(project: &Project, platform: Platform) -> bool {
    dir(project, platform).exists()
}

pub fn installed(project: &Project) -> Vec<Platform> {
    let mut all: Vec<Platform> = ALL.into_iter().filter(|p| is_installed(project, *p)).collect();
    all.sort_by_key(|p| p.name());
    all
}

pub fn expect_installed(project: &Project, name: &str) -> Result<Platform> {
    let platform = Platform::expect(name)?;
    if is_installed(project, platform) {
        return Ok(platform);
    }
    Err(fail(format!(
        "The platform {name} is not added to this project. Please use 'ns platform add <platform>'"
    )))
}

fn framework_dir(project: &Project, package: &str) -> Option<PathBuf> {
    let name = split_spec(package).0;
    fsx::resolve_package(name, &project.dir)
        .map(|dir| dir.join("framework"))
        .filter(|dir| dir.exists())
}

fn package_to_install(ctx: &Ctx, job: &Job, version: Option<&str>) -> Result<String> {
    if let Some(path) = &job.framework_path {
        if !Path::new(path).exists() {
            return Err(fail(format!(
                "Invalid frameworkPath: {path}. Please ensure the specified frameworkPath exists."
            )));
        }
        return Ok(format!("file:{}", fsx::absolute(path).display()));
    }
    let runtime = job.project.runtime(job.platform.name());
    let version = match version.map(String::from).or(runtime.version) {
        Some(version) => version,
        None => ctx.packages().latest_compatible(&runtime.name, ctx.version())?,
    };
    Ok(format!("{}@{version}", runtime.name))
}

fn install_runtime(ctx: &Ctx, job: &Job, package: &str) -> Result<PathBuf> {
    if let Some(dir) = framework_dir(&job.project, package) {
        return Ok(dir);
    }
    let installed = ctx.packages().install_package(
        package,
        &job.project.dir,
        &["--save-dev", "--save-exact"],
    )?;
    framework_dir(&job.project, &installed.name)
        .ok_or_else(|| fail(format!("{package} has no native project template.")))
}

/// Creates the native project from the runtime's template, and returns the runtime's version.
pub fn add(ctx: &Ctx, job: &mut Job, version: Option<&str>) -> Result<()> {
    ui::info("Copying template files...");
    let package = package_to_install(ctx, job, version)?;
    let spinner = ui::Status { silent: false }.spin("");
    let result = (|| {
        let framework = install_runtime(ctx, job, &package)?;
        let runtime = fsx::read_json(&framework.join("../package.json"))?;
        let version = runtime["version"].as_str().unwrap_or_default().to_string();
        job.project = ctx.reload_project()?;
        if !job.skip_native {
            if !job.hosted {
                fsx::remove(&job.root)?;
            }
            match job.platform {
                Platform::Android => android::project::create(ctx, job, &framework, &version)?,
                _ => ios::project::create(ctx, job, &framework)?,
            }
        }
        Ok(version)
    })();
    drop(spinner);
    let version = match result {
        Ok(version) => version,
        Err(error) => {
            fsx::remove(&dir(&job.project, job.platform))?;
            return Err(error);
        }
    };
    fsx::ensure_dir(&job.root)?;
    if job.platform == Platform::Android {
        android::project::write_gradle_properties(job)?;
    }
    ui::info(format!(
        "Platform {} successfully added. v{version}",
        job.platform.name()
    ));
    Ok(())
}

pub fn add_if_needed(ctx: &Ctx, job: &mut Job) -> Result<()> {
    if job.hosted {
        ui::trace("Not adding platform because --hostProjectPath is provided.");
        return Ok(());
    }
    let unfinished =
        || PrepareInfo::read(job).is_some_and(|info| info.status() == REQUIRES_PLATFORM);
    if !job.root.exists() || (!job.skip_native && unfinished()) {
        return add(ctx, job, None);
    }
    if fsx::list(&job.root).len() <= 2 {
        ui::warn_boxed(&format!(
            "The platforms/{} folder appears to be invalid. If the build fails, run 'ns clean' and rebuild the app.",
            job.platform.name()
        ));
    }
    Ok(())
}

fn split(argument: &str) -> (&str, Option<&str>) {
    match argument.split_once('@') {
        Some((platform, version)) => (platform, Some(version).filter(|v| !v.is_empty())),
        None => (argument, None),
    }
}

pub fn add_all(ctx: &Ctx, arguments: &[String]) -> Result<()> {
    if ctx.string("hostProjectPath").is_some() {
        ui::info("Ignoring platform add becuase of --hostProjectPath flag");
        return Ok(());
    }
    for argument in arguments {
        let project = ctx.reload_project()?;
        fsx::ensure_dir(&project.platforms_dir)?;
        let (name, version) = split(argument);
        let platform = Platform::expect(name)?;
        let mut job = Job::new(ctx, &project, platform);
        let unfinished = PrepareInfo::read(&job).is_some_and(|i| i.status() == REQUIRES_PLATFORM);
        if is_installed(&project, platform) && !unfinished {
            return Err(fail(format!("Platform {argument} already added")));
        }
        add(ctx, &mut job, version)?;
    }
    Ok(())
}

pub fn remove_all(ctx: &Ctx, names: &[String]) -> Result<()> {
    if ctx.string("hostProjectPath").is_some() {
        ui::info("Ignoring platform remove becuase of --native-host flag");
        return Ok(());
    }
    for name in names {
        let project = ctx.reload_project()?;
        let platform = expect_installed(&project, name)?;
        let job = Job::new(ctx, &project, platform);
        let stopped = match platform {
            Platform::Android => android::gradle::stop(&job),
            _ => Ok(()),
        };
        let runtime = project.runtime(platform.name()).name;
        let removed = fsx::remove(&dir(&project, platform))
            .and_then(|()| ctx.packages().uninstall(&runtime, &project.dir, false));
        if let Err(error) = removed {
            ui::error(format!("Failed to remove {name} platform with errors:"));
            if let Err(stopped) = stopped {
                ui::error(stopped.to_string());
            }
            return Err(fail(format!("{error:#}")));
        }
        ui::info(format!("Platform {name} successfully removed."));
    }
    ctx.reload_project().map(drop)
}

pub fn clean_all(ctx: &Ctx, names: &[String]) -> Result<()> {
    for name in names {
        let version = ctx.project()?.runtime(Platform::expect(name)?.name()).version;
        remove_all(ctx, std::slice::from_ref(name))?;
        add_all(
            ctx,
            &[version.map_or_else(|| name.clone(), |version| format!("{name}@{version}"))],
        )?;
    }
    Ok(())
}

fn update(ctx: &Ctx, name: &str, version: Option<&str>) -> Result<()> {
    let project = ctx.reload_project()?;
    let platform = Platform::expect(name)?;
    let runtime = project.runtime(platform.name());
    let current = runtime.version.unwrap_or_else(|| "0.2.0".into());
    let manager = ctx.packages();
    let wanted = match version {
        Some("next") => manager
            .tag_version(&runtime.name, "next")
            .ok_or_else(|| fail(format!("Unable to get the next version of {}.", runtime.name)))?,
        Some(version) => version.into(),
        None => manager.latest_compatible(&runtime.name, ctx.version())?,
    };
    let wanted = manager.resolve(&runtime.name, &wanted).unwrap_or(wanted);
    if !semver::valid(&wanted) {
        return Err(fail(format!(
            "The version {wanted} is not valid. The version should consists from 3 parts separated by dot."
        )));
    }
    if semver::lt(&wanted, &current) {
        return Err(fail(format!(
            "Your current version: {current} is higher than the one you're trying to install {wanted}."
        )));
    }
    remove_all(ctx, &[platform.name().into()])?;
    add_all(ctx, &[format!("{}@{wanted}", platform.name())])?;
    ui::info(format!("Successfully updated to version  {wanted}"));
    Ok(())
}

pub fn update_all(ctx: &Ctx, arguments: &[String]) -> Result<()> {
    for argument in arguments {
        let (name, version) = split(argument);
        if is_installed(&ctx.project()?, Platform::expect(name)?) {
            update(ctx, name, version)?;
        } else {
            add_all(ctx, std::slice::from_ref(argument))?;
        }
    }
    Ok(())
}
