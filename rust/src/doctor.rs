use std::path::PathBuf;

use anyhow::Result;
use include_dir::{Dir, include_dir};
use regex::Regex;
use serde_json::{Value, json};

use crate::android::tools::{self, Tools};
use crate::commands::info;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::ios::xcode;
use crate::native::Platform;
use crate::packages::semver;
use crate::proc::{exists, run};
use crate::project::Project;
use crate::settings::home;
use crate::ui::{self, Status};

static PODS_CHECK: Dir = include_dir!("$CARGO_MANIFEST_DIR/assets/cocoapods-check");
const MIN_XCODE: u64 = 10;
const MIN_PODS: &str = "1.0.0";
const ANDROID_SDK_DOCS: &str = "http://developer.android.com/sdk/index.html#Requirements";

/// One thing that was checked, with advice when it is a problem.
#[derive(Debug, Clone, PartialEq)]
struct Finding {
    message: String,
    advice: Option<String>,
}

impl Finding {
    fn check(ok: bool, good: impl Into<String>, bad: &str, advice: impl Into<String>) -> Self {
        match ok {
            true => Self {
                message: good.into(),
                advice: None,
            },
            false => Self {
                message: format!("WARNING: {bad}"),
                advice: Some(advice.into()),
            },
        }
    }

    fn problems(found: Vec<tools::Problem>, good: &str) -> Vec<Self> {
        if found.is_empty() {
            return vec![Self::check(true, good, "", "")];
        }
        found
            .into_iter()
            .map(|p| Self {
                message: p.warning,
                advice: Some(p.advice),
            })
            .collect()
    }

    fn to_json(&self) -> Value {
        json!({
            "message": self.message,
            "additionalInformation": self.advice,
            "type": if self.advice.is_some() { "warning" } else { "info" },
        })
    }
}

fn version_in(text: &str) -> Option<String> {
    let version = Regex::new(r"(\d+)\.(\d+)\.*([\w-]*)").unwrap();
    version.find(text).map(|m| m.as_str().to_string())
}

fn android(project: Option<&Project>) -> Vec<Finding> {
    let (adb, emulator, javac) = std::thread::scope(|scope| {
        let adb = scope.spawn(|| {
            let adb = tools::adb();
            let output = adb.is_absolute().then(|| run(adb).arg("version").try_capture())?;
            version_in(&output.ok()?.stdout)
        });
        let emulator = scope.spawn(|| {
            run(tools::emulator())
                .arg("-help")
                .try_capture()
                .is_ok_and(|o| o.stdout.contains("usage: emulator"))
        });
        let javac = tools::java_compiler_version();
        (adb.join().unwrap_or(None), emulator.join().unwrap_or(false), javac)
    });
    let mut found = Finding::problems(
        tools::home_problem().into_iter().collect(),
        "Your ANDROID_HOME environment variable is set and points to correct directory.",
    );
    found.push(Finding::check(
        adb.is_some(),
        "Your adb from the Android SDK is correctly installed.",
        "adb from the Android SDK is not installed or is not configured properly. ",
        format!("For Android-related operations, the NativeScript CLI will use a built-in version of adb.\nTo avoid possible issues with the native Android emulator, Genymotion or connected\nAndroid devices, verify that you have installed the latest Android SDK and\nits dependencies as described in {ANDROID_SDK_DOCS}"),
    ));
    found.push(Finding::check(
        emulator,
        "The Android SDK is installed.",
        "The Android SDK is not installed or is not configured properly.",
        format!("You will not be able to run your apps in the native emulator. To be able to run apps\nin the native Android emulator, verify that you have installed the latest Android SDK \nand its dependencies as described in {ANDROID_SDK_DOCS}"),
    ));
    found.extend(Finding::problems(
        Tools::detect(project).problems(),
        "A compatible Android SDK for compilation is found.",
    ));
    found.extend(Finding::problems(
        tools::java_problem(javac.as_deref()).into_iter().collect(),
        "Javac is installed and is configured properly.",
    ));
    found.push(Finding::check(
        javac.is_some(),
        "The Java Development Kit (JDK) is installed and is configured properly.",
        "The Java Development Kit (JDK) is not installed or is not configured properly.",
        "You will not be able to work with the Android SDK and you might not be able\nto perform some Android-related operations. To ensure that you can develop and\ntest your apps for Android, verify that you have installed the JDK as\ndescribed in http://docs.oracle.com/javase/8/docs/technotes/guides/install/install_overview.html (for JDK 8).",
    ));
    found
}

