use anyhow::Result;

use super::build::{AAB, RELEASE, check_signing, platform_argument, require_keys};
use crate::ctx::Ctx;
use crate::devices::{Devices, Launch, Search};
use crate::errors::{fail, fail_with_help};
use crate::native::{ALL, Platform};
use crate::run::{self, debug, install, tvos};
use crate::{doctor, migrate};

const NO_SUBCOMMAND: &str = "The input is not valid sub-command for 'run' command.";

/// The platform in the command's name; none for all of them.
pub fn platform_of(ctx: &Ctx) -> Option<Platform> {
    match ctx.command.rsplit('|').next()? {
        "vision" => Some(Platform::Visionos),
        name => Platform::parse(name),
    }
}

fn run_platform(ctx: &Ctx) -> Option<Platform> {
    platform_of(ctx).or((!cfg!(target_os = "macos")).then_some(Platform::Android))
}

pub fn require_host(platform: Platform) -> Result<()> {
    if platform.is_supported_here() {
        return Ok(());
    }
    Err(fail(format!(
        "Applications for platform {} can not be built on this OS",
        platform.title()
    )))
}

fn check_migration(ctx: &Ctx, platforms: &[Platform]) -> Result<()> {
    if ctx.flag("force") {
        return Ok(());
    }
    let project = ctx.project()?;
    platforms.iter().try_for_each(|p| migrate::validate(ctx, &project, p.name()))
}

pub fn can_run(ctx: &Ctx) -> Result<bool> {
    let platform = run_platform(ctx);
    if let Some(platform) = platform {
        require_host(platform)?;
    }
    if !ctx.args.is_empty() {
        return Err(fail_with_help(NO_SUBCOMMAND));
    }
    let project = ctx.project()?;
    let Some(platform) = platform else {
        check_migration(ctx, &[Platform::Android, Platform::Ios])?;
        for platform in ALL {
            doctor::require_for(ctx, &project, platform)?;
        }
        return Ok(true);
    };
    check_migration(ctx, &[platform])?;
    doctor::require_for(ctx, &project, platform)?;
    if platform == Platform::Android {
        require_keys(ctx, &[RELEASE, AAB])?;
    }
    check_signing(ctx, platform)?;
    Ok(true)
}

pub fn run(ctx: &Ctx) -> Result<()> {
    let platform = run_platform(ctx);
    if platform == Some(Platform::Tvos) && tvos::run_directly(ctx)? {
        return Ok(());
    }
    run::run(ctx, platform, None)
}

fn is_valid_timeout(timeout: Option<&str>) -> bool {
    timeout.is_none_or(|t| t.is_empty() || t.trim_start().starts_with(|c: char| c.is_ascii_digit()))
}

pub fn can_debug(ctx: &Ctx) -> Result<bool> {
    let platform = platform_of(ctx).unwrap_or(Platform::Ios);
    require_host(platform)?;
    if platform.is_apple() && !is_valid_timeout(ctx.string("timeout")) {
        return Err(fail(
            "Timeout option specifies the seconds NativeScript CLI will wait to find the inspector socket port from device's logs. Must be a number.",
        ));
    }
    check_migration(ctx, &[platform])?;
    if ctx.flag("release") {
        return Err(fail_with_help("--release flag is not applicable to this command."));
    }
    doctor::require_for(ctx, &ctx.project()?, platform)?;
    check_signing(ctx, platform)?;
    if platform == Platform::Android {
        require_keys(ctx, &[AAB])?;
    }
    Ok(true)
}

pub fn debug(ctx: &Ctx) -> Result<()> {
    let platform = platform_of(ctx);
    let search = Search { platform, start_emulator: true, ..Search::by_options(ctx) };
    let device =
        Devices::find(ctx, search)?.pick(ctx.flag("forDevice"), ctx.flag("emulator"))?;
    if !ctx.flag("start") {
        return run::run(ctx, platform, Some(device));
    }
    let project = ctx.project()?;
    let launch = Launch {
        app: project.id(device.platform().name()),
        project: Some(project.name.clone()),
        ..Default::default()
    };
    debug::open(ctx, &device, &launch, true)?;
    loop {
        std::thread::park();
    }
}

pub fn can_deploy(ctx: &Ctx) -> Result<bool> {
    if ctx.args.is_empty() {
        return Ok(false);
    }
    let platform = platform_argument(ctx)?;
    check_migration(ctx, &[platform])?;
    if platform == Platform::Android {
        require_keys(ctx, &[RELEASE, AAB])?;
    }
    doctor::require_for(ctx, &ctx.project()?, platform)?;
    check_signing(ctx, platform)?;
    Ok(true)
}

pub fn deploy(ctx: &Ctx) -> Result<()> {
    install::deploy(ctx, &run::find_devices(ctx, Some(platform_argument(ctx)?))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_have_to_be_numbers() {
        assert!(is_valid_timeout(None) && is_valid_timeout(Some("0")));
        assert!(is_valid_timeout(Some("90")) && !is_valid_timeout(Some("soon")));
    }
}
