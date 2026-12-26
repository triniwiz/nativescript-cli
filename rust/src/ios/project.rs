use std::path::{Path, PathBuf};

use anyhow::Result;
use globset::GlobBuilder;
use plist::{Dictionary, Value};
use regex::Regex;

use super::pbx::quote;
use super::pbxfile::Options;
use super::plists::{self, Merge};
use super::pods::Podfile;
use super::spm::{self, Package};
use super::xcodeproj::{Group, XcodeProject};
use super::{signing, targets, watch, xcconfig, xcodebuild};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::changes::Changes;
use crate::native::prepare::{forget_dropped_plugins, when_plugin_changed};
use crate::native::{Job, Platform};
use crate::plugins::{self, Dependency};
use crate::proc::run;
use crate::ui;

const PLACEHOLDER: &str = "__PROJECT_NAME__";
const MODULEMAPS: &str = ".plugins";
const HOST_GROUP: &str = "NATIVESCRIPTNATIVESCRIPT";
const DERIVED_DATA: &str = "build/DerivedData";
const APP_ONLY: [&str; 6] =
    ["Info.plist", "Podfile", "src", "extensions", "watchapp", "watchextension"];

const TV_XCCONFIG: &str = "// Lowest tvOS version the app supports.\nTVOS_DEPLOYMENT_TARGET = 15.0\n";

pub fn info_plist(job: &Job) -> PathBuf {
    let name = &job.project.name;
    job.root.join(name).join(format!("{name}-Info.plist"))
}

fn own_resources(job: &Job) -> PathBuf {
    job.project.resources_dir().join(job.platform.title())
}

pub fn build_xcconfig(job: &Job) -> PathBuf {
    own_resources(job).join("build.xcconfig")
}

/// The `build.xcconfig` that signing settings are read from.
pub fn resources_xcconfig(job: &Job) -> PathBuf {
    let folder = match job.platform {
        Platform::Tvos => job.resources(),
        _ => job.project.resources_dir().join("iOS"),
    };
    folder.join("build.xcconfig")
}

fn xcodeproj(job: &Job) -> Result<PathBuf> {
    if !job.hosted {
        return Ok(job.root.join(format!("{}.xcodeproj", job.project.name)));
    }
    fsx::list(&job.root)
        .into_iter()
        .map(|name| job.root.join(name))
        .find(|path| path.extension().is_some_and(|e| e == "xcodeproj") && path.is_dir())
        .ok_or_else(|| fail("Xcode project not found at the specified directory"))
}

pub fn pbxproj(job: &Job) -> Result<PathBuf> {
    Ok(xcodeproj(job)?.join("project.pbxproj"))
}

pub fn derived_data(job: &Job) -> PathBuf {
    job.root.join(DERIVED_DATA).join(&job.project.name)
}

fn for_hardware(job: &Job) -> bool {
    job.for_device || job.for_mac || job.for_app_store
}

pub fn output_dir(job: &Job) -> PathBuf {
    let sdk = match (job.platform, for_hardware(job)) {
        (Platform::Visionos, true) => "xros",
        (Platform::Visionos, false) => "xrsimulator",
        (Platform::Tvos, true) => "appletvos",
        (Platform::Tvos, false) => "appletvsimulator",
        (_, true) => "iphoneos",
        (_, false) => "iphonesimulator",
    };
    let mut products = derived_data(job).join("Build/Products");
    if job.for_mac {
        products.push("mac");
    }
    products.join(format!("{}-{sdk}", job.config_name()))
}

pub fn package_names(job: &Job) -> (Vec<String>, Option<Regex>) {
    let name = &job.project.name;
    if !for_hardware(job) {
        return (vec![format!("{name}.app"), format!("{name}.zip")], None);
    }
    if job.for_mac {
        return (vec![format!("{name}.app")], None);
    }
    let built = fsx::list(&output_dir(job)).into_iter().find(|f| f.ends_with(".ipa"));
    let mut names: Vec<String> = built.into_iter().collect();
    names.push(format!("{name}.ipa"));
    (names, None)
}

fn rename(dir: &Path, suffix: &str, name: &str) -> Result<()> {
    let from = dir.join(format!("{PLACEHOLDER}{suffix}"));
    if from.exists() {
        std::fs::rename(from, dir.join(format!("{name}{suffix}")))?;
    }
    Ok(())
}