fn pods_work() -> bool {
    if !home().join(".cocoapods").exists() {
        return true;
    }
    let attempt = || -> Result<bool> {
        let dir = tempfile::tempdir()?;
        PODS_CHECK.extract(dir.path())?;
        if exists("asdf") {
            let ruby = run("asdf").args(["current", "ruby"]).try_capture()?;
            if let Some(version) = version_in(&ruby.stdout).filter(|_| ruby.ok()) {
                fsx::write(&dir.path().join(".tool-versions"), format!("ruby {version}\n"))?;
            }
        }
        Ok(run("pod").arg("install").cwd(dir.path()).try_capture()?.ok())
    };
    attempt().unwrap_or(false)
}

fn ios() -> Vec<Finding> {
    let (xcode, pods, pods_work, python) = std::thread::scope(|scope| {
        let pods = scope.spawn(|| {
            let version = version_in(&run("pod").arg("--version").try_capture().ok()?.stdout)?;
            Some(version)
        });
        let working = scope.spawn(pods_work);
        let python = scope.spawn(|| match run("python3").arg("--version").try_capture() {
            Ok(output) if output.ok() => None,
            Ok(output) => Some(output.stderr),
            Err(error) => Some(error.to_string()),
        });
        (
            xcode::version(),
            pods.join().unwrap_or(None),
            working.join().unwrap_or(false),
            python.join().unwrap_or(None),
        )
    });
    let no_pods = "You will not be able to build your projects for iOS if they contain plugin with CocoaPod file.\nTo be able to build such projects, verify that you have";
    let mut found = vec![
        Finding::check(
            xcode.is_some(),
            "Xcode is installed and is configured properly.",
            "Xcode is not installed or is not configured properly.",
            "You will not be able to build your projects for iOS or run them in the iOS Simulator.\nTo be able to build for iOS and run apps in the native emulator, verify that you have installed Xcode.",
        ),
        Finding::check(
            exists("xcodeproj"),
            "xcodeproj is installed and is configured properly.",
            "xcodeproj is not installed or is not configured properly.",
            "You will not be able to build your projects for iOS.\nTo be able to build for iOS and run apps in the native emulator, verify that you have installed xcodeproj.",
        ),
        Finding::check(
            pods.is_some(),
            "CocoaPods are installed.",
            "CocoaPods is not installed or is not configured properly.",
            format!("{no_pods} installed CocoaPods (`sudo gem install cocoapods`)."),
        ),
        Finding::check(true, "CocoaPods update is not required.", "", ""),
    ];
    if xcode.is_some() && pods.is_some() {
        found.push(Finding::check(
            pods_work,
            "CocoaPods are configured properly.",
            "There was a problem with CocoaPods",
            "Verify that CocoaPods are configured properly.",
        ));
    }
    found.push(Finding::check(
        !pods.is_some_and(|version| semver::lt(&version, MIN_PODS)),
        format!("Your current CocoaPods version is newer than {MIN_PODS}."),
        &format!("Your current CocoaPods version is earlier than {MIN_PODS}."),
        format!("{no_pods} at least {MIN_PODS} version installed."),
    ));
    found.push(Finding::check(
        python.is_none(),
        "Python installed and configured correctly.",
        "Couldn't retrieve installed python packages.",
        format!(
            "We cannot verify your python installation is setup correctly. Please, make sure you have both 'python3' and 'pip3' installed.\nError while validating Python packages. Error is: {}",
            python.clone().unwrap_or_default()
        ),
    ));
    if let Some(version) = xcode {
        found.push(Finding::check(
            semver::coerce(&version).is_some_and(|v| v.major() >= MIN_XCODE),
            format!("Xcode version {version} satisfies minimum required version {MIN_XCODE}."),
            &format!("Xcode version {version} is lower than minimum required version {MIN_XCODE}."),
            "To build your application for iOS, update your Xcode.",
        ));
    }
    found
}

/// What was found, starting with this many findings about Android.
fn inspect(project: Option<&Project>, platform: Option<&str>) -> (Vec<Finding>, usize) {
    let wants = |name| platform.is_none_or(|p| p == name);
    let mac = cfg!(target_os = "macos");
    let (mut found, about_android) = std::thread::scope(|scope| {
        let ios = (mac && wants("ios")).then(|| scope.spawn(ios));
        let mut found = if wants("android") { android(project) } else { vec![] };
        let about_android = found.len();
        found.extend(ios.and_then(|ios| ios.join().ok()).unwrap_or_default());
        (found, about_android)
    });
    if !mac {
        found.push(Finding::check(true, "Local builds for iOS can be executed only on a macOS system. To build for iOS on a different operating system, you can use the NativeScript cloud infrastructure.", "", ""));
    }
    (found, about_android)
}

fn has_problems(found: &[Finding]) -> bool {
    found.iter().any(|f| f.advice.is_some())
}

