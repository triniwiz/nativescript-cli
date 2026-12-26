use std::path::PathBuf;

use anyhow::Result;

use super::project::{pbxproj, resources_xcconfig};
use super::provision::{self, Kind};
use super::xcconfig;
use super::xcodeproj::{
    APP_EXTENSION, ManualSigning, Signing, WATCH_APP, WATCH_EXTENSION, XcodeProject,
};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::{Job, Platform};
use crate::ui;

const NESTED: [&str; 3] = [APP_EXTENSION, WATCH_APP, WATCH_EXTENSION];

/// Checks `--provision` and `--teamId`, listing what is available when they have no value.
pub fn validate_options(ctx: &Ctx, app_id: &str) -> Result<()> {
    let (provision, team) = (ctx.loose("provision"), ctx.loose("teamId"));
    if provision.is_some() && team.is_some() {
        return Err(fail("The options --provision and --teamId are mutually exclusive."));
    }
    if provision.is_some_and(|p| p.is_empty()) {
        provision::print_profiles(ctx, app_id);
        return Err(fail(
            "Please provide provisioning profile uuid or name with the --provision option.",
        ));
    }
    if team.is_some_and(|t| t.is_empty()) {
        provision::print_teams();
        return Err(fail("Please provide team id or team name with the --teamId options."));
    }
    Ok(())
}

fn extensions_dir(job: &Job) -> PathBuf {
    job.project.resources_dir().join("iOS/extensions")
}

/// The provisioning profile of each app extension, from `provisioning.json`.
pub fn extension_profiles(job: &Job) -> Vec<(String, String)> {
    fsx::try_json(&extensions_dir(job).join("provisioning.json"))
        .and_then(|json| json.as_object().cloned())
        .into_iter()
        .flatten()
        .filter_map(|(id, profile)| Some((id, profile.as_str()?.to_string())))
        .collect()
}

fn is_team(current: Option<&str>, wanted: &str) -> bool {
    current == Some(wanted)
        || current.is_some_and(|id| provision::team_ids_named(wanted).iter().any(|t| t == id))
}

fn is_profile(signing: &Option<Signing>, wanted: &str) -> bool {
    let Some(Signing::Manual(configurations)) = signing else {
        return false;
    };
    configurations
        .iter()
        .all(|c| c.uuid.as_deref() == Some(wanted) || c.name.as_deref() == Some(wanted))
}

/// Whether the project is signed differently from what the options ask for.
pub fn differs(job: &Job) -> bool {
    if job.provision.is_none() && job.team_id.is_none() {
        return false;
    }
    let project = pbxproj(job).and_then(|path| XcodeProject::open(&path));
    let Ok(project) = project else { return true };
    let signing = project.signing(&job.project.name);
    if job.provision.as_ref().is_some_and(|wanted| !is_profile(&signing, wanted)) {
        return true;
    }
    job.team_id.as_ref().is_some_and(|wanted| match &signing {
        Some(Signing::Automatic { team }) => !is_team(team.as_deref(), wanted),
        _ => true,
    })
}

pub fn manual(job: &Job, profile: &str) -> Result<ManualSigning> {
    let Some(found) = provision::pick(profile, &job.project.id("ios")) else {
        return Err(fail(format!(
            "Failed to find mobile provision with UUID or Name: {profile}"
        )));
    };
    let vendor = match job.platform {
        Platform::Ios => ("iPhone Developer", "iPhone Distribution"),
        _ => ("Apple Development", "Apple Distribution"),
    };
    let identity = if found.kind == Kind::Development { vendor.0 } else { vendor.1 };
    Ok(ManualSigning {
        team: found.team_ids.first().cloned(),
        uuid: Some(found.uuid),
        name: Some(found.name),
        identity: Some(identity.into()),
    })
}

pub fn from_provision(job: &Job, profile: &str) -> Result<()> {
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let app = &job.project.name;
    if is_profile(&project.signing(app), profile) {
        return Ok(());
    }
    let signing = manual(job, profile)?;
    project.sign_app_manually(app, &signing);
    for target in project.targets() {
        if NESTED.contains(&target.product_type.as_str()) {
            project.sign_manually(&target.id, &signing);
        }
    }
    let extensions = super::targets::folders(&extensions_dir(job));
    for (id, profile) in extension_profiles(job) {
        let name = id.rsplit('.').next().unwrap_or(&id);
        if extensions.iter().any(|e| e == name) {
            project.sign_app_manually(name, &manual(job, &profile)?);
        }
    }
    project.save()
}

