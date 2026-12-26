use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::ctx::Ctx;
use crate::errors::fail_with_help;
use crate::fsx;
use crate::proc::run as exec;
use crate::settings::home;
use crate::ui;

const FORMATS: [&str; 3] = ["modules", "global", "moduleGlobalCompat"];

pub fn can_run(ctx: &Ctx) -> Result<bool> {
    match ctx.arg(0).map(str::to_lowercase).as_deref() {
        Some("android" | "ios") => Ok(true),
        Some(_) => Err(fail_with_help(format!(
            "Typings can be generated for android and ios, not '{}'.",
            ctx.args[0]
        ))),
        None => Err(fail_with_help("You need to provide all the required parameters.\nSpecify the platform to generate typings for.")),
    }
}

fn format(ctx: &Ctx) -> Result<&'static str> {
    let requested = ctx
        .string("format")
        .map(String::from)
        .or_else(|| std::env::var("NS_TYPESCRIPT_DECLARATIONS_FORMAT").ok())
        .or_else(|| std::env::var("TNS_TYPESCRIPT_DECLARATIONS_FORMAT").ok())
        .unwrap_or_else(|| "modules".into());
    FORMATS
        .into_iter()
        .find(|f| f.eq_ignore_ascii_case(&requested))
        .ok_or_else(|| {
            fail_with_help(format!(
                "--format takes {}, not '{requested}'.",
                FORMATS.join(", ")
            ))
        })
}

fn this_cli(ctx: &Ctx, args: &[&str]) -> Result<crate::proc::Run> {
    let mut command = exec(std::env::current_exe()?).args(args).cwd(ctx.project()?.dir);
    for (option, flag) in [("config", "--config"), ("profileDir", "--profile-dir")] {
        if let Some(value) = ctx.string(option) {
            command = command.args([flag, value]);
        }
    }
    Ok(command)
}

fn build(ctx: &Ctx, platform: &str, output: &Path, format: &str) -> Result<()> {
    fsx::ensure_dir(output)?;
    this_cli(ctx, &["build", platform])?
        .env("TNS_TYPESCRIPT_DECLARATIONS_PATH", output)
        .env("NS_TYPESCRIPT_DECLARATIONS_FORMAT", format)
        .inherit()
}

#[derive(Debug, PartialEq)]
struct Cached {
    group: String,
    artifact: String,
    version: String,
    file: String,
    path: PathBuf,
}

fn cached(root: &Path, target: &str) -> Vec<Cached> {
    let mut dir = root.to_path_buf();
    dir.extend(target.split(':'));
    let mut found: Vec<Cached> = fsx::files(&dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jar" || e == "aar"))
        .filter_map(|path| {
            let parts: Vec<String> = path
                .strip_prefix(root)
                .ok()?
                .iter()
                .map(|p| p.to_string_lossy().into())
                .collect();
            let [group, artifact, version, _, file] = parts.try_into().ok()?;
            Some(Cached { group, artifact, version, file, path })
        })
        .collect();
    let numbers = |version: &str| -> Vec<u64> {
        version
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse().ok())
            .collect()
    };
    found.sort_by_key(|c| (c.artifact.clone(), numbers(&c.version)));
    found
}

fn pick(target: &str) -> Result<Vec<PathBuf>> {
    let gradle = std::env::var_os("GRADLE_USER_HOME")
        .map_or_else(|| home().join(".gradle"), PathBuf::from);
    let root = gradle.join("caches/modules-2/files-2.1");
    if !root.exists() {
        ui::warn("No gradle files found");
        return Ok(vec![]);
    }
    let items = cached(&root, target);
    if items.is_empty() {
        ui::warn("No files found");
        return Ok(vec![]);
    }
    let labels: Vec<String> = items
        .iter()
        .map(|i| format!("{}:{}:{} - {}", i.group, i.artifact, i.version, i.file))
        .collect();
    let message = format!("Select dependencies to generate typings for ({target})");
    Ok(ui::multi_select(&message, &labels)?
        .into_iter()
        .map(|i| items[i].path.clone())
        .collect())
}

fn write_entries(output: &Path, format: &str) -> Result<()> {
    let names = fsx::list(output);
    let typings = |prefix: &str| -> Vec<&String> {
        names
            .iter()
            .filter(|n| n.starts_with(prefix) && n.ends_with(".d.ts"))
            .collect()
    };
    let references = |files: Vec<&str>| -> String {
        files
            .iter()
            .map(|f| format!("/// <reference path=\"./{f}\" />\n"))
            .collect()
    };
    let remove = |files: Vec<&String>| -> Result<()> {
        files.into_iter().try_for_each(|f| fsx::remove(&output.join(f)))
    };
    let entry = output.join("android.d.ts");
    match format {
        "modules" => {
            remove(typings("global!"))?;
            remove(typings("android!"))?;
            fsx::remove(&output.join("globals.d.ts"))?;
            fsx::remove(&entry)
        }
        "global" => {
            remove(typings("global!"))?;
            fsx::remove(&output.join("globals.d.ts"))?;
            fsx::write(
                &entry,
                references(typings("android!").into_iter().map(String::as_str).collect()),
            )
        }
        _ => {
            fsx::write(&entry, references(vec!["globals.d.ts"]))?;
            for name in typings("global!") {
                let alias = format!("android!{}", &name["global!".len()..]);
                fsx::write(&output.join(alias), references(vec![name]))?;
            }
            Ok(())
        }
    }
}

