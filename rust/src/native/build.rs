use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use regex::Regex;
use serde_json::json;

use super::changes::{Changes, PrepareInfo};
use super::{Job, Platform, hashes, now};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::ui;
use crate::{android, ios};

pub const INFO: &str = ".nsbuildinfo";

/// Where the native build leaves its package.
pub fn output_dir(job: &Job) -> PathBuf {
    if let Some(dir) = &job.output_path {
        return dir.clone();
    }
    default_output_dir(job)
}

fn default_output_dir(job: &Job) -> PathBuf {
    match job.platform {
        Platform::Android => {
            let kind = if job.aab { "bundle" } else { "apk" };
            job.module_dir().join("build/outputs").join(kind)
        }
        _ => ios::project::output_dir(job),
    }
}

/// The names the package can have, and a pattern for the ones flavors add.
fn package_names(job: &Job) -> (Vec<String>, Option<Regex>) {
    if job.platform.is_apple() {
        return ios::project::package_names(job);
    }
    let mode = job.config_name().to_lowercase();
    let module = &job.module;
    if job.aab {
        return (vec![format!("{module}.aab"), format!("{module}-{mode}.aab")], None);
    }
    let (id, name) = (android::project::gradle_name(job), &job.project.name);
    let pattern = format!(
        r"(?i)({}|{})-.*-(Debug|Release)(-unsigned)?\.apk",
        regex::escape(&id),
        regex::escape(module)
    );
    (
        vec![
            format!("{id}-{mode}.apk"),
            format!("{name}-{mode}.apk"),
            format!("{name}.apk"),
            format!("{module}-{mode}.apk"),
        ],
        Regex::new(&pattern).ok(),
    )
}

fn packages(job: &Job, dir: &Path) -> Vec<PathBuf> {
    let (names, pattern) = package_names(job);
    let file_name = |path: &PathBuf| {
        path.file_name().unwrap_or_default().to_string_lossy().into_owned()
    };
    let named = |paths: &[PathBuf]| -> Vec<PathBuf> {
        paths.iter().filter(|p| names.contains(&file_name(p))).cloned().collect()
    };
    let top: Vec<PathBuf> = fsx::list(dir).iter().map(|name| dir.join(name)).collect();
    let found = named(&top);
    if !found.is_empty() {
        return found;
    }
    let all = fsx::files(dir);
    let found = named(&all);
    if !found.is_empty() {
        return found;
    }
    all.into_iter()
        .filter(|p| pattern.as_ref().is_some_and(|re| re.is_match(&file_name(p))))
        .collect()
}

/// The newest package the build produced.
pub fn latest_package(job: &Job) -> Result<PathBuf> {
    let dir = output_dir(job);
    let mut found = packages(job, &dir);
    let (names, _) = package_names(job);
    let extension = Path::new(&names[0])
        .extension()
        .map_or(String::new(), |e| format!(".{}", e.to_string_lossy()));
    if found.len() > 1 {
        ui::warn(format!(
            "More than one {extension} found in {} directory. Using the last one produced from build.",
            dir.display()
        ));
    }
    found.sort_by_key(|p| fsx::mtime(p));
    found.pop().ok_or_else(|| {
        fail(format!("No {extension} found in {} directory.", dir.display()))
    })
}

fn copy_package(job: &Job, target: &str) -> Result<()> {
    let package = latest_package(job)?;
    let mut target = fsx::absolute(target);
    if target.is_dir() {
        target = target.join(package.file_name().unwrap_or_default());
    }
    fsx::copy(&package, &target)?;
    ui::info(format!(
        "Copied file '{}' to '{}'.",
        package.display(),
        target.display()
    ));
    Ok(())
}

fn run_native_build(ctx: &Ctx, job: &Job) -> Result<()> {
    let mut args = job.hook_args();
    args["projectRoot"] = json!(job.root);
    args["buildData"] = job.data();
    match job.platform {
        Platform::Android => ctx.hooked("buildAndroid", Some(&job.project.dir), args, || {
            android::gradle::build(ctx, job)?;
            let files = hashes(&fsx::files(&job.bundle_dir()));
            fsx::write_json(&output_dir(job).join(".nshashes"), &files.into())
        }),
        _ => ctx.hooked("buildIOS", Some(&job.project.dir), args, || ios::project::build(ctx, job)),
    }
}

pub fn build(ctx: &Ctx, job: &Job) -> Result<PathBuf> {
    ui::info("Building project...");
    let started = Instant::now();
    if job.clean {
        match job.platform {
            Platform::Android => android::gradle::clean(job)?,
            _ => ios::project::clean(job)?,
        }
    }
    run_native_build(ctx, job)?;
    let prepared = PrepareInfo::read(job);
    let prepared = prepared.as_ref().and_then(|i| i.text("changesRequireBuildTime"));
    fsx::write_json(
        &default_output_dir(job).join(INFO),
        &json!({"prepareTime": prepared, "buildTime": now()}),
    )?;
    ui::info("Project successfully built.");
    ui::info(format!(
        "Build time: {:.3} s.",
        started.elapsed().as_secs_f64()
    ));
    let package = latest_package(job)?;
    match &job.copy_to {
        Some(target) => copy_package(job, target)?,
        None => ui::info(format!(
            "The build result is located at: {}",
            package.display()
        )),
    }
    Ok(package)
}

/// Whether the last build no longer matches the prepared project.
pub fn is_needed(job: &Job, changes: Changes) -> bool {
    let dir = output_dir(job);
    if changes.require_build() || job.clean || packages(job, &dir).is_empty() {
        return true;
    }
    let (Some(prepared), Some(built)) = (PrepareInfo::read(job), fsx::try_json(&dir.join(INFO)))
    else {
        return true;
    };
    let built = built["prepareTime"].as_str();
    prepared.text("time") != built && prepared.text("changesRequireBuildTime") != built
}

pub fn build_if_needed(ctx: &Ctx, job: &Job, changes: Changes) -> Result<Option<PathBuf>> {
    match is_needed(job, changes) {
        true => build(ctx, job).map(Some),
        false => Ok(None),
    }
}