pub fn from_team(job: &Job, team: Option<&str>) -> Result<()> {
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let app = &job.project.name;
    if let Some(Signing::Automatic { team: current }) = project.signing(app)
        && (current.as_deref() == team
            || team.is_some_and(|team| is_team(current.as_deref(), team)))
    {
        return Ok(());
    }
    let named = team.and_then(|team| provision::team_ids_named(team).into_iter().next());
    let team = named.as_deref().or(team);
    let extensions = super::targets::folders(&extensions_dir(job));
    for target in project.targets() {
        if target.name == *app
            || NESTED.contains(&target.product_type.as_str())
            || extensions.contains(&target.name)
        {
            project.sign_automatically(&target.id, team);
        }
    }
    project.save()
}

fn choose_team(job: &Job, teams: &[(String, String)]) -> Result<String> {
    let config = resources_xcconfig(job);
    if !ui::is_interactive() {
        let ids: Vec<&str> = teams.iter().map(|(id, _)| id.as_str()).collect();
        return Err(fail(format!(
            "Unable to determine default development team. Available development teams are: {}. Specify team in {} file in the following way: DEVELOPMENT_TEAM = <team id>",
            ids.join(","),
            fsx::relative(&job.project.dir, &config).display()
        )));
    }
    let remembered = std::fs::read_to_string(job.root.join("teamid")).unwrap_or_default();
    if let Some((id, _)) = teams.iter().find(|(id, _)| *id == remembered) {
        ui::info(format!("Team Id resolved from file: '{id}'."));
        return Ok(id.clone());
    }
    let choices: Vec<String> = teams.iter().map(|(id, name)| format!("{name} ({id})")).collect();
    let chosen = ui::select("Found multiple development teams, select one:", &choices)?;
    let id = teams[chosen].0.clone();
    let keep = ui::select(
        &format!("Do you want to make teamId: {id} a persistent choice for your app?"),
        &[
            "Yes, set the DEVELOPMENT_TEAM setting in build.xcconfig file.".into(),
            "Yes, persist the team id in platforms folder.".into(),
            "No, don't persist this setting.".into(),
        ],
    )?;
    match keep {
        0 => {
            let text = std::fs::read_to_string(&config).unwrap_or_default();
            fsx::write(&config, format!("{text}\nDEVELOPMENT_TEAM = {id}\n"))?;
        }
        1 => fsx::write(&job.root.join("teamid"), &id)?,
        _ => {}
    }
    Ok(id)
}

fn development_team(job: &Job) -> Result<Option<String>> {
    let configured = xcconfig::value(&resources_xcconfig(job), "DEVELOPMENT_TEAM");
    let given = job.team_id.clone().filter(|t| !t.is_empty());
    if let Some(team) = given.or(configured.filter(|t| !t.is_empty())) {
        return Ok(Some(team));
    }
    ui::warn("Xcode requires a team id to be specified when building for device.");
    ui::warn("You can specify the team id by setting the DEVELOPMENT_TEAM setting in build.xcconfig file located in App_Resources folder of your app, or by using the --teamId option when calling run, debug or livesync commands.");
    let teams = provision::teams();
    match &teams[..] {
        [] => Ok(None),
        [(id, name)] => {
            ui::warn(format!(
                "Found and using the following development team installed on your system: {name} ({id})"
            ));
            Ok(Some(id.clone()))
        }
        teams => choose_team(job, teams).map(Some),
    }
}

/// Makes sure the project can be signed before a device build starts.
pub fn for_device(job: &Job) -> Result<()> {
    let config = resources_xcconfig(job);
    let has_profile = xcconfig::value(&config, "PROVISIONING_PROFILE").is_some_and(|v| !v.is_empty());
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let is_manual = matches!(project.signing(&job.project.name), Some(Signing::Manual(_)));
    if has_profile && !is_manual {
        let mut names = super::targets::folders(&extensions_dir(job));
        names.push(job.project.name.clone());
        for name in names {
            project.sign_app_manually(&name, &ManualSigning::default());
        }
        return project.save();
    }
    if job.provision.is_some() || (is_manual && job.team_id.is_none()) {
        return Ok(());
    }
    from_team(job, development_team(job)?.as_deref())
}
