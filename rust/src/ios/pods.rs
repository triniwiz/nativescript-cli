use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::{Captures, NoExpand, Regex};

use super::xcconfig;
use crate::errors::fail;
use crate::fsx;
use crate::native::{Job, Platform};
use crate::packages::semver;
use crate::plugins::Dependency;
use crate::proc::run;
use crate::ui;

const PODFILE: &str = "Podfile";
const HOOK_START: &str = "post_install do |installer|\n";
const END: &str = "# End Podfile\n";
const PLATFORM_HEADER: &str = "# NativeScriptPlatformSection";
const PLATFORM_FOOTER: &str = "# End NativeScriptPlatformSection";

/// A `platform :ios, '13.0'` line and the Podfile it came from.
#[derive(Debug, Clone, PartialEq)]
struct Target {
    content: String,
    version: Option<String>,
    path: String,
}

impl Target {
    fn section(&self) -> String {
        let version = self.version.as_ref().map_or(String::new(), |v| format!(" {v}"));
        format!(
            "{PLATFORM_HEADER} {} with{version}\n{}\n{PLATFORM_FOOTER}\n",
            self.path, self.content
        )
    }

    fn is_newer(&self, other: &Target) -> bool {
        let version = |t: &Target| t.version.as_deref().and_then(semver::coerce);
        matches!((version(self), version(other)), (Some(a), Some(b)) if a > b)
    }
}

fn hook_name(module: &str) -> String {
    let plain: String = module
        .replace('_', "___")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect();
    format!("post_install{plain}")
}

fn header(path: &Path) -> String {
    format!("# Begin Podfile - {}", path.display())
}

fn remove_section(text: &str, header: &str, end: &str) -> String {
    let header: Vec<String> = header.split('+').map(regex::escape).collect();
    let pattern = format!(r"{}[\s\S]*?{}", header.join(r"\\?\+"), regex::escape(end));
    Regex::new(&pattern).unwrap().replace_all(text, "").into_owned()
}

/// The native project's Podfile, assembled from the app's, plugins' and extensions'.
pub struct Podfile<'a> {
    job: &'a Job,
    pub path: PathBuf,
    app_podfile: PathBuf,
}