/// Copies the runtime's template and puts the app's name in it.
pub fn create(_: &Ctx, job: &Job, framework: &Path) -> Result<()> {
    let name = &job.project.name;
    let inner = job.root.join(PLACEHOLDER);
    fsx::ensure_dir(&inner)?;
    fsx::copy(framework, &job.root)?;
    for suffix in ["-Info.plist", "-Prefix.pch", ".entitlements"] {
        rename(&inner, suffix, name)?;
    }
    let project = job.root.join(format!("{PLACEHOLDER}.xcodeproj"));
    let schemes = project.join("xcshareddata/xcschemes");
    let scheme = schemes.join(format!("{PLACEHOLDER}.xcscheme"));
    for file in [scheme, project.join("project.pbxproj")] {
        if file.exists() {
            fsx::write(&file, fsx::read_text(&file)?.replace(PLACEHOLDER, name))?;
        }
    }
    rename(&schemes, ".xcscheme", name)?;
    rename(&job.root, ".xcodeproj", name)?;
    let zip = job.root.join("internal/XCFrameworks.zip");
    if zip.exists() {
        run("ditto")
            .args(["-x", "-k"])
            .arg(&zip)
            .arg(job.root.join("internal"))
            .capture()?;
        fsx::remove(&zip)?;
    }
    rename(&job.root, "", name)
}

pub fn check_changes(job: &Job, changes: &mut Changes) {
    changes.signing |= signing::differs(job);
}

fn resources_target(job: &Job) -> PathBuf {
    job.root.join(&job.project.name).join("Resources")
}

fn copy_resources(job: &Job) -> Result<()> {
    let target = resources_target(job);
    fsx::remove(&target)?;
    fsx::ensure_dir(&target)?;
    let source = job.resources();
    let entries = fsx::list(&source);
    for name in entries.iter().filter(|name| !name.starts_with('.')) {
        if !APP_ONLY.contains(&name.as_str()) {
            fsx::copy(&source.join(name), &target.join(name))?;
        }
    }
    Ok(())
}

/// Adds the NativeScript group to the app this one is embedded in.
fn prepare_host(job: &Job) -> Result<()> {
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let group = Group {
        id: Some(HOST_GROUP.into()),
        in_main: true,
        target: None,
    };
    project.add_group(&[], "NativeScript", Path::new("NativeScript"), group);
    let folder = job.root.join(&job.project.name);
    project.add_resource(&folder.to_string_lossy(), None, "NativeScript");
    project.set_metadata_section(&format!("{}/metadata-arm64.bin", job.project.name));
    project.save()
}

fn sync_resources(job: &Job) -> Result<()> {
    const GROUP: &str = "Resources";
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let Some(group) = project.group_id(GROUP) else {
        return Ok(());
    };
    let known = project.group_files(&group);
    let folder = resources_target(job);
    let wanted: Vec<String> = fsx::list(&folder)
        .iter()
        .map(|name| fsx::relative(&job.root, &folder.join(name)).to_string_lossy().into_owned())
        .collect();
    for path in wanted.iter().filter(|path| known.iter().all(|(_, k)| k != *path)) {
        project.add_resource(path, None, GROUP);
    }
    let own = fsx::relative(&job.root, &folder);
    let gone = known
        .into_iter()
        .filter(|(_, path)| Path::new(path).starts_with(&own) && !wanted.contains(path))
        .map(|(id, _)| id)
        .collect();
    project.remove_objects(gone);
    project.save()
}

fn is_pattern(path: &str) -> bool {
    path.contains(['*', '?', '[', '{', '!'])
}

fn matching(pattern: &str, base: &Path) -> Vec<PathBuf> {
    let absolute = fsx::resolve(base, pattern);
    let Ok(glob) = GlobBuilder::new(&absolute.to_string_lossy()).literal_separator(true).build()
    else {
        return vec![];
    };
    let root: PathBuf = absolute
        .components()
        .take_while(|part| !is_pattern(&part.as_os_str().to_string_lossy()))
        .collect();
    let matcher = glob.compile_matcher();
    fsx::files(&root).into_iter().filter(|file| matcher.is_match(file)).collect()
}

