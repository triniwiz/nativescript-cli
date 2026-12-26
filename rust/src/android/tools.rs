use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::Regex;

use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::packages::semver;
use crate::proc::run;
use crate::project::Project;
use crate::ui;

const TARGETS: [&str; 22] = [
    "android-17",
    "android-18",
    "android-19",
    "android-20",
    "android-21",
    "android-22",
    "android-23",
    "android-24",
    "android-25",
    "android-26",
    "android-27",
    "android-28",
    "android-29",
    "android-30",
    "android-31",
    "android-32",
    "android-33",
    "android-34",
    "android-35",
    "android-36",
    "android-36.1",
    "android-37",
];

const MIN_COMPILE_SDK: u32 = 28;
const MIN_JAVA: &str = "1.8.0";
pub const SETUP_DOCS: &str = "https://docs.nativescript.org/setup";

/// Something wrong with the machine, and what to do about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    pub warning: String,
    pub advice: String,
}

impl Problem {
    fn new(warning: impl Into<String>, advice: impl Into<String>) -> Self {
        Self {
            warning: warning.into(),
            advice: advice.into(),
        }
    }
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("ANDROID_HOME")
        .filter(|home| !home.is_empty())
        .map(Into::into)
}

fn level(target: &str) -> Option<u32> {
    target.strip_prefix("android-")?.split('.').next()?.parse().ok()
}

/// The SDK as seen by one project's Android runtime.
pub struct Tools {
    runtime: Option<String>,
    installed: Vec<String>,
    pub compile_sdk: Option<u32>,
    pub build_tools: Option<String>,
}

fn supported(runtime: Option<&str>) -> &'static [&'static str] {
    let older_than = |version: &str| {
        runtime
            .and_then(semver::coerce)
            .is_some_and(|runtime| semver::lt(&runtime.to_string(), version))
    };
    let until = |target| TARGETS.iter().position(|t| *t == target).unwrap_or(TARGETS.len());
    if older_than("6.1.0") {
        &TARGETS[..until("android-29")]
    } else if older_than("8.2.0") {
        &TARGETS[..until("android-31")]
    } else {
        &TARGETS
    }
}

impl Tools {
    pub fn detect(project: Option<&Project>) -> Self {
        let runtime = project.and_then(|p| p.runtime("android").version);
        let installed = home().map_or(vec![], |home| fsx::list(&home.join("platforms")));
        let compile_sdk = supported(runtime.as_deref())
            .iter()
            .rev()
            .find(|target| {
                installed.iter().any(|i| i == *target || level(i) == level(target))
            })
            .and_then(|target| level(target))
            .filter(|level| *level >= MIN_COMPILE_SDK);
        let mut tools = Self {
            runtime,
            installed,
            compile_sdk,
            build_tools: None,
        };
        tools.build_tools = tools.matching_build_tools();
        tools
    }

    fn newest_supported(&self) -> u32 {
        supported(self.runtime.as_deref())
            .last()
            .and_then(|t| level(t))
            .unwrap_or_default()
    }

    fn build_tools_range(&self) -> String {
        format!(">=23 <={}", self.newest_supported())
    }

    fn matching_build_tools(&self) -> Option<String> {
        let dirs = fsx::list(&home()?.join("build-tools"));
        let version = Regex::new(r"(\d+\.){2}\d+").unwrap();
        let versions: Vec<String> = dirs
            .iter()
            .filter_map(|dir| Some(version.find(dir)?.as_str().to_string()))
            .collect();
        let best = semver::max_satisfying(&versions, &self.build_tools_range())?;
        dirs.into_iter().find(|dir| dir.contains(&best))
    }

    /// The compile SDK, unless `--compileSdk` asked for another installed one.
    pub fn compile_sdk_for(&self, ctx: &Ctx) -> Result<Option<u32>> {
        let Some(wanted) = ctx.number("compileSdk").map(|n| n as u32) else {
            return Ok(self.compile_sdk);
        };
        if !self.installed.iter().any(|i| level(i) == Some(wanted)) {
            return Err(fail(format!(
                "You have specified '{wanted}' for compile sdk, but it is not installed on your system."
            )));
        }
        Ok(Some(wanted))
    }

    pub fn target_sdk_for(&self, ctx: &Ctx) -> Result<Option<u32>> {
        match ctx.string("sdk").and_then(|sdk| sdk.parse().ok()) {
            Some(sdk) => Ok(Some(sdk)),
            None => self.compile_sdk_for(ctx),
        }
    }

    pub fn problems(&self) -> Vec<Problem> {
        let mut problems = vec![];
        if self.compile_sdk.is_none() {
            let targets: Vec<String> = supported(self.runtime.as_deref())
                .iter()
                .map(|t| format!("  {t}"))
                .collect();
            problems.push(Problem::new(
                format!(
                    "Cannot find a compatible Android SDK for compilation.\nTo be able to build for Android with your current android runtime, install one of the following supported Android SDK targets:\n{}\nSupported targets vary based on what android runtime you have installed. Currently your app uses @nativescript/android {}",
                    targets.join("\n"),
                    self.runtime.as_deref().unwrap_or("null"),
                ),
                "Run `$ sdkmanager` to manage your Android SDK versions.",
            ));
        }
        if self.build_tools.is_none() {
            problems.push(Problem::new(
                format!(
                    "No compatible version of the Android SDK Build-tools are installed on your system. You can install any version in the following range: '{}'.",
                    self.build_tools_range()
                ),
                "Install the required build-tools through Android Studio. In case you already have them installed, make sure the `ANDROID_HOME` environment variable is set correctly.",
            ));
        }
        problems
    }

