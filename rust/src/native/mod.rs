pub mod build;
pub mod bundler;
pub mod changes;
#[cfg(target_os = "macos")]
mod fsevents;
pub mod ipc;
pub mod platforms;
pub mod prepare;
pub mod runtime_config;
pub mod watch;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::project::Project;
use crate::ui;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Android,
    Ios,
    Visionos,
    Tvos,
}

pub const ALL: [Platform; 4] = [
    Platform::Ios,
    Platform::Android,
    Platform::Visionos,
    Platform::Tvos,
];

impl Platform {
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.split('@').next()?;
        ALL.into_iter().find(|p| p.name().eq_ignore_ascii_case(name))
    }

    pub fn expect(name: &str) -> Result<Self> {
        Self::parse(name).ok_or_else(|| {
            let known: Vec<&str> = ALL.iter().map(|p| p.title()).collect();
            fail(format!(
                "Invalid platform {name}. Valid platforms are {}.",
                ui::list_of_names(&known, "or")
            ))
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Ios => "ios",
            Self::Visionos => "visionos",
            Self::Tvos => "tvos",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Android => "Android",
            Self::Ios => "iOS",
            Self::Visionos => "visionOS",
            Self::Tvos => "tvOS",
        }
    }

    pub fn is_apple(self) -> bool {
        self != Self::Android
    }

    pub fn is_supported_here(self) -> bool {
        !self.is_apple() || cfg!(target_os = "macos")
    }

    /// Where plugins keep the native code for this platform, under `platforms/`.
    pub fn plugin_folder(self) -> &'static str {
        if self.is_apple() { "ios" } else { "android" }
    }
}

/// What a finished rebuild means for the running app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rebuilt {
    pub files: Vec<PathBuf>,
    pub stale: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub hot_only: bool,
    pub sync_only: bool,
    pub hash: String,
    pub fallback: Vec<PathBuf>,
}

/// Everything that can wake up a watching command.
#[derive(Debug)]
pub enum Event {
    Rebuilt(Platform, Rebuilt),
    NativeChanged(Platform, PathBuf),
    RestartApp(Platform, String),
    BundlerExited(Platform, i32),
    Key(char),
    DevicesChanged,
    /// The dev server is out of reach for this device.
    TunnelLost(String),
    Stop,
}

#[derive(Debug, Clone, Default)]
pub struct KeyStore {
    pub path: String,
    pub password: String,
    pub alias: String,
    pub alias_password: String,
}

impl KeyStore {
    pub fn from(ctx: &Ctx) -> Option<Self> {
        let option = |name| ctx.string(name).filter(|v| !v.is_empty()).map(String::from);
        Some(Self {
            path: option("keyStorePath")?,
            password: option("keyStorePassword")?,
            alias: option("keyStoreAlias")?,
            alias_password: option("keyStoreAliasPassword")?,
        })
    }
}

/// One platform of one project, with everything the command line said about preparing and building it.
#[derive(Debug, Clone)]
pub struct Job {
    pub project: Project,
    pub platform: Platform,
    pub root: PathBuf,
    pub hosted: bool,
    pub module: String,
    pub release: bool,
    pub hmr: bool,
    pub watch: bool,
    pub watch_native: bool,
    pub skip_native: bool,
    pub clean: bool,
    pub for_device: bool,
    pub for_mac: bool,
    pub for_app_store: bool,
    pub aab: bool,
    pub env: Map<String, Value>,
    pub unique_bundle: Option<u64>,
    pub output_path: Option<PathBuf>,
    pub copy_to: Option<String>,
    pub framework_path: Option<String>,
    pub provision: Option<String>,
    pub team_id: Option<String>,
    pub icloud_environment: Option<String>,
    pub device: Option<String>,
    /// The one Apple device or simulator to build for.
    pub build_for: Option<String>,
    pub key_store: Option<KeyStore>,
    pub gradle_path: Option<String>,
    pub gradle_args: Option<String>,
    pub gradle_flavor: Option<String>,
}