/// Adds a folder, or the files a pattern matches, to the app's target.
fn add_native_source(job: &Job, name: &str, source: &str) -> Result<()> {
    let base = &job.project.dir;
    let folder = fsx::resolve(base, source);
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let is_header = |path: &Path| path.extension().is_some_and(|e| e == "h");
    let files: Vec<PathBuf> = match is_pattern(source) {
        true => matching(source, base),
        false => fsx::list(&folder).iter().map(|name| folder.join(name)).collect(),
    };
    let first = project.first_target();
    let group = Group {
        in_main: true,
        target: first.as_deref(),
        ..Default::default()
    };
    project.add_group(&files, name, Path::new(source), group);
    let (has_headers, search) = if is_pattern(source) {
        let mut search: Vec<PathBuf> = vec![];
        for file in &files {
            let dir = file.parent().unwrap_or(file).to_path_buf();
            let is_map = file.file_name().is_some_and(|n| n == "module.modulemap");
            if (is_header(file) || is_map) && !search.contains(&dir) {
                search.push(dir);
            }
        }
        (files.iter().any(|f| is_header(f)), search)
    } else {
        (fsx::files(&folder).iter().any(|f| is_header(f)), vec![folder])
    };
    for path in &search {
        project.add_header_search_path(path, None);
    }
    if has_headers && !search.iter().any(|dir| dir.join("module.modulemap").exists()) {
        ui::warn(format!("warning: Directory {source} with native iOS source code doesn't contain a modulemap file. Metadata for it will not be generated and it will not be accessible from JavaScript. To learn more see https://docs.nativescript.org/guides/ios-source-code"));
    }
    project.save()
}

fn prepare_project(job: &Job, plugins: &[Dependency]) -> Result<()> {
    targets::sync_extensions(job, plugins)?;
    if let Some(profile) = job.provision.as_deref().filter(|p| !p.is_empty()) {
        signing::from_provision(job, profile)?;
    }
    if let Some(team) = job.team_id.as_deref().filter(|t| !t.is_empty()) {
        signing::from_team(job, Some(team))?;
    }
    if job.hosted {
        if let Err(error) = prepare_host(job) {
            ui::error(format!(
                "Error adding the NativeScript group to the host project {}. The host project may be left partially configured. {error:#}",
                job.root.display()
            ));
        }
    } else {
        sync_resources(job)?;
        let own = own_resources(job).join("src");
        let source = match own.exists() {
            true => own,
            false => job.project.resources_dir().join("iOS/src"),
        };
        add_native_source(job, "AppResourcesSrc", &source.to_string_lossy())?;
        let key = format!("{}.NativeSource", job.platform.name());
        let extra = job.project.config.at(&key).map(|v| v.to_json());
        for source in extra.iter().filter_map(|v| v.as_array()).flatten() {
            if let (Some(name), Some(path)) = (source["name"].as_str(), source["path"].as_str()) {
                add_native_source(job, name, path)?;
            }
        }
    }
    watch::sync(job)?;
    keep_derived_data_inside(job)
}

fn is_dynamic(framework: &Path) -> bool {
    let binary = |framework: &Path| framework.join(framework.file_stem().unwrap_or_default());
    let mut path = binary(framework);
    if framework.extension().is_some_and(|e| e == "xcframework") {
        let info = plists::read(&framework.join("Info.plist")).unwrap_or_default();
        let libraries = info.get("AvailableLibraries").and_then(Value::as_array);
        let found = libraries.into_iter().flatten().filter_map(Value::as_dictionary).find_map(|l| {
            let slice = framework.join(plists::string(l, "LibraryIdentifier")?);
            let library = slice.join(plists::string(l, "LibraryPath")?);
            library.exists().then(|| match plists::string(l, "BinaryPath") {
                Some(path) => slice.join(path),
                None => binary(&library),
            })
        });
        match found {
            Some(found) => path = found,
            None => return true,
        }
    }
    run("file")
        .arg(path)
        .try_capture()
        .is_ok_and(|output| output.stdout.contains("dynamically linked"))
}

fn add_framework(job: &Job, project: &mut XcodeProject, path: &Path) -> Result<()> {
    let info = path.join("Info.plist");
    if !info.exists() {
        return Err(fail(format!(
            "The bundle at {} does not contain an Info.plist file.",
            path.display()
        )));
    }
    let kind = plists::string(&plists::read(&info)?, "CFBundlePackageType");
    if !matches!(kind.as_deref(), Some("FMWK" | "XFWK")) {
        return Err(fail(format!(
            "The bundle at {} does not appear to be a dynamic framework.",
            path.display()
        )));
    }
    let dynamic = is_dynamic(path);
    project.add_framework(
        &fsx::relative(&job.root, path).to_string_lossy(),
        &Options {
            custom_framework: true,
            embed: dynamic || job.hosted,
            sign: dynamic && !job.hosted,
            ..Default::default()
        },
    );
    Ok(())
}

