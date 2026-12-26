use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::Regex;

use super::project::{derived_data, output_dir, resources_xcconfig};
use super::{provision, signing, spm, watch, xcconfig};
use crate::errors::fail;
use crate::fsx;
use crate::native::{Job, Platform};
use crate::packages::semver;
use crate::proc::run;
use crate::ui;

/// The arguments that say which project to build and how to open it.
pub fn project_args(job: &Job) -> Vec<String> {
    let name = &job.project.name;
    let workspace = job.root.join(format!("{name}.xcworkspace"));
    let opened = match workspace.exists() {
        true => ("-workspace", workspace),
        false => ("-project", job.root.join(format!("{name}.xcodeproj"))),
    };
    let mut args = vec![
        opened.0.into(),
        opened.1.display().to_string(),
        "-scheme".into(),
        name.clone(),
        "-skipPackagePluginValidation".into(),
        "-skipMacroValidation".into(),
    ];
    if job.hosted {
        args.push("-derivedDataPath".into());
        args.push(derived_data(job).display().to_string());
    }
    if let Ok(provider) = std::env::var("NS_PACKAGE_AUTHORIZATION_PROVIDER")
        && !provider.is_empty()
    {
        args.push("-packageAuthorizationProvider".into());
        args.push(provider);
    }
    let config = resources_xcconfig(job);
    let configured = |key: &str| xcconfig::value(&config, key).filter(|v| !v.is_empty());
    let explicit_modules = configured("SWIFT_ENABLE_EXPLICIT_MODULES")
        .or_else(|| spm::uses_macros(job).then(|| "NO".into()));
    for (key, value) in [
        ("SWIFT_ENABLE_EXPLICIT_MODULES", explicit_modules),
        ("NS_SWIFTUI_BOOT", configured("NS_SWIFTUI_BOOT")),
        ("DEVELOPMENT_TEAM", configured("DEVELOPMENT_TEAM")),
    ] {
        args.extend(value.map(|value| format!("{key}={value}")));
    }
    args
}

fn quiet() -> Option<String> {
    (ui::level_name() == "INFO").then(|| "-quiet".into())
}

fn archives(job: &Job) -> bool {
    job.release || job.for_app_store || job.provision.is_some() || job.icloud_environment.is_some()
}

/// `generic/platform=X`, or the device being built for.
fn destination(job: &Job, simulator: bool) -> String {
    let platform = format!(
        "{}{}",
        job.platform.title(),
        if simulator { " Simulator" } else { "" }
    );
    match &job.build_for {
        Some(id) if job.platform != Platform::Ios => format!("generic/platform={platform},id={id}"),
        Some(id) if simulator || !archives(job) => format!("platform={platform},id={id}"),
        _ => format!("generic/platform={platform}"),
    }
}

fn architectures(job: &Job, simulator: bool) -> Vec<String> {
    match job.platform {
        Platform::Ios if simulator && job.build_for.is_none() => vec!["ONLY_ACTIVE_ARCH=NO".into()],
        Platform::Ios => vec![],
        _ => vec!["ONLY_ACTIVE_ARCH=YES".into(), "EXCLUDED_ARCHS=x86_64".into()],
    }
}

fn simulator_args(job: &Job) -> Vec<String> {
    let mut args = architectures(job, true);
    args.push(match watch::exists(job) {
        true => "CODE_SIGNING_ALLOWED=NO".into(),
        false => "CODE_SIGN_IDENTITY=".into(),
    });
    args.extend(["-destination".into(), destination(job, true)]);
    args.extend(["build".into(), "-configuration".into(), job.config_name().into()]);
    args.extend(quiet());
    args.extend(project_args(job));
    args
}

