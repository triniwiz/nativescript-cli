use anyhow::Result;

use crate::ctx::Ctx;
use crate::packages::{installed_version, semver};
use crate::plugins;
use crate::ui::{self, Status};

#[derive(Debug, PartialEq)]
struct Component {
    name: String,
    current: Option<String>,
    latest: String,
}

fn components(ctx: &Ctx, platform: Option<&str>) -> Result<Vec<Component>> {
    let mut found = vec![("nativescript".to_string(), Some(ctx.version().to_string()))];
    if let Ok(project) = ctx.project() {
        let core: Vec<(String, String)> = ["tns-core-modules", "@nativescript/core"]
            .into_iter()
            .filter(|name| !project.package["dependencies"][name].is_null())
            .map(|name| (name.to_string(), name.to_string()))
            .collect();
        if core.iter().any(|(n, _)| installed_version(n, &project.dir).is_none()) {
            plugins::ensure_installed(ctx, &project)?;
        }
        for (name, _) in core {
            if let Some(version) = installed_version(&name, &project.dir) {
                found.push((name, Some(version)));
            }
        }
        for platform in ["ios", "android"].into_iter().filter(|p| platform.is_none_or(|only| only == *p)) {
            let runtime = project.runtime(platform);
            found.push((runtime.name, runtime.version));
        }
    }
    let manager = ctx.packages();
    std::thread::scope(|scope| {
        let lookups: Vec<_> = found
            .into_iter()
            .map(|(name, current)| {
                scope.spawn(move || {
                    let latest = manager.latest_version(&name)?;
                    Ok(Component { name, current, latest })
                })
            })
            .collect();
        lookups.into_iter().map(|l| l.join().expect("lookups do not panic")).collect()
    })
}

pub fn run(ctx: &Ctx) -> Result<()> {
    print(ctx, None);
    Ok(())
}

pub fn print(ctx: &Ctx, platform: Option<&str>) {
    let status = Status { silent: false };
    let text = "Getting NativeScript components versions information...";
    let spinner = status.spin(text);
    let components = components(ctx, platform).unwrap_or_else(|error| {
        ctx.trace_error("Error while trying to get component information.", &error);
        vec![]
    });
    drop(spinner);
    status.succeed(text);
    type Report = fn(&Status, &str);
    let lines: Vec<(String, Report)> = components
        .into_iter()
        .map(|Component { name, current, latest }| match current {
            Some(current) if semver::satisfies(&latest, &current) => (
                format!("Component {name} has {current} version and is up to date."),
                Status::succeed as Report,
            ),
            Some(current) => (
                format!("Update available for component {name}. Your current version is {current} and the latest available version is {latest}."),
                Status::warn as Report,
            ),
            None => (format!("Component {name} is not installed."), Status::fail as Report),
        })
        .collect();
    if !ui::is_interactive() {
        lines.iter().for_each(|(message, _)| ui::info(message));
    }
    lines.iter().for_each(|(message, report)| report(&status, message));
}