fn headers(folder: &Path) -> Vec<String> {
    fsx::list(folder)
        .into_iter()
        .filter(|name| name.ends_with(".h") && folder.join(name).is_file())
        .collect()
}

/// Describes a static library's headers as a module, so metadata is generated for them.
fn write_modulemap(folder: &Path, library: &str, target: &Path) -> Result<bool> {
    let file = target.join("module.modulemap");
    let headers = headers(folder);
    if headers.is_empty() {
        fsx::remove(&file)?;
        return Ok(false);
    }
    let headers: Vec<String> = headers
        .iter()
        .map(|name| {
            let relative = fsx::relative(target, &folder.join(name));
            format!("header \"{}\"", relative.display())
        })
        .collect();
    let map = format!(
        "module {library} {{ explicit module {library} {{ {} }} }}",
        headers.join(" ")
    );
    fsx::write(&file, map)?;
    Ok(true)
}

fn add_static_library(job: &Job, project: &mut XcodeProject, path: &Path) -> Result<()> {
    let library = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let headers = path.with_file_name("include").join(&library);
    let relative = fsx::relative(&job.root, path);
    project.add_framework(&relative.to_string_lossy(), &Options::default());
    project.add_header_search_path(&headers, None);
    let modulemap = job.root.join(MODULEMAPS).join(&library);
    if write_modulemap(&headers, &library, &modulemap)? {
        project.add_header_search_path(&modulemap, None);
    }
    Ok(())
}

fn libraries(folder: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    fsx::list(folder)
        .into_iter()
        .map(|name| folder.join(name))
        .filter(|path| {
            path.extension().is_some_and(|e| extensions.contains(&&*e.to_string_lossy()))
        })
        .collect()
}

fn prepare_plugin(job: &Job, plugin: &Dependency, folder: &Path) -> Result<()> {
    add_native_source(job, &plugin.name, &folder.join("src").to_string_lossy())?;
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let resources = folder.join("Resources");
    for name in fsx::list(&resources) {
        let path = fsx::relative(&job.root, &resources.join(name));
        project.add_resource(&path.to_string_lossy(), None, "Resources");
    }
    for framework in libraries(folder, &["framework", "xcframework"]) {
        add_framework(job, &mut project, &framework)?;
    }
    for library in libraries(folder, &["a"]) {
        add_static_library(job, &mut project, &library)?;
    }
    project.save()
}

/// Plugins prepared before module maps were generated need preparing again.
fn is_outdated(job: &Job, folder: &Path) -> bool {
    libraries(folder, &["a"]).iter().any(|library| {
        let name = library.file_stem().unwrap_or_default();
        !headers(&folder.join("include").join(name)).is_empty()
            && !job.root.join(MODULEMAPS).join(name).join("module.modulemap").exists()
    })
}

fn prepare_plugins(job: &Job, plugins: &[Dependency]) -> Result<()> {
    for plugin in plugins {
        let folder = plugin.platforms_dir(job.platform.plugin_folder());
        when_plugin_changed(job, plugin, is_outdated(job, &folder), || {
            prepare_plugin(job, plugin, &folder)
        })?;
    }
    forget_dropped_plugins(job, plugins, |name, folder| {
        let mut project = XcodeProject::open(&pbxproj(job)?)?;
        project.remove_plugin(name, folder, &job.root.join(MODULEMAPS));
        project.save()?;
        Podfile::new(job).remove(name, &Podfile::plugin_podfile(folder))
    })
}

pub fn ensure_tv_resources(job: &Job) -> Result<()> {
    let folder = own_resources(job);
    if job.platform != Platform::Tvos || folder.exists() {
        return Ok(());
    }
    let write = || -> Result<()> {
        fsx::write(&folder.join("Info.plist"), include_str!("../../assets/tvos-info.plist"))?;
        fsx::write(&folder.join("build.xcconfig"), TV_XCCONFIG)
    };
    if let Err(error) = write() {
        fsx::remove(&folder)?;
        return Err(error);
    }
    ui::info(format!(
        "Created {} with a default Info.plist and build.xcconfig.",
        fsx::relative(&job.project.dir, &folder).display()
    ));
    Ok(())
}