fn mac_args(job: &Job) -> Vec<String> {
    let mut destination = "platform=macOS,arch=arm64,variant=Designed for iPad".to_string();
    if let Some(id) = &job.build_for {
        destination.push_str(&format!(",id={id}"));
    }
    let mut args: Vec<String> = [
        "-destination",
        &destination,
        "build",
        "-configuration",
        job.config_name(),
        "-allowProvisioningUpdates",
        "-allowProvisioningDeviceRegistration",
    ]
    .map(String::from)
    .into();
    args.extend(project_args(job));
    let products = output_dir(job);
    let products = products.parent().unwrap_or(&products);
    args.push(format!("BUILD_DIR={}", products.display()));
    args.extend(quiet());
    args
}

fn device_args(job: &Job) -> Result<Vec<String>> {
    let mut args = vec!["-destination".into(), destination(job, false)];
    match archives(job) {
        true => args.extend([
            "archive".into(),
            "-archivePath".into(),
            archive(job).display().to_string(),
        ]),
        false => args.push("build".into()),
    }
    args.extend(["-configuration".into(), job.config_name().into()]);
    args.push("-allowProvisioningUpdates".into());
    args.extend(project_args(job));
    args.extend(architectures(job, false));
    args.extend(quiet());
    let identity = match (job.platform, &job.provision) {
        (Platform::Visionos, _) if job.release => Some("Apple Distribution".into()),
        (Platform::Tvos, Some(profile)) => signing::manual(job, profile)?.identity,
        (Platform::Visionos | Platform::Tvos, _) => Some("Apple Development".into()),
        _ => None,
    };
    args.extend(identity.map(|identity| format!("CODE_SIGN_IDENTITY={identity}")));
    Ok(args)
}

fn archive(job: &Job) -> PathBuf {
    output_dir(job).join(format!("{}.xcarchive", job.project.name))
}

fn xcodebuild(job: &Job, args: &[String]) -> Result<()> {
    ui::info("Xcode build...");
    match run("xcodebuild").args(args).cwd(&job.root).status()? {
        0 => Ok(()),
        code => Err(fail(format!("Command xcodebuild failed with exit code {code}"))),
    }
}

/// Copies a build result to `build/<Config>-<sdk>`, where it was before derived data moved.
fn copy_to_old_place(job: &Job, artifact: &Path) {
    let folder = output_dir(job);
    let target = job.root.join("build").join(folder.file_name().unwrap_or_default());
    let copied = fsx::remove(&target.join(artifact.file_name().unwrap_or_default()))
        .and_then(|()| fsx::ensure_dir(&target))
        .and_then(|()| run("cp").arg("-cR").arg(artifact).arg(&target).capture());
    if let Err(error) = copied {
        ui::warn(format!(
            "Unable to copy {} to {}: {error:#}",
            artifact.display(),
            target.display()
        ));
    }
}

/// Zips a development build up as an `.ipa`, without archiving it first.
fn package_ipa(job: &Job) -> Result<PathBuf> {
    let output = output_dir(job);
    let name = &job.project.name;
    let ipa = output.join(format!("{name}.ipa"));
    let staging = output.join("ipa-staging");
    fsx::remove(&staging)?;
    fsx::remove(&ipa)?;
    let payload = staging.join("Payload");
    fsx::ensure_dir(&payload)?;
    let packed = run("cp")
        .arg("-cR")
        .arg(output.join(format!("{name}.app")))
        .arg(&payload)
        .capture()
        .and_then(|_| {
            run("ditto")
                .args(["-c", "-k", "--norsrc", "--zlibCompressionLevel", "0", "--keepParent"])
                .args([&payload, &ipa])
                .capture()
        });
    fsx::remove(&staging)?;
    packed.map(|_| ipa)
}

