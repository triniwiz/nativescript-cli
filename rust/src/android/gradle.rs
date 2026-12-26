use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::json;

use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::Job;
use crate::proc::run;
use crate::ui;

pub const FACTS: &str = "nativescript-gradle.json";

fn wrapper(dir: &Path, custom: Option<&str>) -> PathBuf {
    match custom {
        Some(path) => path.into(),
        None => dir.join(if cfg!(windows) { "gradlew.bat" } else { "gradlew" }),
    }
}

fn execute(job: &Job, message: &str, args: &[String], quiet: bool) -> Result<()> {
    ui::info(message);
    let command = run(wrapper(&job.root, job.gradle_path.as_deref()))
        .args(args)
        .cwd(&job.root);
    let result = if quiet { command.capture().map(drop) } else { command.inherit() };
    result.map_err(|error| fail(error.to_string()))
}

fn logging() -> Vec<String> {
    let flags: &[&str] = match ui::level_name() {
        "TRACE" => &["--stacktrace", "--debug"],
        "INFO" => &["--quiet"],
        _ => &[],
    };
    flags.iter().map(|f| f.to_string()).collect()
}

fn base_args(job: &Job) -> Result<Vec<String>> {
    let mut args = logging();
    args.push(format!("-PappPath={}", job.project.app_dir().display()));
    args.push(format!(
        "-PappResourcesPath={}",
        job.project.resources_dir().display()
    ));
    let facts = job.root.join(FACTS);
    if facts.exists() {
        args.push(format!("-Pnativescript.factsFile={}", facts.display()));
    }
    args.extend(job.gradle_args.clone());
    if job.release {
        let keys = job
            .key_store
            .as_ref()
            .ok_or_else(|| fail(super::project::RELEASE_NEEDS_KEYS))?;
        args.extend([
            "-Prelease".into(),
            format!("-PksPath={}", fsx::absolute(&keys.path).display()),
            format!("-Palias={}", keys.alias),
            format!("-Ppassword={}", keys.alias_password),
            format!("-PksPassword={}", keys.password),
        ]);
    }
    Ok(args)
}

fn task(job: &Job) -> String {
    let mut name = String::from(if job.aab { "bundle" } else { "assemble" });
    if let Some(flavor) = job.gradle_flavor.as_deref().filter(|f| !f.is_empty()) {
        let mut chars = flavor.chars();
        name.extend(chars.next().into_iter().flat_map(char::to_uppercase));
        name.push_str(chars.as_str());
    }
    name + job.config_name()
}

pub fn build(ctx: &Ctx, job: &Job) -> Result<()> {
    let mut args = vec![task(job)];
    args.extend(base_args(job)?);
    let outcome = ctx.before(
        "build-task-args",
        Some(&job.project.dir),
        json!({"args": args}),
    )?;
    if let Some(changed) = outcome.args["args"].as_array() {
        args = changed.iter().filter_map(|a| a.as_str().map(Into::into)).collect();
    }
    execute(job, "Gradle build...", &args, false)
}

pub fn clean(job: &Job) -> Result<()> {
    let debug = Job { release: false, gradle_args: None, ..job.clone() };
    let mut args = vec!["clean".to_string()];
    args.extend(base_args(&debug)?);
    execute(job, "Gradle clean...", &args, false)
}

pub fn stop(job: &Job) -> Result<()> {
    execute(
        job,
        "Gradle stop services...",
        &["--stop".into(), "--quiet".into()],
        true,
    )
}

/// Builds the temporary project `dir` that turns a plugin's sources into an aar.
pub struct PluginBuild<'a> {
    pub plugin: &'a str,
    pub dir: &'a Path,
    pub project: Option<&'a crate::project::Project>,
    pub facts: Option<&'a Path>,
    pub gradle_path: Option<&'a str>,
    pub gradle_args: Option<&'a str>,
    pub hosted_in: Option<&'a Path>,
}

impl PluginBuild<'_> {
    pub fn run(&self) -> Result<()> {
        let mut command = run(wrapper(self.dir, self.gradle_path))
            .arg("-p")
            .arg(self.dir)
            .args(["assembleRelease", "-PtempBuild=true"])
            .cwd(self.dir);
        if let Some(project) = self.project {
            command = command
                .arg(format!("-PappPath={}", project.app_dir().display()))
                .arg(format!(
                    "-PappResourcesPath={}",
                    project.resources_dir().display()
                ));
        }
        if let Some(facts) = self.facts.filter(|f| f.exists()) {
            command = command.arg(format!("-Pnativescript.factsFile={}", facts.display()));
        }
        if let Some(args) = self.gradle_args {
            command = command.arg(args);
        }
        if ui::level_name() == "INFO" {
            command = command.arg("--quiet");
        }
        if let Some(host) = self.hosted_in
            && std::env::var_os("USER_PROJECT_PLATFORMS_ANDROID").is_none()
        {
            command = command.env("USER_PROJECT_PLATFORMS_ANDROID", host);
        }
        command
            .inherit()
            .map_err(|error| fail(format!("Failed to build plugin {} : \n{error}", self.plugin)))
    }
}