fn android(ctx: &Ctx, format: &str) -> Result<bool> {
    let project = ctx.project()?;
    let output = project.dir.join("typings/android");
    let targets = &ctx.args[1..];
    let mut files: Vec<PathBuf> = vec![];
    for option in ["jar", "aar"] {
        let given = ctx.list(option);
        if given.is_empty() && ctx.options.get(option).is_some_and(|v| !v.is_null()) {
            return Err(fail_with_help(format!(
                "--{option} needs the path of at least one file."
            )));
        }
        files.extend(given.iter().map(fsx::absolute));
    }
    if targets.is_empty() && files.is_empty() {
        build(ctx, "android", &output, format)?;
        let per_library = fsx::list(&output)
            .iter()
            .any(|n| n.starts_with("ns!") || n.starts_with("android!"));
        if !per_library {
            ui::warn("This Android runtime writes the platform's typings only, in the global form (android.d.ts). @nativescript/android 9.2 and later write them for every native dependency, in the form --format picks.");
        }
        return Ok(true);
    }
    if let Some(missing) = files.iter().find(|f| !f.exists()) {
        return Err(fail_with_help(format!(
            "'{}' was given to --jar or --aar but is not a file. Those options take every value after them, so put the platform and Gradle dependencies before them.",
            missing.display()
        )));
    }
    for target in targets {
        match pick(target) {
            Ok(picked) => files.extend(picked),
            Err(error) => ctx.trace_error(&format!("Unable to resolve {target}."), &error),
        }
    }
    if files.is_empty() {
        ui::warn("None of the given Gradle dependencies resolved to a .jar or .aar file.");
        return Ok(false);
    }
    fsx::ensure_dir(&output)?;
    let generator = project.platforms_dir.join("android/build-tools/dts-generator.jar");
    if !generator.exists() {
        ui::warn("No platforms folder found, preparing project now...");
        this_cli(ctx, &["prepare", "android"])?.inherit()?;
    }
    let help = exec("java")
        .arg("-jar")
        .arg(&generator)
        .arg("--help")
        .cwd(std::env::temp_dir())
        .try_capture()?;
    let per_library = (help.stdout + &help.stderr).contains("--ns-native-modules");
    if !per_library && format != "global" {
        ui::warn("This dts-generator writes the global form only (android.d.ts). @nativescript/android 9.2 and later ship one that writes ns:native modules.");
    }
    let dashes = if per_library { "--" } else { "-" };
    let mut command = exec("java")
        .arg("-jar")
        .arg(&generator)
        .arg(format!("{dashes}input"))
        .args(&files)
        .arg(format!("{dashes}output"))
        .arg(&output);
    if per_library {
        if format != "global" {
            command = command.arg("--ns-native-modules");
        }
        command = command.arg("--per-library");
    }
    command.inherit()?;
    if per_library {
        write_entries(&output, format)?;
    }
    Ok(true)
}

fn ios(ctx: &Ctx, format: &str) -> Result<()> {
    if ctx.string("filter").is_some() {
        ui::warn("--filter flag is not supported yet.");
    }
    let output = ctx.project()?.dir.join("typings/ios");
    build(ctx, "ios", &output, format)?;
    let modules = fsx::list(&output)
        .iter()
        .any(|arch| output.join(arch).join("index.d.ts").exists());
    if format != "global" && !modules {
        ui::warn("This iOS runtime writes the global form only (objc!<Module>.d.ts). @nativescript/ios 9.2 and later write ns:native modules, in the form --format picks.");
    }
    Ok(())
}

pub fn run(ctx: &Ctx) -> Result<()> {
    let for_android = ctx.arg(0).is_some_and(|p| p.eq_ignore_ascii_case("android"));
    if !for_android && ctx.args.len() > 1 {
        return Err(fail_with_help(
            "Gradle dependencies can only be given when generating Android typings.",
        ));
    }
    let format = format(ctx)?;
    let generated = if for_android {
        android(ctx, format)?
    } else {
        ios(ctx, format)?;
        true
    };
    let mut folder = "./typings".to_string();
    if let Some(to) = ctx.string("copyTo") {
        fsx::copy(&ctx.project()?.dir.join("typings"), &fsx::absolute(to))?;
        folder = to.into();
    }
    if generated {
        ui::info(format!(
            "Typings have been generated in the following directory: {folder}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_artifacts_sort_by_version() {
        let root = tempfile::tempdir().unwrap();
        for version in ["1.10.0", "1.9.0"] {
            let file = format!("com.x/lib/{version}/abc/lib-{version}.aar");
            fsx::write(&root.path().join(file), "").unwrap();
        }
        fsx::write(&root.path().join("com.x/lib/1.9.0/abc/lib.pom"), "").unwrap();
        let versions: Vec<String> = cached(root.path(), "com.x:lib")
            .into_iter()
            .map(|c| c.version)
            .collect();
        assert_eq!(versions, ["1.9.0", "1.10.0"]);
    }

    #[test]
    fn the_format_decides_which_entries_stay() {
        let dir = tempfile::tempdir().unwrap();
        let fill = || {
            for name in ["android!a.d.ts", "global!a.d.ts", "globals.d.ts", "ns!a.d.ts"] {
                fsx::write(&dir.path().join(name), "").unwrap();
            }
        };
        fill();
        write_entries(dir.path(), "global").unwrap();
        assert_eq!(fsx::list(dir.path()), ["android!a.d.ts", "android.d.ts", "ns!a.d.ts"]);
        fill();
        write_entries(dir.path(), "modules").unwrap();
        assert_eq!(fsx::list(dir.path()), ["ns!a.d.ts"]);
    }
}