fn export_options(job: &Job) -> Result<plist::Dictionary> {
    let mut options = plist::Dictionary::new();
    let mut set = |key: &str, value: plist::Value| drop(options.insert(key.into(), value));
    if job.for_app_store {
        if let Some(team) = job.team_id.as_deref().filter(|t| !t.is_empty()) {
            set("teamID", team.into());
        }
        if job.provision.is_some() {
            set("signingStyle", "manual".into());
        }
        set("method", "app-store-connect".into());
        set("uploadSymbols", false.into());
    } else {
        let app = format!("{}.app", job.project.name);
        let embedded = archive(job)
            .join("Products/Applications")
            .join(app)
            .join("embedded.mobileprovision");
        let Some(profile) = provision::Profile::read(&embedded) else {
            return Err(fail(format!(
                "Unable to read the provisioning profile at {}",
                embedded.display()
            )));
        };
        set("method", profile.kind.export_method().into());
        if let Some(environment) = &job.icloud_environment {
            set("iCloudContainerEnvironment", environment.as_str().into());
        }
    }
    set("uploadBitcode", false.into());
    set("compileBitcode", false.into());
    if let Some(profile) = &job.provision {
        let mut profiles = plist::Dictionary::new();
        profiles.insert(job.project.id("ios"), profile.as_str().into());
        for (id, profile) in signing::extension_profiles(job) {
            profiles.insert(id, profile.into());
        }
        set("provisioningProfiles", profiles.into());
    }
    Ok(options)
}

fn export(job: &Job) -> Result<PathBuf> {
    let options = tempfile::Builder::new().prefix("export-").suffix(".plist").tempfile()?;
    super::plists::write(options.path(), &export_options(job)?)?;
    let folder = output_dir(job);
    let mut args: Vec<String> = [
        "-exportArchive",
        "-archivePath",
        &archive(job).to_string_lossy(),
        "-exportPath",
        &folder.to_string_lossy(),
        "-exportOptionsPlist",
        &options.path().to_string_lossy(),
    ]
    .map(String::from)
    .into();
    if job.for_app_store && job.provision.is_none() {
        args.push("-allowProvisioningUpdates".into());
    }
    xcodebuild(job, &args)?;
    Ok(folder.join(format!("{}.ipa", job.project.name)))
}

/// Runtimes before 9.1.1 stop at launch when an iPad app runs on a Mac.
fn runs_on_mac(version: &str) -> bool {
    let next = Regex::new(r"^\d+\.\d+\.\d+-next\.(\d{4}-\d{2}-\d{2})-(\d+)$").unwrap();
    if let Some(parts) = next.captures(version) {
        let build = parts[2].parse::<u64>().unwrap_or(0);
        return (&parts[1], build) >= ("2026-11-11", 43_080_423_883);
    }
    !semver::valid(version) || semver::gte(version, "9.1.1")
}

pub fn build(job: &Job) -> Result<()> {
    if job.for_mac {
        let version = job.project.runtime("ios").version.unwrap_or_default();
        if !runs_on_mac(&version) {
            ui::warn(format!("@nativescript/ios {version} stops at launch on a Mac. Use @nativescript/ios 9.1.1 or later, or @nativescript/ios@next."));
        }
        if job.icloud_environment.is_some() {
            ui::warn("--i-cloud-container-environment has no effect when building for the Mac: it is applied when exporting an archive, and Mac builds aren't archived.");
        }
        signing::for_device(job)?;
        return xcodebuild(job, &mac_args(job));
    }
    if !job.for_device && !job.for_app_store {
        xcodebuild(job, &simulator_args(job))?;
        let app = output_dir(job).join(format!("{}.app", job.project.name));
        copy_to_old_place(job, &app);
        return Ok(());
    }
    if job.for_device {
        signing::for_device(job)?;
    }
    xcodebuild(job, &device_args(job)?)?;
    let ipa = match archives(job) {
        true => export(job)?,
        false => package_ipa(job)?,
    };
    copy_to_old_place(job, &ipa);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_support_starts_with_a_runtime() {
        assert!(runs_on_mac("9.1.1") && runs_on_mac("file:x.tgz"));
        assert!(!runs_on_mac("9.1.0"));
        assert!(!runs_on_mac("9.1.0-next.2026-11-10-99999999999"));
        assert!(runs_on_mac("9.1.0-next.2026-11-12-1"));
    }
}