fn merge_info_plists(job: &Job, plugins: &[Dependency]) -> Result<()> {
    let mut merge = Merge::new("Info.plist");
    for plugin in plugins {
        let folder = plugin.platforms_dir(job.platform.plugin_folder());
        merge.file(&folder.join("Info.plist"))?;
    }
    merge.file(&own_resources(job).join("Info.plist"))?;
    let id = job.project.id("ios");
    if !id.is_empty() {
        let identifier: Value = "$(PRODUCT_BUNDLE_IDENTIFIER)".into();
        merge.add([("CFBundleIdentifier".to_string(), identifier)].into_iter().collect());
        if !job.release {
            let scheme: String = id.chars().filter(char::is_ascii_alphanumeric).collect();
            merge.add(plists::url_type(&scheme));
        }
    }
    plists::write(&info_plist(job), &merge.merged)
}

fn entitlements(job: &Job) -> PathBuf {
    let name = &job.project.name;
    PathBuf::from(name).join(format!("{name}.entitlements"))
}

fn merge_entitlements(ctx: &Ctx, job: &Job, production: &[Dependency]) -> Result<()> {
    const NAME: &str = "app.entitlements";
    let mut merge = Merge::new("App.entitlements");
    let installed;
    let plugins = match job.project.config.at("nativeDependencies") {
        Some(_) => production,
        None => {
            installed = plugins::installed(ctx, &job.project)?;
            &installed
        }
    };
    for plugin in plugins {
        merge.file(&plugin.platforms_dir("ios").join(NAME))?;
    }
    merge.file(&own_resources(job).join(NAME))?;
    match merge.any {
        true => plists::write(&job.root.join(entitlements(job)), &merge.merged),
        false => Ok(()),
    }
}

fn compilation_cache(job: &Job) -> Vec<(&'static str, String)> {
    if job.hosted {
        return vec![];
    }
    const ENABLED: &str = "COMPILATION_CACHE_ENABLE_CACHING";
    let enabled = xcconfig::value(&build_xcconfig(job), ENABLED).filter(|v| !v.is_empty());
    let cache = job
        .project
        .platforms_dir
        .join(".cache")
        .join(job.platform.name())
        .join("CompilationCache");
    vec![
        (ENABLED, enabled.unwrap_or_else(|| "YES".into())),
        ("COMPILATION_CACHE_CAS_PATH", cache.display().to_string()),
    ]
}

fn merge_xcconfigs(job: &Job, plugins: &[Dependency]) -> Result<()> {
    let extra = tempfile::Builder::new().suffix(".xcconfig").tempfile()?;
    for (_, target) in xcconfig::collected(&job.root) {
        fsx::write(&target, "")?;
        let own = build_xcconfig(job);
        let from_plugins = plugins.iter().map(|plugin| {
            plugin.platforms_dir(job.platform.plugin_folder()).join("build.xcconfig")
        });
        for source in std::iter::once(own).chain(from_plugins).filter(|f| f.exists()) {
            xcconfig::merge(&source, &target)?;
        }
        let add = |key: &str, value: &str| {
            fsx::write(extra.path(), format!("{key} = {value}\n"))?;
            xcconfig::merge(extra.path(), &target)
        };
        for (key, value) in compilation_cache(job) {
            add(key, &value)?;
        }
        const ENTITLEMENTS: &str = "CODE_SIGN_ENTITLEMENTS";
        let relative = entitlements(job);
        if xcconfig::value(&target, ENTITLEMENTS).is_none() && job.root.join(&relative).exists() {
            add(ENTITLEMENTS, &relative.to_string_lossy())?;
        }
    }
    Ok(())
}