fn print(found: &[Finding]) {
    if !ui::is_interactive() {
        for finding in found {
            ui::info(match &finding.advice {
                Some(advice) => {
                    format!("WARNING: {} \n {advice} \n", ui::yellow(&finding.message))
                }
                None => finding.message.clone(),
            });
        }
    }
    let status = Status { silent: false };
    for finding in found.iter().filter(|f| f.advice.is_none()) {
        status.succeed(&finding.message);
    }
    for finding in found {
        if let Some(advice) = &finding.advice {
            status.fail(&format!("{} \n {advice} \n", ui::yellow(&finding.message)));
        }
    }
}

/// Remembers machines that passed, since the full check takes seconds.
struct Cache {
    path: PathBuf,
    key: String,
}

impl Cache {
    fn new(ctx: &Ctx, project: Option<&Project>, platform: Option<&str>) -> Self {
        let mut parts = vec![
            platform.unwrap_or_default().to_string(),
            project.map_or(String::new(), |p| p.dir.display().to_string()),
            project
                .and_then(|p| p.runtime("android").version)
                .unwrap_or_default(),
        ];
        for name in ["ANDROID_HOME", "JAVA_HOME", "DEVELOPER_DIR", "ProgramFiles"] {
            parts.push(std::env::var(name).unwrap_or_default());
        }
        Self {
            path: ctx.profile_dir().join("doctor-cache.json"),
            key: fsx::sha256(parts.join("__")),
        }
    }

    fn passed(&self) -> bool {
        fsx::try_json(&self.path).is_some_and(|all| all[&self.key].is_array())
    }

    fn store(&self, found: &[Finding]) -> Result<()> {
        if has_problems(found) {
            return fsx::remove(&self.path);
        }
        let mut all = fsx::try_json(&self.path)
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        all[&self.key] = found.iter().map(Finding::to_json).collect();
        fsx::write_json(&self.path, &all)
    }
}

/// Fails, after saying what is wrong, when this machine cannot build for the platform.
pub fn require(ctx: &Ctx, project: Option<&Project>, platform: Option<&str>) -> Result<()> {
    let dir = project.map(|p| p.dir.as_path());
    let shown = platform.and_then(Platform::parse).map(Platform::title);
    let args = json!({ "input": { "platform": shown, "projectDir": dir } });
    ctx.hooked("checkEnvironment", dir, args, || check(ctx, project, platform))
}

fn check(ctx: &Ctx, project: Option<&Project>, platform: Option<&str>) -> Result<()> {
    let skip = std::env::var_os("NS_SKIP_ENV_CHECK").is_some_and(|v| !v.is_empty());
    let cache = Cache::new(ctx, project, platform);
    if skip || cache.passed() {
        return Ok(());
    }
    let (found, _) = inspect(project, platform);
    cache.store(&found)?;
    if !has_problems(&found) {
        found.iter().for_each(|f| ui::trace(&f.message));
        return Ok(());
    }
    print(&found);
    let os = match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    };
    let anchor = platform.map_or(String::new(), |p| format!("#setting-up-{os}-for-{p}"));
    Err(fail(format!(
        "Your environment is not configured properly and you will not be able to execute local builds.\nVerify that your environment is configured according to the system requirements described at\n{}/{os}{anchor}.",
        tools::SETUP_DOCS
    )))
}