    fn check_target_sdk(&self, target: Option<u32>) -> Result<()> {
        let targets = supported(self.runtime.as_deref());
        let known = target.is_some_and(|t| targets.contains(&format!("android-{t}").as_str()));
        let oldest = level(targets[0]).unwrap_or_default();
        let name = target.map_or("android-NaN".into(), |t| format!("android-{t}"));
        if !known && target.is_some_and(|t| t < oldest) {
            return Err(fail(format!(
                "The selected Android target SDK {name} is not supported. You must target {oldest} or later."
            )));
        }
        if target.is_none_or(|t| t > self.newest_supported()) {
            ui::warn(format!(
                "Support for the selected Android target SDK {name} is not verified. Your Android app might not work as expected."
            ));
        }
        Ok(())
    }

    /// Fails on the first thing that would keep Gradle from building the project.
    pub fn validate(&self, ctx: &Ctx) -> Result<()> {
        let problem = home_problem().or_else(|| self.problems().into_iter().next());
        if let Some(problem) = problem {
            return Err(fail(problem.warning));
        }
        self.check_target_sdk(self.target_sdk_for(ctx)?)
    }
}

pub fn home_problem() -> Option<Problem> {
    if home().is_some_and(|home| home.exists()) {
        return None;
    }
    Some(Problem::new(
        "The ANDROID_HOME environment variable is not set or it points to a non-existent directory. You will not be able to perform any build-related operations for Android.",
        "To be able to perform Android build-related operations, set the `ANDROID_HOME` variable to point to the root of your Android SDK installation directory.",
    ))
}

pub fn emulator() -> PathBuf {
    let Some(home) = home() else {
        return "emulator".into();
    };
    let name = if cfg!(windows) { "emulator.exe" } else { "emulator" };
    let current = home.join("emulator").join(name);
    if current.exists() { current } else { home.join("tools").join(name) }
}

/// The SDK's adb when there is one, else whatever PATH has.
pub fn adb() -> PathBuf {
    let name = if cfg!(windows) { "adb.exe" } else { "adb" };
    home()
        .map(|home| home.join("platform-tools").join(name))
        .filter(|adb| adb.exists())
        .unwrap_or_else(|| "adb".into())
}

fn java_tool(name: &str) -> PathBuf {
    std::env::var_os("JAVA_HOME")
        .filter(|home| !home.is_empty())
        .map(|home| Path::new(&home).join("bin").join(name))
        .unwrap_or_else(|| name.into())
}

pub fn java() -> PathBuf {
    Some(java_tool("java"))
        .filter(|java| java.exists())
        .unwrap_or_else(|| "java".into())
}

pub fn java_compiler_version() -> Option<String> {
    let output = run(java_tool("javac")).arg("-version").try_capture().ok()?;
    let text = format!("{}\n{}", output.stderr, output.stdout);
    let version = Regex::new(r"(?im)^javac (.*)").unwrap();
    Some(version.captures(&text)?[1].trim().to_string())
}

pub fn java_problem(version: Option<&str>) -> Option<Problem> {
    let advice = format!(
        "You will not be able to build your projects for Android.\nTo be able to build for Android, verify that you have installed The Java Development Kit (JDK) and configured it according to system requirements as\n described in {SETUP_DOCS}"
    );
    let Some(parsed) = version.and_then(semver::coerce) else {
        return Some(Problem::new(
            "Error executing command 'javac'. Make sure you have installed The Java Development Kit (JDK) and set JAVA_HOME environment variable.",
            advice,
        ));
    };
    semver::lt(&parsed.to_string(), MIN_JAVA).then(|| {
        Problem::new(
            format!(
                "Javac version {} is not supported. You must install a java version greater than {MIN_JAVA}.",
                version.unwrap_or_default()
            ),
            advice,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_runtimes_cannot_use_newer_sdks() {
        assert_eq!(supported(Some("6.0.0")).last(), Some(&"android-28"));
        assert_eq!(supported(Some("7.0.0")).last(), Some(&"android-30"));
        assert_eq!(supported(Some("9.0.1")).last(), Some(&"android-37"));
        assert_eq!(supported(None).last(), Some(&"android-37"));
        assert_eq!(level("android-36.1"), Some(36));
        assert_eq!(level("android-Baklava"), None);
    }

    #[test]
    fn java_has_to_be_present_and_recent() {
        assert!(java_problem(None).is_some());
        assert!(java_problem(Some("1.7.0_80")).is_some());
        assert!(java_problem(Some("17.0.9")).is_none());
        assert!(java_problem(Some("21")).is_none());
    }
}