impl Job {
    pub fn new(ctx: &Ctx, project: &Project, platform: Platform) -> Self {
        let text = |name| ctx.string(name).map(String::from);
        let host = text("hostProjectPath");
        let mut env = ctx.env();
        env.insert("hmr".into(), ctx.flag("hmr").into());
        let watch = ctx.flag("watch");
        let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let for_app_store = ctx.flag("forAppstore");
        let mut project = project.clone();
        if project.env.platform.as_deref() != Some(platform.name()) {
            project.env.platform = Some(platform.name().into());
            if let Ok(config) =
                crate::config::read(&project.dir, ctx.string("config"), &project.env)
            {
                project.config = config;
            }
        }
        Self {
            root: match &host {
                Some(host) => fsx::absolute(host),
                None => project.platforms_dir.join(platform.name()),
            },
            hosted: host.is_some(),
            project,
            platform,
            module: text("hostProjectModuleName").unwrap_or_else(|| "app".into()),
            release: ctx.flag("release"),
            hmr: ctx.flag("hmr"),
            watch,
            watch_native: !ctx.flag("skipNative"),
            skip_native: ctx.flag("skipNative"),
            clean: ctx.flag("clean"),
            for_device: ctx.flag("forDevice")
                || (for_app_store && platform == Platform::Tvos),
            for_mac: false,
            for_app_store,
            aab: ctx.flag("aab"),
            env,
            unique_bundle: (!watch && ctx.flag("uniqueBundle")).then(|| now().as_millis() as u64),
            output_path: None,
            copy_to: text("copyTo"),
            framework_path: text("frameworkPath"),
            provision: ctx.loose("provision"),
            team_id: ctx.loose("teamId"),
            icloud_environment: text("iCloudContainerEnvironment"),
            device: text("device"),
            build_for: None,
            key_store: KeyStore::from(ctx),
            gradle_path: text("gradlePath"),
            gradle_args: text("gradleArgs"),
            gradle_flavor: text("gradleFlavor"),
        }
    }

    pub fn id(&self) -> String {
        self.project.id(self.platform.name())
    }

    pub fn app_destination(&self) -> PathBuf {
        match self.platform {
            Platform::Android => self.module_dir().join("src/main/assets"),
            _ => self.root.join(&self.project.name),
        }
    }

    /// Where the bundler's output lands inside the native project.
    pub fn bundle_dir(&self) -> PathBuf {
        self.app_destination().join(&self.module)
    }

    pub fn module_dir(&self) -> PathBuf {
        self.root.join(&self.module)
    }

    pub fn config_name(&self) -> &'static str {
        if self.release { "Release" } else { "Debug" }
    }

    /// `App_Resources/<Platform>`.
    pub fn resources(&self) -> PathBuf {
        let resources = self.project.resources_dir();
        let own = resources.join(self.platform.title());
        match self.platform {
            Platform::Visionos | Platform::Tvos if !own.exists() => resources.join("iOS"),
            _ => own,
        }
    }

    pub fn trace_id(&self) -> String {
        format!("{} for {}", self.project.name, self.platform.name())
    }

    /// The platformData, projectData and prepareData arguments hooks receive.
    pub fn hook_args(&self) -> Value {
        json!({
            "platformData": {
                "frameworkPackageName": self.project.runtime(self.platform.name()).name,
                "normalizedPlatformName": self.platform.title(),
                "platformNameLowerCase": self.platform.name(),
                "appDestinationDirectoryPath": self.app_destination(),
                "projectRoot": self.root,
                "configurationFileName": match self.platform {
                    Platform::Android => "AndroidManifest.xml",
                    _ => "Info.plist",
                },
                "configurationFilePath": match self.platform {
                    Platform::Android => crate::android::project::manifest(self),
                    _ => crate::ios::project::info_plist(self),
                },
            },
            "projectData": self.project.to_json(),
            "prepareData": self.data(),
        })
    }

    pub fn data(&self) -> Value {
        json!({
            "projectDir": self.project.dir,
            "platform": self.platform.name(),
            "release": self.release,
            "hmr": self.hmr,
            "env": self.env,
            "watch": self.watch,
            "watchNative": self.watch_native,
            "nativePrepare": {"skipNativePrepare": self.skip_native},
            "uniqueBundle": self.unique_bundle.unwrap_or(0),
            "hostProjectPath": self.hosted.then_some(&self.root),
            "clean": self.clean,
            "buildForDevice": self.for_device,
            "buildForAppStore": self.for_app_store,
            "androidBundle": self.aab,
            "gradleFlavor": self.gradle_flavor,
            "gradlePath": self.gradle_path,
            "gradleArgs": self.gradle_args,
            "provision": self.provision,
            "teamId": self.team_id,
            "outputPath": self.output_path,
            "copyTo": self.copy_to,
        })
    }
}

pub fn now() -> String {
    plist::Date::from(SystemTime::now()).to_xml_format()
}

pub fn sha1(path: &Path) -> Option<String> {
    use sha1::{Digest, Sha1};
    let bytes = std::fs::read(path).ok()?;
    Some(fsx::hex(&Sha1::digest(bytes)))
}

/// Path → sha1 for every file given, in the order given.
pub fn hashes(files: &[PathBuf]) -> Map<String, Value> {
    use rayon::prelude::*;
    files
        .par_iter()
        .filter_map(|file| Some((file.to_string_lossy().into_owned(), sha1(file)?.into())))
        .collect::<Vec<_>>()
        .into_iter()
        .collect()
}