fn short_imports(project: &Project) -> Option<Vec<(PathBuf, String)>> {
    let core = project.dir.join("node_modules/tns-core-modules");
    let folders: Vec<String> = fsx::list(&core)
        .into_iter()
        .filter(|name| core.join(name).is_dir())
        .map(|name| regex::escape(&name))
        .collect();
    if folders.is_empty() {
        return None;
    }
    let module = format!(r#"["'](?:{})["'/]"#, folders.join("|"));
    let short = Regex::new(&format!(
        r"\brequire\s*?\(\s*?{module}|\bimport\b.*?from\s*?{module}"
    ))
    .ok()?;
    let comments = Regex::new(r"(?m)(?:/\*[\s\S]*?\*/)|(?:([^:]|^)//.*$)").ok()?;
    let extension = if project.depends_on("typescript") { "ts" } else { "js" };
    let (resources, modules) = (project.resources_dir(), project.dir.join("node_modules"));
    let files = fsx::files_where(&project.app_dir(), |path| {
        !path.starts_with(&resources) && !path.starts_with(&modules)
    });
    let mut found = vec![];
    for file in files.into_iter().filter(|f| f.extension().is_some_and(|e| e == extension)) {
        let text = std::fs::read_to_string(&file).ok()?;
        found.extend(
            comments
                .replace_all(&text, "$1")
                .lines()
                .flat_map(|line| line.split(';'))
                .filter(|line| !line.contains("tns-core-modules") && short.is_match(line))
                .map(|line| (file.clone(), line.to_string())),
        );
    }
    Some(found)
}

fn warn_about_short_imports(project: &Project) {
    let found = short_imports(project).unwrap_or_default();
    if found.is_empty() {
        return;
    }
    ui::markdown("Detected short imports in your application. Please note that `short imports are deprecated` since NativeScript 5.2.0. More information can be found in this blogpost https://www.nativescript.org/blog/say-goodbye-to-short-imports-in-nativescript");
    for (file, line) in found {
        ui::markdown(&format!(
            "In file `{}` line `{line}` is short import. Add `tns-core-modules/` in front of the required/imported module.",
            file.display()
        ));
    }
}

pub fn report(ctx: &Ctx, platform: Option<&str>) -> Result<()> {
    let project = ctx.project().ok();
    let status = Status { silent: false };
    let text = "Getting environment information \n";
    let spinner = status.spin(text);
    let (found, about_android) = inspect(project.as_ref(), platform);
    drop(spinner);
    status.succeed(text);
    if has_problems(&found[..about_android]) {
        let manager = match std::env::consts::OS {
            "macos" => Some("Homebrew"),
            "windows" => Some("chocolatey"),
            _ => None,
        };
        if let Some(manager) = manager {
            ui::info(format!("TIP: To avoid setting up the necessary environment variables, you can use the {manager} package manager to install the Android SDK and its dependencies.\n"));
        }
    }
    Cache::new(ctx, project.as_ref(), platform).store(&found)?;
    if has_problems(&found) {
        ui::info("There seem to be issues with your configuration.");
    } else {
        ui::info(ui::bold("No issues were detected."));
        print(&found);
    }
    info::print(ctx, platform);
    if let Some(project) = &project {
        warn_about_short_imports(project);
    }
    require(ctx, project.as_ref(), platform)
}

pub fn run_setup_script() -> Result<()> {
    let intro = "Running the setup script to try and automatically configure your environment.";
    match std::env::consts::OS {
        "macos" => {
            ui::info(intro);
            run("/bin/bash")
                .args(["-c", "ruby -e \"$(curl -fsSL https://www.nativescript.org/setup/mac)\""])
                .interactive()
        }
        "windows" => {
            ui::info(intro);
            run("powershell.exe")
                .args([
                    "start-process",
                    "-FilePath",
                    "PowerShell.exe",
                    "-NoNewWindow",
                    "-Wait",
                    "-ArgumentList",
                    "\"-NoProfile -ExecutionPolicy Bypass -Command iex ((new-object net.webclient).DownloadString('https://www.nativescript.org/setup/win'))\"",
                ])
                .interactive()
        }
        _ => Ok(()),
    }
}

/// Everything that has to hold before the project is prepared or built for a platform.
pub fn require_for(ctx: &Ctx, project: &Project, platform: Platform) -> Result<()> {
    if platform == Platform::Android {
        crate::android::project::validate_names(project)?;
        require(ctx, Some(project), Some("android"))?;
        return Tools::detect(Some(project)).validate(ctx);
    }
    if !platform.is_supported_here() {
        return Ok(());
    }
    if platform == Platform::Ios {
        require(ctx, Some(project), Some("ios"))?;
    }
    if let Some(version) = xcode::version()
        && semver::coerce(&version).is_some_and(|v| v.major() < 11)
    {
        ui::warn(format!("The current Xcode version {version} will not be supported in the next release of NativeScript. Consider updating your Xcode to latest official version."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_are_found_in_tool_output() {
        let adb = "Android Debug Bridge version 1.0.41\nVersion 36.0.0-13206524";
        assert_eq!(version_in(adb).unwrap(), "1.0.41");
        assert_eq!(version_in("none"), None);
    }

    #[test]
    fn short_imports_are_found_outside_comments() {
        let (_dir, project) =
            crate::project::tests::sample(json!({}), "export default { id: 'a.b', appPath: 'app' }");
        fsx::ensure_dir(&project.dir.join("node_modules/tns-core-modules/ui")).unwrap();
        let source = "// require('ui/page')\nconst a = require('ui/page'); const b = require('tns-core-modules/ui/page');\nconst c = require('uikit');";
        fsx::write(&project.app_dir().join("main.js"), source).unwrap();
        let lines: Vec<String> =
            short_imports(&project).unwrap().into_iter().map(|(_, line)| line).collect();
        assert_eq!(lines, ["const a = require('ui/page')"]);
    }

    #[test]
    fn problems_carry_advice() {
        let found = [Finding::check(false, "", "broken", "fix it")];
        assert!(has_problems(&found));
        assert_eq!(found[0].message, "WARNING: broken");
        assert!(!has_problems(&[Finding::check(true, "fine", "", "")]));
    }
}
