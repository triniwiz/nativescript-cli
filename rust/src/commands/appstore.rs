use std::path::{Path, PathBuf};

use anyhow::Result;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use super::run::require_host;
use crate::apple_id::{Options, Session};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::ios::xcode;
use crate::native::prepare::{self, Mode};
use crate::native::{Job, Platform, build};
use crate::proc::run;
use crate::{fsx, ui};

const APP_PASSWORD: &str = "NS_APP_SPECIFIC_PASSWORD";

fn credentials(ctx: &Ctx) -> Result<(String, String)> {
    let user = match ctx.arg(0).filter(|a| !a.is_empty()) {
        Some(user) => user.into(),
        None => ui::prompt("Apple ID")?,
    };
    let password = match ctx.arg(1).filter(|a| !a.is_empty()) {
        Some(password) => password.into(),
        None => ui::password("Apple ID password")?,
    };
    Ok((user, password))
}

fn open_session(user: &str, password: &str, options: &Options) -> Result<Session> {
    let session = Session::open(user, password, options)?;
    if session.are_credentials_valid {
        return Ok(session);
    }
    Err(fail(format!(
        "Invalid username and password combination. Used '{user}' as the username."
    )))
}

pub fn login(ctx: &Ctx) -> Result<()> {
    let (user, password) = credentials(ctx)?;
    let session = open_session(&user, &password, &Options::default())?;
    ui::info(BASE64_STANDARD.encode(session.cookie()));
    Ok(())
}

pub fn list(ctx: &Ctx) -> Result<()> {
    require_host(Platform::Ios)?;
    let (user, password) = credentials(ctx)?;
    let options = Options { session: ctx.string("appleSessionBase64"), ..Default::default() };
    let apps = open_session(&user, &password, &options)?.apps()?;
    if apps.is_empty() {
        ui::info("Seems you don't have any applications yet.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> =
        apps.into_iter().map(|app| vec![app.name, app.bundle_id, String::new()]).collect();
    ui::info(ui::table(&["Application Name", "Bundle Identifier", "In Flight Version"], &rows));
    Ok(())
}

pub fn can_upload(_: &Ctx) -> Result<bool> {
    if !cfg!(target_os = "macos") {
        return Err(fail("iOS publishing is only available on macOS."));
    }
    Ok(true)
}

fn altool(app_password: Option<&str>) -> Result<PathBuf> {
    if xcode::major().is_none_or(|major| major < 14) {
        return Err(fail("Uploading to App Store Connect needs Xcode 14 or later."));
    }
    let developer = run("xcode-select").arg("-p").capture()?;
    let tool = Path::new(developer.trim()).join("usr/bin/altool");
    if !tool.exists() {
        return Err(fail(
            "altool not found on this machine - make sure your Xcode installation is not damaged.",
        ));
    }
    if app_password.is_none() {
        return Err(fail("An app-specific password is required from xCode versions 14 and above, Use the --appleApplicationSpecificPassword to supply it."));
    }
    Ok(tool)
}

fn build_ipa(ctx: &Ctx, provision: Option<&str>) -> Result<PathBuf> {
    let mut ctx = ctx.with(&ctx.command, vec![]);
    for name in ["release", "forAppstore"] {
        ctx.options.set(name, true.into());
    }
    match provision {
        Some(provision) => {
            ui::info(format!("Building .ipa with the selected mobile provision and/or certificate. {provision}"));
            ctx.options.set("provision", provision.into());
        }
        None => ui::info("No .ipa, mobile provision or certificate set. Perfect! Now we'll build .xcarchive and let Xcode pick the distribution certificate and provisioning profile for you when exporting .ipa for AppStore submission."),
    }
    let mut job = Job::new(&ctx, &ctx.project()?, Platform::Ios);
    job.watch = false;
    let prepared = prepare::prepare(&ctx, job, Mode::Once)?;
    let ipa = build::build(&ctx, &prepared.job)?;
    if provision.is_none() {
        ui::info(format!("Export at: {}", ipa.display()));
    }
    Ok(ipa)
}

pub fn upload(ctx: &Ctx) -> Result<()> {
    let app_password = ctx.string("appleApplicationSpecificPassword");
    let tool = altool(app_password)?;
    let given = ctx.string("ipa").map(fsx::absolute);
    if let Some(ipa) = &given
        && (!ipa.exists() || ipa.extension().is_none_or(|e| e != "ipa"))
    {
        return Err(fail(format!(
            "Cannot use specified ipa file {}. File either does not exist or is not an ipa file.",
            ipa.display()
        )));
    }
    let (user, password) = credentials(ctx)?;
    let options = Options {
        session: ctx.string("appleSessionBase64"),
        app_password,
        uploads: true,
    };
    open_session(&user, &password, &options)?;
    let provision = ctx.loose("provision").or_else(|| ctx.arg(2).map(Into::into));
    let ipa = match given {
        Some(ipa) => ipa,
        None => {
            if provision.is_none() {
                ui::warn("No mobile provision identifier set. A default mobile provision will be used. You can set one in app/App_Resources/iOS/build.xcconfig");
            }
            build_ipa(ctx, provision.as_deref())?
        }
    };
    let mut command = run(tool)
        .args(["--upload-app", "-t", "ios", "-f"])
        .arg(&ipa)
        .args(["-u", &user, "-p", &format!("@env:{APP_PASSWORD}"), "-k 100000"])
        .env(APP_PASSWORD, app_password.unwrap_or_default());
    if let Some(team) = ctx.loose("teamId").filter(|t| !t.is_empty()) {
        command = command.args(["--asc-provider", &team]);
    }
    if ui::enabled(ui::Level::Trace) {
        command = command.arg("--verbose");
    }
    command.inherit()
}