fn plugin_packages(job: &Job, plugins: &[Dependency]) -> Vec<Package> {
    let mut packages = vec![];
    for plugin in plugins.iter().filter(|p| p.dir.join(crate::config::CONFIG_TS).exists()) {
        let Ok(config) = crate::config::read(&plugin.dir, None, &job.project.env) else {
            continue;
        };
        let listed = |platform: &str| {
            let packages = config.at(&format!("{platform}.SPMPackages"))?.to_json();
            packages.as_array().is_some_and(|all| !all.is_empty()).then_some(packages)
        };
        let found = listed(job.platform.name()).or_else(|| match job.platform {
            Platform::Tvos => listed("ios"),
            _ => None,
        });
        for package in found.iter().filter_map(|p| p.as_array()).flatten() {
            let in_app = package["path"]
                .as_str()
                .is_some_and(|path| fsx::resolve(&job.project.dir, path).exists());
            let base = if in_app { &job.project.dir } else { &plugin.dir };
            packages.extend(Package::parse_all(&serde_json::json!([package]), base));
        }
    }
    packages
}

fn prepare_dependencies(job: &Job, plugins: &[Dependency]) -> Result<()> {
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let id = quote(&job.project.id("ios"));
    project.set_product_setting(&job.project.name, None, "PRODUCT_BUNDLE_IDENTIFIER", id);
    project.save()?;
    let podfile = Podfile::new(job);
    podfile.assemble(plugins, &compilation_cache(job))?;
    if podfile.exists() {
        podfile.install()?;
        podfile.merge_settings()?;
    } else if !job.hosted {
        podfile.remove_unused(&xcodeproj(job)?)?;
    }
    keep_derived_data_inside(job)?;
    spm::apply(job, plugin_packages(job, plugins));
    Ok(())
}

/// Has Xcode build into the platforms folder, where the command line looks too.
fn keep_derived_data_inside(job: &Job) -> Result<()> {
    if job.hosted {
        return Ok(());
    }
    let name = &job.project.name;
    let project = job.root.join(format!("{name}.xcodeproj"));
    let pods = job.root.join(format!("{name}.xcworkspace"));
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    let workspaces = [(project.exists(), project.join("project.xcworkspace")), (pods.exists(), pods)];
    for (_, workspace) in workspaces.into_iter().filter(|(exists, _)| *exists) {
        let contents = workspace.join("contents.xcworkspacedata");
        if !contents.exists() {
            fsx::write(&contents, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Workspace version = \"1.0\">\n   <FileRef location = \"self:\">\n   </FileRef>\n</Workspace>\n")?;
        }
        let path = workspace
            .join("xcuserdata")
            .join(format!("{user}.xcuserdatad"))
            .join("WorkspaceSettings.xcsettings");
        let current: Dictionary = plists::read(&path).unwrap_or_default();
        let mut wanted = current.clone();
        wanted.insert("DerivedDataLocationStyle".into(), "WorkspaceRelativePath".into());
        wanted.insert("DerivedDataCustomLocation".into(), DERIVED_DATA.into());
        if wanted != current {
            plists::write(&path, &wanted)?;
        }
    }
    Ok(())
}

/// Brings the Xcode project in line with App_Resources, plugins and the config.
pub fn prepare(ctx: &Ctx, job: &Job, changes: Changes) -> Result<()> {
    let plugins = plugins::production_plugins(&job.project, job.platform.name())?;
    if !job.hosted {
        copy_resources(job)?;
    }
    if changes.require_prepare() || job.hosted {
        prepare_project(job, &plugins)?;
    }
    if changes.native {
        prepare_plugins(job, &plugins)?;
    }
    if changes.native || changes.config {
        merge_info_plists(job, &plugins)?;
        merge_entitlements(ctx, job, &plugins)?;
        merge_xcconfigs(job, &plugins)?;
        prepare_dependencies(job, &plugins)?;
    }
    Ok(())
}

fn warn_about_identifier(job: &Job) {
    let id = |path: &Path| plists::string(&plists::read(path).ok()?, "CFBundleIdentifier");
    let own = id(&own_resources(job).join("Info.plist")).filter(|id| !id.is_empty());
    let merged = info_plist(job);
    if own.is_some() && merged.exists() && own != id(&merged) {
        ui::warn("[WARNING]: The CFBundleIdentifier key inside the 'Info.plist' will be overriden by the 'id' set inside the \"nativescript.config.(js|ts)\".");
    }
}

pub fn build(_: &Ctx, job: &Job) -> Result<()> {
    keep_derived_data_inside(job)?;
    spm::ensure_resolved(job);
    xcodebuild::build(job)?;
    warn_about_identifier(job);
    Ok(())
}

pub fn clean(_: &Job) -> Result<()> {
    Ok(())
}