impl<'a> Podfile<'a> {
    pub fn new(job: &'a Job) -> Self {
        Self {
            job,
            path: job.root.join(PODFILE),
            app_podfile: job
                .project
                .resources_dir()
                .join(job.platform.title())
                .join(PODFILE),
        }
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    fn read(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap_or_default()
    }

    fn opening(&self) -> String {
        format!("use_frameworks!\n\ntarget \"{}\" do\n", self.job.project.name)
    }

    /// The Podfile without the target it is wrapped in.
    fn body(&self, text: &str) -> String {
        let Some(body) = text.strip_prefix(&self.opening()) else {
            return text.trim().into();
        };
        body.strip_suffix("\nend").unwrap_or(body).trim().into()
    }

    pub fn plugin_podfile(plugin: &Path) -> PathBuf {
        plugin.join(PODFILE)
    }

    /// Puts one module's Podfile into the project's, or takes it out when it is gone.
    fn apply(&self, module: &str, source: &Path) -> Result<()> {
        if !source.exists() {
            return self.remove(module, source);
        }
        let section = self.prepare(module, source)?;
        if self.read().trim().contains(&section.text) {
            return Ok(());
        }
        self.remove(module, source)?;
        let mut body = self.body(&self.read());
        if section.text.contains("post_install") && !section.hooks.is_empty() {
            body = add_hooks(&section.hooks, &body);
        }
        if let Some(target) = &section.target {
            body = self.add_target(target, &body);
        }
        let body = format!("{}\n\n{}\n", body.trim(), section.text.trim());
        fsx::write(
            &self.path,
            format!("{}{}\nend", self.opening(), body.trim()),
        )
    }

    pub fn remove(&self, module: &str, source: &Path) -> Result<()> {
        if !self.exists() {
            return Ok(());
        }
        let text = remove_section(&self.read(), &header(source), END);
        let hook = format!(r"(?m)^.*?{}.*?$\r?\n", hook_name(module));
        let text = Regex::new(&hook)?.replace_all(&text, "").into_owned();
        let text = remove_target(&text, source);
        let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let left = squeeze(&text);
        let empty = [
            String::new(),
            squeeze(&format!("{}{HOOK_START}end\nend", self.opening())),
            squeeze(&format!("{}\nend", self.opening())),
        ];
        match empty.contains(&left) {
            true => fsx::remove(&self.path),
            false => fsx::write(&self.path, text),
        }
    }

    fn prepare(&self, module: &str, source: &Path) -> Result<Section> {
        let mut hooks = vec![];
        let hook = Regex::new(r"post_install do *(?:\|(\w+)\|)?").unwrap();
        let original = fsx::read_text(source)?;
        let text = hook.replace_all(&original, |parts: &Captures| {
            let name = format!("{}_{}", hook_name(module), hooks.len());
            let parameter = parts.get(1).map(|p| p.as_str().to_string());
            let definition = match &parameter {
                Some(parameter) => format!("def {name} ({parameter})"),
                None => format!("def {name}"),
            };
            hooks.push(match parameter {
                Some(_) => format!("{name} installer"),
                None => name,
            });
            definition
        });
        let mut target = None;
        let platform = Regex::new(
            r#"(?m)^\s*?(platform\b\s*?:\s*?ios\b(?:,\s*?['"](.+)['"])?)"#,
        )
        .unwrap();
        let tvos = self.job.platform == Platform::Tvos;
        let retarget = |line: &str| {
            let ios = Regex::new(r"platform\s*:\s*ios\b").unwrap();
            match tvos {
                true => ios.replace(line, "platform :tvos").into_owned(),
                false => line.to_string(),
            }
        };
        let text = platform.replace_all(&text, |parts: &Captures| {
            target = Some(Target {
                content: retarget(&parts[1]),
                version: parts.get(2).map(|v| v.as_str().into()),
                path: source.display().to_string(),
            });
            format!("# {}", retarget(parts[0].trim()))
        });
        let mut text = text.into_owned();
        let override_pods = self.job.project.config.at("overridePods");
        if override_pods.is_some_and(|o| o.truthy()) && source != self.app_podfile {
            let app = std::fs::read_to_string(&self.app_podfile).unwrap_or_default();
            let pod = Regex::new(r#"(?m)^\s*pod\s*["'](.*?)['"].*$"#).unwrap();
            for name in pod.captures_iter(&app).map(|c| c[1].to_string()) {
                let line = format!(r#"(?m)^[ ]*pod\s*["']{}['"].*$"#, regex::escape(&name));
                text = Regex::new(&line)?.replace_all(&text, "#$0").into_owned();
            }
        }
        Ok(Section {
            text: format!("{}\n{text}\n{END}", header(source)),
            hooks,
            target,
        })
    }

    fn add_target(&self, target: &Target, body: &str) -> String {
        let Some((section, current)) = target_section(body) else {
            return format!("{}\n\n{}", body.trim(), target.section());
        };
        let app = self.job.project.resources_dir().join("iOS").join(PODFILE);
        let app = app.display().to_string();
        let from_app = current.path != app && target.path == app;
        if !from_app && target.version.is_some() && !target.is_newer(&current) {
            return body.into();
        }
        ui::warn(format!(
            "Multiple identical platforms with different versions have been detected during the processing of podfiles. The current platform's content \"{}\" from {} will be replaced with \"{}\" from {}",
            current.content, current.path, target.content, target.path
        ));
        body.replacen(&section, target.section().trim(), 1)
    }

    /// Collects every Podfile there is.
    pub fn assemble(&self, plugins: &[Dependency], settings: &[(&str, String)]) -> Result<()> {
        for plugin in plugins {
            let dir = plugin.platforms_dir(self.job.platform.plugin_folder());
            if dir.exists() {
                self.apply(&plugin.name, &Self::plugin_podfile(&dir))?;
            }
        }
        if self.exists() || self.app_podfile.exists() {
            self.apply("NSPodfileBase", &self.app_podfile)?;
        }
        self.apply_architectures()?;
        self.apply_settings(settings)?;
        self.apply_extensions()
    }

    fn apply_architectures(&self) -> Result<()> {
        if super::xcode::major() != Some(12) {
            return Ok(());
        }
        self.apply_generated(
            "NativeScript-CLI-Architecture-Exclusions",
            "Podfile-exclusions",
            r#"post_install do |installer|
  installer.pods_project.build_configurations.each do |config|
    config.build_settings.delete "VALID_ARCHS"
    config.build_settings["EXCLUDED_ARCHS_x86_64"] = "arm64 arm64e"
    config.build_settings["EXCLUDED_ARCHS[sdk=iphonesimulator*]"] = "i386 armv6 armv7 armv7s armv8 $(EXCLUDED_ARCHS_$(NATIVE_ARCH_64_BIT))"
    config.build_settings["EXCLUDED_ARCHS[sdk=iphoneos*]"] = "i386 armv6 armv7 armv7s armv8 x86_64"
  end
end"#,
        )
    }

    fn apply_generated(&self, module: &str, file: &str, text: &str) -> Result<()> {
        let path = self.job.root.join(file);
        fsx::write(&path, text)?;
        let applied = self.apply(module, &path);
        fsx::remove(&path)?;
        applied
    }

    fn apply_settings(&self, settings: &[(&str, String)]) -> Result<()> {
        const MODULE: &str = "NativeScript-CLI-Build-Settings";
        const FILE: &str = "Podfile-build-settings";
        self.remove(MODULE, &self.job.root.join(FILE))?;
        if !self.exists() {
            return Ok(());
        }
        let ruby = |text: &str| format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"));
        let mut lines: Vec<String> = settings
            .iter()
            .map(|(k, v)| format!("        config.build_settings[{}] = {}", ruby(k), ruby(v)))
            .collect();
        let target = xcconfig::value(&super::project::build_xcconfig(self.job), "IPHONEOS_DEPLOYMENT_TARGET")
            .filter(|t| t.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())));
        if let Some(target) = target {
            let target = ruby(&target);
            lines.extend([
                "        current = config.build_settings[\"IPHONEOS_DEPLOYMENT_TARGET\"]".into(),
                format!("        if current.nil? || (Gem::Version.correct?(current) && Gem::Version.new(current) < Gem::Version.new({target}))"),
                format!("          config.build_settings[\"IPHONEOS_DEPLOYMENT_TARGET\"] = {target}"),
                "        end".into(),
            ]);
        }
        if lines.is_empty() {
            return Ok(());
        }
        let text = format!(
            r#"post_install do |installer|
  projects = installer.respond_to?(:generated_projects) ? installer.generated_projects.to_a : []
  projects = [installer.pods_project] if projects.empty?
  projects.compact.each do |project|
    project.targets.each do |target|
      target.build_configurations.each do |config|
{}
      end
    end
  end
end"#,
            lines.join("\n")
        );
        self.apply_generated(MODULE, FILE, &text)
    }

    fn apply_extensions(&self) -> Result<()> {
        let folder = self.job.project.resources_dir().join("iOS/extensions");
        if !folder.exists() || !self.exists() {
            return Ok(());
        }
        let mut text = self.read();
        for name in super::targets::folders(&folder) {
            let source = folder.join(&name).join(PODFILE);
            let header = format!("{}\ntarget \"{}\" do", header(&source), name.trim());
            let end = format!("end\n{END}");
            text = remove_section(&text, &header, &end);
            if source.exists() {
                let pods = fsx::read_text(&source)?;
                text.push_str(&format!("\n{header}\n{pods}\n{end}"));
            }
        }
        fsx::write(&self.path, text)
    }

    pub fn install(&self) -> Result<()> {
        ui::info("Installing pods...");
        let (tool, code) = pod(&["install".into()], &self.job.root)?;
        if code == 0 {
            return Ok(());
        }
        let hint = match code {
            31 => "For more information on resolving CocoaPod issues in NativeScript read.",
            _ => "",
        };
        Err(fail(format!("'{tool} install' command failed.\n{hint}")))
    }

    /// Adds what CocoaPods wants the app built with to the plugins' settings.
    pub fn merge_settings(&self) -> Result<()> {
        let name = format!("Pods-{}", self.job.project.name);
        let folder = self.job.root.join("Pods/Target Support Files").join(&name);
        if !folder.exists() {
            return Ok(());
        }
        for (build, path) in xcconfig::collected(&self.job.root) {
            xcconfig::merge(&folder.join(format!("{name}.{build}.xcconfig")), &path)?;
        }
        Ok(())
    }

    /// Undoes what an earlier `pod install` did once no pods are left.
    pub fn remove_unused(&self, xcodeproj: &Path) -> Result<()> {
        let lock = self.job.root.join("Podfile.lock");
        if self.exists() || !lock.exists() {
            return Ok(());
        }
        ui::info("Removing pods that are no longer used...");
        let args = ["deintegrate".into(), xcodeproj.display().to_string()];
        let (tool, code) = pod(&args, &self.job.root)?;
        if code != 0 {
            return Err(fail(format!("'{tool} deintegrate' command failed.")));
        }
        fsx::remove(&xcodeproj.with_extension("xcworkspace"))?;
        fsx::remove(&lock)
    }
}

struct Section {
    text: String,
    hooks: Vec<String>,
    target: Option<Target>,
}

fn add_hooks(hooks: &[String], body: &str) -> String {
    let calls: Vec<String> = hooks.iter().map(|hook| format!("  {hook}")).collect();
    let calls = calls.join("\n");
    let Some(start) = body.find(HOOK_START) else {
        let gap = if body.is_empty() { "" } else { "\n\n" };
        return format!("{body}{gap}{HOOK_START}{calls}\nend");
    };
    let from = start + HOOK_START.len();
    let end = Regex::new(r"\bend\b")
        .unwrap()
        .find(&body[from..])
        .map_or(body.len(), |m| from + m.start());
    format!("{}{calls}\n{}", &body[..end], &body[end..])
}

fn target_section(text: &str) -> Option<(String, Target)> {
    let pattern = format!(
        r#"{PLATFORM_HEADER} ([\s\S]*?)with[\s\S]*?\n([\s\S]*?(?:,\s*?['"](.+)['"])?)\n{PLATFORM_FOOTER}"#
    );
    let parts = Regex::new(&pattern).unwrap().captures(text)?;
    let target = Target {
        path: parts[1].trim().into(),
        content: parts[2].into(),
        version: parts.get(3).map(|v| v.as_str().into()),
    };
    Some((parts[0].into(), target))
}

/// Replaces the platform a removed Podfile asked for by the next best one.
fn remove_target(text: &str, source: &Path) -> String {
    let Some((section, current)) = target_section(text) else {
        return text.into();
    };
    if current.path != source.display().to_string() {
        return text.into();
    }
    let podfile = Regex::new(r"# Begin Podfile - (.*)\n([\s\S]*?)# End Podfile").unwrap();
    let platform = Regex::new(
        r#"(?m)^\s*?#\s*?(platform\b\s*?:\s*?(?:ios|tvos)\b(?:,\s*?['"](.+)['"])?)"#,
    )
    .unwrap();
    let mut chosen: Option<Target> = None;
    for parts in podfile.captures_iter(text) {
        let Some(line) = platform.captures(&parts[2]) else { continue };
        let target = Target {
            content: line[1].into(),
            version: line.get(2).map(|v| v.as_str().into()),
            path: parts[1].into(),
        };
        if target.version.is_none() {
            chosen = Some(target);
            break;
        }
        if chosen.as_ref().is_none_or(|c| target.is_newer(c)) {
            chosen = Some(target);
        }
    }
    let replacement = chosen.map_or(String::new(), |t| t.section());
    Regex::new(&format!(r"{}\r?\n", regex::escape(&section)))
        .unwrap()
        .replace_all(text, NoExpand(&replacement))
        .into_owned()
}

fn pod(args: &[String], cwd: &Path) -> Result<(&'static str, i32)> {
    if cfg!(target_arch = "aarch64")
        && let Err(error) = run("pod").arg("--version").try_capture()
    {
        // An Intel-only Ruby on Apple silicon needs Rosetta asked for by name.
        if !error.to_string().contains("Bad CPU type") {
            return Err(error);
        }
        let code = run("arch").args(["-x86_64", "pod"]).args(args).cwd(cwd).status()?;
        return Ok(("arch", code));
    }
    Ok(("pod", run("pod").args(args).cwd(cwd).status()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::Ctx;
    use serde_json::json;

    fn job(config: &str) -> (tempfile::TempDir, Job) {
        let (dir, project) = crate::project::tests::sample(json!({}), config);
        let ctx = Ctx::new(Default::default(), "", vec![]);
        let job = Job::new(&ctx, &project, Platform::Ios);
        (dir, job)
    }

    #[test]
    fn podfiles_come_together_and_apart() {
        let (dir, job) = job("export default { id: 'a.b' }");
        let podfile = Podfile::new(&job);
        let (one, two) = (dir.path().join("one/Podfile"), dir.path().join("two/Podfile"));
        fsx::write(&one, "platform :ios, '12.0'\npod 'A'\npost_install do |i|\n  i.x\nend\n").unwrap();
        fsx::write(&two, "platform :ios, '14.0'\npod 'B'\npost_install do\n  y\nend\n").unwrap();
        podfile.apply("p-one", &one).unwrap();
        let only_one = podfile.read();
        assert_eq!(
            only_one,
            format!(
                "use_frameworks!\n\ntarget \"myapp\" do\npost_install do |installer|\n  post_installp_one_0 installer\nend\n\n# NativeScriptPlatformSection {0} with 12.0\nplatform :ios, '12.0'\n# End NativeScriptPlatformSection\n\n# Begin Podfile - {0}\n# platform :ios, '12.0'\npod 'A'\ndef post_installp_one_0 (i)\n  i.x\nend\n\n# End Podfile\nend",
                one.display()
            )
        );
        podfile.apply("p_two", &two).unwrap();
        let both = podfile.read();
        assert!(both.contains("  post_installp_one_0 installer\n  post_installp___two_0\nend"));
        assert!(both.contains("with 14.0") && !both.contains("with 12.0"));
        podfile.apply("p_two", &two).unwrap();
        assert_eq!(podfile.read(), both);
        podfile.remove("p_two", &two).unwrap();
        assert!(podfile.read().contains("with 12.0"));
        podfile.remove("p-one", &one).unwrap();
        assert!(!podfile.exists());
    }

    #[test]
    fn the_app_can_override_pods() {
        let (dir, job) = job("export default { id: 'a.b', overridePods: true }");
        let podfile = Podfile::new(&job);
        fsx::write(&podfile.app_podfile, "pod 'A', '2'\n").unwrap();
        let plugin = dir.path().join("Podfile");
        fsx::write(&plugin, "pod 'A'\npod 'B'\n").unwrap();
        podfile.apply("p", &plugin).unwrap();
        assert!(podfile.read().contains("\n#pod 'A'\npod 'B'\n"));
    }
}
