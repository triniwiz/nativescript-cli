use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use nodejs_semver::Version;
use regex::Regex;
use serde_json::{Value, json};

use super::pbx::{Dict, Item, quote, unquote};
use super::project::{derived_data, pbxproj};
use super::xcodebuild::project_args;
use super::xcodeproj::XcodeProject;
use crate::errors::fail;
use crate::fsx;
use crate::native::Job;
use crate::packages::semver;
use crate::proc::{self, run};
use crate::settings::home;
use crate::ui;

const RECORD: &str = ".ns-swift-packages.json";
const REFERENCES: [&str; 2] = ["XCRemoteSwiftPackageReference", "XCLocalSwiftPackageReference"];
const PRODUCTS: &str = "XCSwiftPackageProductDependency";
const LARGE_CLONE: u64 = 250 * 1024 * 1024;
const TAIL: usize = 25;

#[derive(Debug, Clone, PartialEq)]
enum Source {
    Local(PathBuf),
    Remote { url: String, version: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Package {
    pub name: String,
    source: Source,
    products: Vec<String>,
    embedded: Vec<String>,
    targets: Vec<String>,
}

impl Package {
    fn parse(json: &Value, base: &Path) -> Option<Self> {
        let texts = |key: &str| -> Vec<String> {
            json[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        };
        let text = |key: &str| json[key].as_str().unwrap_or_default().to_string();
        Some(Self {
            name: json["name"].as_str()?.into(),
            source: match json["path"].as_str() {
                Some(path) => Source::Local(fsx::resolve(base, path)),
                None => Source::Remote {
                    url: text("repositoryURL"),
                    version: text("version"),
                },
            },
            products: texts("libs"),
            embedded: texts("embed"),
            targets: texts("targets"),
        })
    }

    pub fn parse_all(json: &Value, base: &Path) -> Vec<Self> {
        json.as_array()
            .into_iter()
            .flatten()
            .filter_map(|package| Self::parse(package, base))
            .collect()
    }

    fn describe(&self) -> String {
        match &self.source {
            Source::Local(path) => format!("  {} (local: {})", self.name, path.display()),
            Source::Remote { url, version } => format!("  {} ({version} · {url})", self.name),
        }
    }

    /// Section, comment and body of the package's entry in the project.
    fn reference(&self, root: &Path) -> (&'static str, String, Dict) {
        match &self.source {
            Source::Local(path) => {
                let relative = fsx::relative(root, path).display().to_string();
                let object = Dict::default()
                    .with("isa", REFERENCES[1])
                    .with("relativePath", quote(&relative));
                (REFERENCES[1], format!("{} \"{relative}\"", REFERENCES[1]), object)
            }
            Source::Remote { url, version } => {
                let mut requirement = Dict::default();
                for (key, value) in classify(version) {
                    requirement.set(key, quote(&value));
                }
                let object = Dict::default()
                    .with("isa", REFERENCES[0])
                    .with("repositoryURL", quote(url))
                    .with("requirement", requirement);
                (REFERENCES[0], format!("{} \"{}\"", REFERENCES[0], self.name), object)
            }
        }
    }
}

/// Turns an npm style version into the requirement Xcode writes.
fn classify(version: &str) -> Vec<(&'static str, String)> {
    let of = |kind: &str, rest: &[(&'static str, String)]| {
        let mut all = vec![("kind", kind.to_string())];
        all.extend_from_slice(rest);
        all
    };
    if let Some(revision) = version.strip_prefix('#') {
        return of("revision", &[("revision", revision.into())]);
    }
    if semver::valid(version) {
        return of("exactVersion", &[("version", version.into())]);
    }
    let Some(range) = semver::range(version) else {
        return of("branch", &[("branch", version.into())]);
    };
    let minimum = range.min_version().as_ref().map(Version::to_string).unwrap_or_default();
    let from = ("minimumVersion", minimum.clone());
    if version.starts_with('^') {
        return of("upToNextMajorVersion", &[from]);
    }
    if version.starts_with('~') {
        return of("upToNextMinorVersion", &[from]);
    }
    let maximum = semver::coerce(&version.replacen(&minimum, "", 1)).map(|v| v.to_string());
    match maximum.filter(|m| *m != minimum) {
        Some(maximum) => of("versionRange", &[from, ("maximumVersion", maximum)]),
        None => of("upToNextMajorVersion", &[from]),
    }
}

fn location(reference: &Dict) -> String {
    let key = if reference.contains("relativePath") { "relativePath" } else { "repositoryURL" };
    unquote(reference.text(key))
}

/// Id and location of every package the project refers to.
fn locations(project: &XcodeProject) -> Vec<(String, String)> {
    REFERENCES
        .iter()
        .filter_map(|kind| project.section(kind))
        .flat_map(Dict::dicts)
        .map(|(id, reference)| (id.to_string(), location(reference)))
        .collect()
}

fn can_embed(project: &XcodeProject, target: &str) -> bool {
    const EMBEDDING: [&str; 3] = [
        "com.apple.product-type.application",
        "com.apple.product-type.application.on-demand-install-capable",
        "com.apple.product-type.watchkit2-extension",
    ];
    project
        .targets()
        .iter()
        .any(|t| t.id == target && EMBEDDING.contains(&t.product_type.as_str()))
}

fn put(items: &mut Vec<Item>, id: &str, comment: &str) {
    match items.iter_mut().find(|i| i.is(id)) {
        Some(item) => item.comment = Some(comment.into()),
        None => items.push(Item::reference(id, comment)),
    }
}

/// The id of the entry with this comment that `matches`, or a new one.
fn entry_id(
    project: &XcodeProject,
    section: &str,
    comment: &str,
    matches: impl Fn(&Dict) -> bool,
) -> String {
    project
        .section(section)
        .and_then(|s| {
            s.dicts()
                .find(|(id, object)| s.comment(id) == comment && matches(object))
                .map(|(id, _)| id.to_string())
        })
        .unwrap_or_else(|| project.new_id())
}

/// The target's own phase with the given kind, matching `matches`.
fn own_phase(
    project: &mut XcodeProject,
    target: &str,
    kind: &str,
    matches: impl Fn(&Dict) -> bool,
) -> Option<String> {
    let phases = project.target_mut(target).items("buildPhases").to_vec();
    let section = project.section(kind)?;
    phases
        .iter()
        .map(|p| p.value.text())
        .find(|id| section.dict(id).is_some_and(&matches))
        .map(String::from)
}

fn copies_frameworks(phase: &Dict) -> bool {
    unquote(phase.text("dstSubfolderSpec")) == "10"
}

fn link(project: &mut XcodeProject, target: &str, package: &Package, root: &Path) -> bool {
    let Some(frameworks) = own_phase(project, target, "PBXFrameworksBuildPhase", |_| true) else {
        ui::warn(format!(
            "SPM: target for package \"{}\" has no Frameworks build phase — skipping.",
            package.name
        ));
        return false;
    };
    let (section, comment, object) = package.reference(root);
    let known = locations(project).into_iter().find(|(_, l)| *l == location(&object));
    let reference = match known {
        Some((id, _)) => id,
        None => entry_id(project, section, &comment, |_| true),
    };
    project.section_mut(section).set_commented(&reference, &comment, object);
    put(project.project_mut().list_mut("packageReferences"), &reference, &comment);

    for name in package.embedded.iter().filter(|e| !package.products.contains(e)) {
        ui::warn(format!(
            "SPM: package \"{}\" lists \"{name}\" in embed but not in libs — only linked products can be embedded; skipping.",
            package.name
        ));
    }
    let embeds = can_embed(project, target);
    for product in &package.products {
        let dependency = entry_id(project, PRODUCTS, product, |o| o.text("package") == reference);
        let object = Dict::default()
            .with("isa", PRODUCTS)
            .with_reference("package", &reference, &comment)
            .with("productName", quote(product));
        project.section_mut(PRODUCTS).set_commented(&dependency, product, object);
        put(
            project.target_mut(target).list_mut("packageProductDependencies"),
            &dependency,
            product,
        );
        let linked = format!("{product} in Frameworks");
        let file = Dict::default()
            .with("isa", "PBXBuildFile")
            .with_reference("productRef", &dependency, product);
        let id = build_file(project, &linked, &dependency, file.clone());
        let phase = project.section_mut("PBXFrameworksBuildPhase").dict_mut(&frameworks);
        put(phase.list_mut("files"), &id, &linked);

        let embedded = format!("{product} in Embed Frameworks");
        if !embeds || !package.embedded.contains(product) {
            unembed(project, target, &dependency, &embedded);
            continue;
        }
        let phase = own_phase(project, target, "PBXCopyFilesBuildPhase", |phase| {
            copies_frameworks(phase) && unquote(phase.text("name")) == "Embed Frameworks"
        });
        let phase = phase.unwrap_or_else(|| {
            let copies = Some((10, ""));
            project.add_phase("PBXCopyFilesBuildPhase", "Embed Frameworks", target, copies)
        });
        let signed = Dict::default().with("ATTRIBUTES", vec![Item::text("CodeSignOnCopy")]);
        let id = build_file(project, &embedded, &dependency, file.with("settings", signed));
        let phase = project.section_mut("PBXCopyFilesBuildPhase").dict_mut(&phase);
        put(phase.list_mut("files"), &id, &embedded);
    }
    true
}

fn build_file(project: &mut XcodeProject, comment: &str, product: &str, object: Dict) -> String {
    let id = entry_id(project, "PBXBuildFile", comment, |o| o.text("productRef") == product);
    project.section_mut("PBXBuildFile").set_commented(&id, comment, object);
    id
}

fn unembed(project: &mut XcodeProject, target: &str, product: &str, comment: &str) {
    let Some(phase) = own_phase(project, target, "PBXCopyFilesBuildPhase", copies_frameworks) else {
        return;
    };
    let id = entry_id(project, "PBXBuildFile", comment, |o| o.text("productRef") == product);
    project
        .section_mut("PBXCopyFilesBuildPhase")
        .dict_mut(&phase)
        .list_mut("files")
        .retain(|i| !i.is(&id));
    let listed = project
        .section("PBXCopyFilesBuildPhase")
        .into_iter()
        .flat_map(Dict::dicts)
        .any(|(_, phase)| phase.items("files").iter().any(|i| i.is(&id)));
    if !listed {
        project.section_mut("PBXBuildFile").remove(&id);
    }
}

/// Links packages to the targets named; returns whether any were.
pub fn add(project: &mut XcodeProject, root: &Path, wanted: &[(String, &Package)]) -> bool {
    let mut embedded = HashSet::new();
    let mut only_linked: Vec<(&str, Vec<&str>)> = vec![];
    let mut added = false;
    for (name, package) in wanted {
        let Some(target) = project.target(name) else {
            let file = project.path.file_name().unwrap_or_default().to_string_lossy();
            ui::warn(format!(
                "SPM: target \"{name}\" not found in {file} — skipping package \"{}\".",
                package.name
            ));
            continue;
        };
        if !link(project, &target.id, package, root) {
            continue;
        }
        added = true;
        if package.embedded.is_empty() {
            continue;
        }
        if can_embed(project, &target.id) {
            embedded.insert(&package.name);
        } else if let Some((_, names)) = only_linked.iter_mut().find(|(p, _)| *p == package.name) {
            names.push(name);
        } else {
            only_linked.push((&package.name, vec![name]));
        }
    }
    for (package, targets) in only_linked {
        if !embedded.contains(&package.to_string()) {
            ui::warn(format!(
                "SPM: package \"{package}\" lists products in embed, but its targets ({}) load frameworks from the app or WatchKit extension that hosts them. Add the package to that target too, or the products fail to load at launch.",
                targets.join(", ")
            ));
        }
    }
    added
}

/// Brings the packages this tool added in line with the ones wanted now.
fn sync(job: &Job, wanted: &[(String, &Package)]) -> Result<bool> {
    let record = job.root.join(RECORD);
    let recorded: Vec<String> = fsx::try_json(&record)
        .and_then(|json| serde_json::from_value(json).ok())
        .unwrap_or_default();
    let current: Vec<String> =
        wanted.iter().map(|(_, p)| location(&p.reference(&job.root).2)).collect();
    if recorded.is_empty() && wanted.is_empty() {
        return Ok(false);
    }
    let mut project = XcodeProject::open(&pbxproj(job)?)?;
    let before = locations(&project);
    let stale: HashSet<String> = before
        .iter()
        .filter(|(_, l)| recorded.contains(l) && !current.contains(l))
        .map(|(id, _)| id.clone())
        .collect();
    let removed = !stale.is_empty();
    project.remove_objects(stale);
    let foreign: Vec<&String> =
        before.iter().map(|(_, l)| l).filter(|l| !recorded.contains(l)).collect();
    let added = add(&mut project, &job.root, wanted);
    if removed || added {
        project.save()?;
    }
    let mut own: Vec<String> = vec![];
    for (_, location) in locations(&project) {
        if current.contains(&location) && !foreign.contains(&&location) && !own.contains(&location) {
            own.push(location);
        }
    }
    if !recorded.is_empty() || !own.is_empty() {
        fsx::write_json(&record, &json!(own))?;
    }
    Ok(removed || added)
}

/// Applies the packages the app and its plugins ask for; problems are only warnings.
pub fn apply(job: &Job, from_plugins: Vec<Package>) {
    let key = format!("{}.SPMPackages", job.platform.name());
    let own = job.project.config.at(&key).map_or(Value::Null, |v| v.to_json());
    let mut packages = Package::parse_all(&own, &job.project.dir);
    for package in from_plugins {
        if packages.iter().all(|p| p.name != package.name) {
            packages.push(package);
        }
    }
    if !packages.is_empty() {
        let lines: Vec<String> = packages.iter().map(Package::describe).collect();
        ui::info(format!("Swift Packages:\n{}", lines.join("\n")));
    }
    let mut wanted = vec![];
    for package in &packages {
        if let Source::Local(path) = &package.source
            && !path.exists()
        {
            ui::warn(format!(
                "SPM: local package path for \"{}\" does not exist: {} — Xcode will fail to resolve it.",
                package.name,
                path.display()
            ));
        }
        wanted.push((job.project.name.clone(), package));
        wanted.extend(package.targets.iter().map(|t| (t.clone(), package)));
    }
    let applied = sync(job, &wanted).and_then(|changed| match changed {
        true => resolve(job),
        false => Ok(()),
    });
    if let Err(error) = applied {
        ui::warn(format!("Failed to apply Swift Package dependencies: {error:#}"));
    }
}

fn package_in(line: &str) -> Option<String> {
    let url = Regex::new(r"https?://[^\s)]+").unwrap().find(line)?.as_str();
    let name = url.trim_end_matches('/').rsplit('/').next()?;
    Some(name.trim_end_matches(".git").into())
}

/// What a line of xcodebuild's output says it is busy with.
fn activity(line: &str) -> Option<String> {
    let lower = line.trim().to_lowercase();
    let named = |verb: &str| match package_in(line) {
        Some(name) => format!("{verb} Swift Packages ({name})"),
        None => format!("{verb} Swift Packages"),
    };
    Some(if lower.contains("downloading binary artifact") {
        match lower.contains("ios-spm") || lower.contains("nativescript") {
            true => "Downloading the NativeScript runtime (first build only)".into(),
            false => "Downloading Swift Package binaries (first build only)".into(),
        }
    } else if lower.starts_with("fetching") {
        named("Fetching")
    } else if lower.starts_with("cloning") {
        named("Cloning")
    } else if lower.contains("computing version for") {
        "Computing package versions".into()
    } else if lower.contains("resolve package graph") {
        "Resolving Swift Package graph".into()
    } else if lower.contains("resolved source packages") {
        "Finalizing Swift Package dependencies".into()
    } else {
        return None;
    })
}

fn elapsed(since: Instant) -> String {
    let seconds = since.elapsed().as_secs_f64().round() as u64;
    format!("({}m {}s)", seconds / 60, seconds % 60)
}

fn bytes(count: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = count as f64 / MB;
    match mb {
        mb if mb >= 1024.0 => format!("{:.2} GB", mb / 1024.0),
        mb if mb >= 1.0 => format!("{mb:.0} MB"),
        mb => format!("{:.0} KB", mb * 1024.0),
    }
}

fn clone_size(package: &str) -> u64 {
    let cache = home().join("Library/Caches/org.swift.swiftpm/repositories");
    fsx::list(&cache)
        .iter()
        .filter(|name| *name == package || name.starts_with(&format!("{package}-")))
        .map(|name| fsx::size(&cache.join(name)))
        .sum()
}

fn resolve(job: &Job) -> Result<()> {
    let command = run("xcodebuild")
        .args(project_args(job))
        .args(["-destination", "generic/platform=iOS", "-resolvePackageDependencies"])
        .cwd(&job.project.dir);
    if ui::enabled(ui::Level::Debug) {
        ui::info("Resolving Swift Package dependencies...");
        return command.inherit();
    }
    let started = Instant::now();
    let status = ui::Status { silent: false };
    let mut busy_with = "Resolving Swift Package dependencies".to_string();
    let mut spinner = status.spin(&format!("{busy_with}… {}", ui::style("2", &elapsed(started))));
    let (mut fetching, mut fetched, mut noted, mut ticks) = (None, 0, false, 0);
    let mut tail: Vec<String> = vec![];

    let mut child = command
        .command()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let (sender, lines) = std::sync::mpsc::channel();
    let streams: [Option<Box<dyn std::io::Read + Send>>; 2] = [
        child.stdout.take().map(|s| Box::new(s) as _),
        child.stderr.take().map(|s| Box::new(s) as _),
    ];
    for stream in streams.into_iter().flatten() {
        let sender = sender.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
    }
    drop(sender);
    loop {
        match lines.recv_timeout(Duration::from_secs(1)) {
            Ok(line) => {
                if !line.trim().is_empty() {
                    tail.push(line.trim().into());
                    tail.drain(..tail.len().saturating_sub(TAIL));
                }
                let Some(described) = activity(&line) else { continue };
                fetching = described.starts_with("Fetching").then(|| package_in(&line)).flatten();
                fetched = 0;
                busy_with = described;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                ticks += 1;
                if let Some(package) = fetching.as_ref().filter(|_| ticks % 5 == 0) {
                    fetched = clone_size(package);
                    if fetched >= LARGE_CLONE && !noted {
                        noted = true;
                        drop(spinner);
                        status.info(&ui::yellow(&format!(
                            "the \"{package}\" package is hosted in a repository with a large git history — SwiftPM clones the entire repository on first fetch, which can take a long time.\n  cache: {}",
                            home().join("Library/Caches/org.swift.swiftpm/repositories").display()
                        )));
                        spinner = status.spin("");
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let size = match fetched {
            0 => String::new(),
            size => format!(" — {} of git history fetched", bytes(size)),
        };
        spinner.set(&format!("{busy_with}…{size} {}", ui::style("2", &elapsed(started))));
    }
    let code = child.wait()?.code().unwrap_or(-1);
    drop(spinner);
    if code == 0 {
        status.succeed(&format!(
            "{} {}",
            ui::green("Swift Package dependencies resolved"),
            ui::style("2", &elapsed(started))
        ));
        return Ok(());
    }
    status.fail(&ui::red("Failed to resolve Swift Package dependencies"));
    if !tail.is_empty() {
        ui::info(ui::style("2", "xcodebuild output (last lines):"));
        tail.iter().for_each(|line| ui::info(ui::style("2", &format!("  {line}"))));
    }
    Err(fail(format!("Command xcodebuild failed with exit code {code}")))
}

pub fn resolved_files(job: &Job) -> [PathBuf; 2] {
    let name = &job.project.name;
    [
        format!("{name}.xcworkspace"),
        format!("{name}.xcodeproj/project.xcworkspace"),
    ]
    .map(|workspace| job.root.join(workspace).join("xcshareddata/swiftpm/Package.resolved"))
}

/// Resolves packages ahead of a build, so its progress can be shown.
pub fn ensure_resolved(job: &Job) {
    let has_packages = pbxproj(job)
        .and_then(|path| fsx::read_text(&path))
        .is_ok_and(|text| REFERENCES.iter().any(|r| text.contains(r)));
    let resolved = resolved_files(job).iter().any(|f| f.exists())
        && derived_data(job).join("SourcePackages").exists();
    if has_packages && !resolved && proc::exists("xcodebuild") {
        let _ = resolve(job);
    }
}

/// Swift macros need explicit modules off to build.
pub fn uses_macros(job: &Job) -> bool {
    resolved_files(job)
        .iter()
        .filter_map(|file| fsx::try_json(file))
        .any(|json| {
            let pins = match &json["pins"] {
                Value::Null => &json["object"]["pins"],
                pins => pins,
            };
            pins.as_array().into_iter().flatten().any(|pin| {
                let url = pin["location"].as_str().or(pin["repositoryURL"].as_str());
                let name = url.map(|u| u.trim_end_matches('/').trim_end_matches(".git"));
                pin["identity"].as_str().is_some_and(|i| i.eq_ignore_ascii_case("swift-syntax"))
                    || name.is_some_and(|n| n.to_lowercase().ends_with("/swift-syntax"))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ios::xcodeproj::tests::sample;

    #[test]
    fn versions_become_requirements() {
        let of = |version| {
            classify(version).into_iter().map(|(_, v)| v).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(of("1.2.3"), "exactVersion 1.2.3");
        assert_eq!(of("^1.2.3"), "upToNextMajorVersion 1.2.3");
        assert_eq!(of("~1.2"), "upToNextMinorVersion 1.2.0");
        assert_eq!(of("1.2.3 - 2.0.0"), "versionRange 1.2.3 2.0.0");
        assert_eq!(of("#abc"), "revision abc");
        assert_eq!(of("main"), "branch main");
    }

    #[test]
    fn packages_are_linked_once_and_embedded_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = sample(dir.path());
        let root = project.source_root();
        let json = json!([{
            "name": "Kit",
            "repositoryURL": "https://example.com/kit.git",
            "version": "1.0.0",
            "libs": ["Kit", "KitUI"],
            "embed": ["KitUI"],
        }]);
        let mut packages = Package::parse_all(&json, &root);
        let mut link = |packages: &[Package]| {
            assert!(add(&mut project, &root, &[("app".into(), &packages[0])]));
            project.save().unwrap();
            fsx::read_text(&project.path).unwrap()
        };
        let first = link(&packages);
        assert_eq!(link(&packages), first);
        assert_eq!(first.matches("KitUI in Embed Frameworks").count(), 2);
        packages[0].embedded.clear();
        assert!(!link(&packages).contains("in Embed Frameworks"));
    }

    #[test]
    fn progress_is_described() {
        assert_eq!(
            activity("Fetching from https://github.com/a/kit.git").unwrap(),
            "Fetching Swift Packages (kit)"
        );
        assert_eq!(activity("note: x"), None);
    }
}
