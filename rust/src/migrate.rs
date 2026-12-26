use std::path::{Path, PathBuf};

use anyhow::Result;
use rayon::prelude::*;
use serde_json::{Map, Value, json};

use crate::commands::clean::clean_paths;
use crate::commands::create::cli_dependency;
use crate::config::{self, CONFIG_JS, CONFIG_LEGACY, CONFIG_TS, ConfigFile, Js};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::sha1;
use crate::packages::{self, installed_version, semver};
use crate::proc::run;
use crate::project::Project;
use crate::ui::{self, Status};

const STATUS: Status = Status { silent: false };
const BACKUP: &str = ".migration_backup";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    Webpack,
    Vue,
    Angular,
    Svelte,
    OldTests,
    Tests,
}

#[derive(Debug, Clone, Copy)]
struct Rule {
    name: &'static str,
    min: Option<&'static str>,
    wanted: Option<&'static str>,
    replacement: Option<&'static str>,
    dev: bool,
    add: bool,
    remove: bool,
    exact: bool,
    action: Option<Action>,
}

const fn rule(name: &'static str) -> Rule {
    Rule {
        name,
        min: None,
        wanted: None,
        replacement: None,
        dev: false,
        add: false,
        remove: false,
        exact: false,
        action: None,
    }
}

impl Rule {
    const fn from(mut self, min: &'static str) -> Self {
        self.min = Some(min);
        self
    }
    const fn to(mut self, wanted: &'static str) -> Self {
        self.wanted = Some(wanted);
        self
    }
    const fn becomes(mut self, name: &'static str) -> Self {
        self.replacement = Some(name);
        self
    }
    const fn dev(mut self) -> Self {
        self.dev = true;
        self
    }
    const fn add(mut self) -> Self {
        self.add = true;
        self
    }
    const fn gone(mut self) -> Self {
        self.remove = true;
        self
    }
    const fn exactly(mut self) -> Self {
        self.exact = true;
        self
    }
    const fn then(mut self, action: Action) -> Self {
        self.action = Some(action);
        self
    }

    fn version(&self) -> &'static str {
        self.wanted.or(self.min).unwrap_or_default()
    }
}

const WEBPACK_RANGE: &str = "~5.0.0";

const RULES: [Rule; 20] = [
    rule("@nativescript/core").from("6.5.0").to("~9.2.0").add(),
    rule("tns-core-modules").gone(),
    rule("@nativescript/types").from("7.0.0").to("~9.2.0").dev(),
    rule("tns-platform-declarations").becomes("@nativescript/types").from("6.5.0").dev(),
    rule("tns-core-modules-widgets").gone(),
    rule("nativescript-dev-webpack")
        .becomes("@nativescript/webpack")
        .gone()
        .dev()
        .then(Action::Webpack),
    rule("@nativescript/webpack").from("3.0.0").to(WEBPACK_RANGE).add().dev(),
    rule("nativescript-vue").from("2.7.0").to("~3.1.0").then(Action::Vue),
    rule("nativescript-angular").becomes("@nativescript/angular").from("10.0.0"),
    rule("@nativescript/angular").from("10.0.0").to("~22.0.0").then(Action::Angular),
    rule("svelte-native").from("0.9.0").to("~0.9.4").then(Action::Svelte),
    rule("nativescript-unit-test-runner")
        .becomes("@nativescript/unit-test-runner")
        .gone()
        .dev()
        .then(Action::OldTests),
    rule("@nativescript/unit-test-runner").from("1.0.0").to("~4.0.1").then(Action::Tests),
    rule("typescript").from("3.7.0").to("~6.0.0").dev(),
    rule("node-sass").becomes("sass").from("0.0.0").dev(),
    rule("sass").from("0.0.0").to("^1.49.9").dev(),
    rule("tns-ios").from("6.5.3").becomes("@nativescript/ios").dev(),
    rule("tns-android").from("6.5.4").becomes("@nativescript/android").dev(),
    rule("@nativescript/ios").from("6.5.3").to("~9.2.0").dev(),
    rule("@nativescript/android").from("7.0.0").to("~9.2.0").dev(),
];

const OLD_WEBPACK: [&str; 29] = [
    "@angular-devkit/core",
    "clean-webpack-plugin",
    "copy-webpack-plugin",
    "css",
    "css-loader",
    "escape-string-regexp",
    "fork-ts-checker-webpack-plugin",
    "global-modules-path",
    "loader-utils",
    "minimatch",
    "@nativescript/hook",
    "nativescript-worker-loader",
    "properties-reader",
    "proxy-lib",
    "raw-loader",
    "resolve-url-loader",
    "sass-loader",
    "sax",
    "schema-utils",
    "semver",
    "shelljs",
    "tapable",
    "terser",
    "terser-webpack-plugin",
    "ts-loader",
    "webpack",
    "webpack-bundle-analyzer",
    "webpack-cli",
    "webpack-sources",
];

const VUE_2: [&str; 11] = [
    "nativescript-vue-template-compiler",
    "nativescript-vue-devtools",
    "vue",
    "vue-template-compiler",
    "vue-loader",
    "babel-loader",
    "babel-traverse",
    "babel-types",
    "babylon",
    "@babel/core",
    "@babel/preset-env",
];

const SVELTE: [Rule; 6] = [
    rule("svelte-native-nativescript-ui").from("0.9.0").to("~0.9.0").dev().add(),
    rule("svelte-native-preprocessor").from("0.2.0").to("~0.2.0").dev().add(),
    rule("svelte-loader").gone(),
    rule("svelte-loader-hot").gone(),
    rule("svelte").gone(),
    rule("svelte").from("3.24.1").to("3.24.1").exactly().dev(),
];

const TESTS: [Rule; 6] = [
    rule("karma-webpack").gone(),
    rule("karma-jasmine").from("2.0.1").to("~4.0.1").dev(),
    rule("karma-mocha").from("1.3.0").to("~2.0.1").dev(),
    rule("karma-chai").from("0.1.0").to("~0.1.0").dev(),
    rule("karma-qunit").from("3.1.2").to("~4.1.2").dev(),
    rule("karma").from("4.1.0").to("~6.3.4").dev(),
];

fn angular() -> Vec<Rule> {
    let versioned = |name| rule(name).from("10.0.0").to("~22.0.0");
    let mut rules: Vec<Rule> = [
        "@angular/animations",
        "@angular/common",
        "@angular/compiler",
        "@angular/core",
        "@angular/forms",
        "@angular/platform-browser",
        "@angular/platform-browser-dynamic",
        "@angular/router",
    ]
    .map(|name| versioned(name).add())
    .into();
    rules.push(rule("rxjs").from("6.6.0").to("~7.8.0").add());
    rules.push(rule("zone.js").from("0.11.1").to("~0.16.0").add());
    rules.extend(
        [
            "@angular/cli",
            "@angular/compiler-cli",
            "@ngtools/webpack",
            "@angular-devkit/build-angular",
        ]
        .map(|name| versioned(name).dev()),
    );
    rules
}

fn listed(project: &Project, name: &str) -> Option<String> {
    ["dependencies", "devDependencies"]
        .iter()
        .find_map(|key| project.package[key][name].as_str().map(String::from))
}

fn resolved(ctx: &Ctx, project: &Project, name: &str) -> Option<String> {
    let wanted = listed(project, name)?;
    ctx.packages().resolve(name, &wanted).or(Some(wanted))
}

fn is_on_vue_2(ctx: &Ctx, project: &Project) -> bool {
    resolved(ctx, project, "nativescript-vue")
        .and_then(|version| semver::coerce(&version))
        .is_some_and(|version| version.major() < 3)
}

/// Whether a project's dependency is older than a rule allows. `loose` only
/// minds what cannot work at all, `strict` what is behind the wanted version.
fn outdated(ctx: &Ctx, project: &Project, rule: &Rule, loose: bool) -> bool {
    let known = loose.then(|| installed_version(rule.name, &project.dir)).flatten();
    let current = known.or_else(|| resolved(ctx, project, rule.name));
    if rule.exact && current.as_deref() != rule.wanted {
        return true;
    }
    let target = match loose {
        true => rule.min.or(rule.wanted),
        false => rule.wanted.or(rule.min),
    };
    match (current.as_deref().and_then(semver::coerce), target.and_then(semver::coerce)) {
        (Some(current), Some(target)) => current < target,
        _ => !loose,
    }
}

fn needs(ctx: &Ctx, project: &Project, loose: bool) -> bool {
    let legacy = matches!(
        config::detect(&project.dir, ctx.string("config")),
        ConfigFile::Legacy(_)
    );
    if ctx.command != "migrate" && legacy {
        return false;
    }
    let structural = RULES.iter().any(|rule| match listed(project, rule.name) {
        None => rule.add && !loose,
        Some(_) => {
            matches!(rule.action, Some(Action::Webpack | Action::OldTests))
                || (!loose && (rule.remove || rule.replacement.is_some()))
        }
    });
    structural
        || RULES
            .iter()
            .filter(|r| !r.remove && r.replacement.is_none())
            .filter(|r| listed(project, r.name).is_some())
            .any(|r| outdated(ctx, project, r, loose))
}

pub fn is_needed(ctx: &Ctx, project: &Project, platforms: &[&str], loose: bool) -> bool {
    if !loose {
        return needs(ctx, project, false);
    }
    let path = ctx
        .profile_dir()
        .join(format!("should-migrate-cache-{}.json", ctx.version()));
    let mut cache = fsx::try_json(&path)
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let hash = json!(sha1(&project.dir.join("package.json")));
    let key = |platform: &str| fsx::sha256(format!("{}{platform}", project.dir.display()));
    if platforms.iter().all(|p| cache[key(p)] == hash) {
        return false;
    }
    if needs(ctx, project, true) {
        return true;
    }
    for platform in platforms {
        cache[key(platform)] = hash.clone();
    }
    let _ = fsx::write_json(&path, &cache);
    false
}

/// Refuses projects that are too old for this CLI, unless `--force`.
pub fn validate(ctx: &Ctx, project: &Project, platform: &str) -> Result<()> {
    if ctx.flag("force") || !is_needed(ctx, project, &[platform], true) {
        return Ok(());
    }
    Err(fail(format!(
        "The current application is not compatible with NativeScript CLI {}.\n\nRun 'ns migrate' to migrate your project to the latest NativeScript version.\n\nAlternatively you may try running it with '--force' to skip this check.",
        ctx.version()
    )))
}

fn is_repository_clean(ctx: &Ctx, dir: &Path) -> Result<()> {
    let git = |args: &[&str]| run("git").args(args).cwd(dir).try_capture();
    let is_repository = git(&["rev-parse", "--is-inside-work-tree"]).is_ok_and(|o| o.ok());
    let (warning, advice, error) = if !is_repository {
        (
            "Not in Git repo",
            "Running `ns migrate` in a non-git project is not recommended. If you want to skip this check run `ns migrate --force`.",
            "Not in Git repo.",
        )
    } else if !git(&["status", "--porcelain"]).is_ok_and(|o| o.stdout.trim().is_empty()) {
        (
            "Git branch not clean",
            "Current git branch has uncommitted changes. Please commit the changes and try again. Alternatively run `ns migrate --force` to skip this check.",
            "Git branch not clean.",
        )
    } else {
        return Ok(());
    };
    if !ctx.flag("force") {
        ui::markdown(advice);
        return Err(fail(error));
    }
    STATUS.warn(&format!("{warning}, but using {}", ui::red("--force")));
    Ok(())
}

/// Copies files into the backup folder, on top of what an earlier run left there.
fn back_up(dir: &Path, paths: &[String]) -> Result<()> {
    let backup = dir.join(BACKUP);
    let manifest = backup.join("_backup.json");
    let mut saved = match fsx::try_json(&manifest) {
        Some(known) => known["paths"].as_array().cloned().unwrap_or_default(),
        None => vec![],
    };
    let mut copy = || -> Result<()> {
        fsx::ensure_dir(&backup)?;
        for path in paths.iter().filter(|p| dir.join(p).exists()) {
            fsx::copy(&dir.join(path), &backup.join(path))?;
            saved.push(path.as_str().into());
        }
        Ok(())
    };
    copy().map_err(|error| {
        STATUS.fail("Project backup failed.");
        fail(format!("Project backup failed. Error is: {error:#}"))
    })?;
    fsx::write_json(&manifest, &json!({"name": "migration", "paths": saved}))
}

/// Compiled files that sit next to the source they came from.
fn generated_files(app: &Path) -> Vec<PathBuf> {
    let files = fsx::files(app);
    let has_source = |file: &Path, extensions: &[&str]| {
        extensions.iter().any(|e| file.with_extension(e).exists())
    };
    files
        .iter()
        .filter(|file| match file.extension().and_then(|e| e.to_str()) {
            Some("js") => has_source(file, &["ts"]),
            Some("map") => file.to_string_lossy().ends_with(".js.map") && file.with_extension("").exists(),
            Some("css") => has_source(file, &["scss", "sass", "less"]),
            _ => false,
        })
        .cloned()
        .collect()
}

fn drop_generated_files(project: &Project) -> Result<()> {
    let files: Vec<String> = generated_files(&project.app_dir())
        .iter()
        .map(|f| fsx::relative(&project.dir, f).to_string_lossy().into_owned())
        .collect();
    back_up(&project.dir, &files)?;
    clean_paths(&project.dir, &files.iter().map(String::as_str).collect::<Vec<_>>());
    Ok(())
}

fn flatten(prefix: &str, value: &Value, into: &mut Vec<(String, Js)>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
                flatten(&path, value, into);
            }
        }
        value => into.push((prefix.into(), Js::from_json(value))),
    }
}

fn migrate_config(ctx: &Ctx, project: &Project) -> Result<()> {
    let dir = &project.dir;
    let embedded = project.app_relative() + "/package.json";
    let legacy_path = Some(dir.join(CONFIG_LEGACY)).filter(|p| p.exists());
    let mut legacy = config::read_legacy(dir, legacy_path.as_deref()).to_json();
    let first_existing = |candidates: &[String]| {
        candidates.iter().find(|path| dir.join(path).exists()).cloned()
    };
    if legacy["appPath"].as_str().is_none_or(str::is_empty)
        && let Some(found) = first_existing(&["src".into(), "app".into()])
    {
        legacy["appPath"] = found.into();
    }
    if legacy["appResourcesPath"].as_str().is_none_or(str::is_empty) {
        let app = legacy["appPath"].as_str().unwrap_or("app");
        let candidates = [format!("{app}/App_Resources"), "App_Resources".into()];
        if let Some(found) = first_existing(&candidates) {
            legacy["appResourcesPath"] = found.into();
        }
    }
    let main = legacy.as_object_mut().and_then(|map| map.remove("main"));
    config::write_default(dir, "org.nativescript.app")?;
    let mut values = vec![];
    flatten("", &legacy, &mut values);
    for (key, value) in values {
        if !config::set(dir, None, &ctx.config_env(), &key, &value)? {
            fsx::remove(&dir.join(CONFIG_TS))?;
            return Err(fail(format!(
                "Failed to migrate project to use {CONFIG_TS}. One or more values could not be updated."
            )));
        }
    }
    let mut package = fsx::read_json(&dir.join("package.json"))?;
    if let Some(map) = package.as_object_mut() {
        map.shift_remove("nativescript");
        if let Some(main) = main {
            map.insert("main".into(), main);
        }
    }
    fsx::write_json(&dir.join("package.json"), &package)?;
    clean_paths(dir, &[&embedded, CONFIG_LEGACY]);
    Ok(())
}

/// Dependency changes, applied to package.json as it is now while decisions
/// are taken from the project as it was.
struct Migration<'a> {
    ctx: &'a Ctx,
    before: &'a Project,
}

impl Migration<'_> {
    fn edit(&self, change: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
        self.before.clone().update_package(change)
    }

    fn set(&self, name: &str, version: &str, dev: bool) -> Result<()> {
        self.edit(|package| set_dependency(package, name, version, dev))
    }

    fn run_action(&self, action: Action) -> Result<()> {
        let rules: Vec<Rule> = match action {
            Action::Webpack => OLD_WEBPACK.iter().map(|name| rule(name).gone()).collect(),
            Action::Vue => {
                ui::warn("nativescript-vue 3 uses Vue 3. Port the app's code to Vue 3 before running it: https://v3-migration.vuejs.org");
                VUE_2.iter().map(|name| rule(name).gone()).collect()
            }
            Action::Svelte => SVELTE.into(),
            Action::Angular => angular(),
            Action::Tests | Action::OldTests => {
                self.rewrite_karma()?;
                TESTS.into()
            }
        };
        rules.iter().try_for_each(|rule| self.apply(rule))
    }

    fn rewrite_karma(&self) -> Result<()> {
        let old = self.before.dir.join(BACKUP).join("karma.conf.js");
        let Ok(old) = std::fs::read_to_string(old) else {
            return Ok(());
        };
        let frameworks = regex::Regex::new(r"frameworks:\s+\[([\S\s]*?)\]")?
            .captures(&old)
            .map(|c| c[1].trim().to_string())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "[\"jasmine\"]".into());
        fsx::write(
            &self.before.dir.join("karma.conf.js"),
            karma_config(&self.before.app_relative(), &frameworks),
        )
    }

    fn apply(&self, rule: &Rule) -> Result<()> {
        let has = listed(self.before, rule.name).is_some();
        let version = rule.version();
        if !has {
            if rule.add {
                self.set(rule.name, version, rule.dev)?;
                ui::info(format!(
                    "  - {} {} has been added",
                    ui::yellow(rule.name),
                    ui::green(version)
                ));
            }
            return Ok(());
        }
        if rule.remove || rule.replacement.is_some() {
            self.edit(|package| remove_dependency(package, rule.name))?;
            let Some(new) = rule.replacement.and_then(|n| RULES.iter().find(|r| r.name == n))
            else {
                return Ok(());
            };
            self.set(new.name, new.version(), new.dev)?;
            ui::info(format!(
                "  - {} has been replaced with {} {}",
                ui::yellow(rule.name),
                ui::cyan(new.name),
                ui::green(new.version())
            ));
            return new.action.map_or(Ok(()), |action| self.run_action(action));
        }
        if outdated(self.ctx, self.before, rule, false) {
            self.set(rule.name, version, rule.dev)?;
            ui::info(format!(
                "  - {} has been updated to {}",
                ui::yellow(rule.name),
                ui::green(version)
            ));
        }
        Ok(())
    }

    fn run(&self) -> Result<()> {
        for rule in &RULES {
            if let Some(action) = rule.action.filter(|_| listed(self.before, rule.name).is_some()) {
                let applies = match action {
                    Action::Webpack | Action::OldTests => true,
                    Action::Vue if !is_on_vue_2(self.ctx, self.before) => false,
                    _ => outdated(self.ctx, self.before, rule, false),
                };
                if applies {
                    self.run_action(action)?;
                }
            }
            self.apply(rule)?;
        }
        Ok(())
    }
}

fn remove_dependency(package: &mut Map<String, Value>, name: &str) {
    for key in ["dependencies", "devDependencies"] {
        if let Some(Value::Object(all)) = package.get_mut(key) {
            all.shift_remove(name);
        }
    }
}

fn set_dependency(package: &mut Map<String, Value>, name: &str, version: &str, dev: bool) {
    let (key, other) = match dev {
        true => ("devDependencies", "dependencies"),
        false => ("dependencies", "devDependencies"),
    };
    if let Some(Value::Object(all)) = package.get_mut(other) {
        all.shift_remove(name);
    }
    let all = package.entry(key).or_insert_with(|| json!({}));
    all[name] = version.into();
}

pub fn karma_config(app: &str, frameworks: &str) -> String {
    include_str!("../assets/test/karma.conf.js")
        .replace("${ basePath }", app)
        .replace("${ frameworks }", frameworks)
}

fn normal_join(base: &str, target: &str) -> String {
    let mut parts: Vec<&str> = vec![];
    for part in base.split('/').chain(target.split('/')) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    if joined.starts_with('.') { joined } else { format!("./{joined}") }
}

fn modernize_tsconfig(config: &mut Value, polyfills: Option<&str>) {
    if !config["compilerOptions"].is_object() {
        config["compilerOptions"] = json!({});
    }
    let options = config["compilerOptions"].as_object_mut().expect("just made an object");
    for (key, value) in [
        ("target", json!("es2020")),
        ("module", json!("esnext")),
        ("moduleResolution", json!("bundler")),
        ("experimentalDecorators", json!(true)),
        ("removeComments", json!(false)),
    ] {
        options.insert(key.into(), value);
    }
    let mut lib = options.get("lib").and_then(Value::as_array).cloned().unwrap_or_default();
    if !lib.iter().any(|l| l == "ESNext") {
        lib.push("ESNext".into());
    }
    options.insert("lib".into(), lib.into());

    let base = options.shift_remove("baseUrl");
    let base = base.as_ref().and_then(Value::as_str).unwrap_or(".");
    options.shift_remove("downlevelIteration");
    let rebase = |target: &Value| match target.as_str() {
        Some(path) if !path.starts_with('/') => normal_join(base, path).into(),
        _ => target.clone(),
    };
    if let Some(Value::Object(paths)) = options.get_mut("paths") {
        for targets in paths.values_mut() {
            if let Some(targets) = targets.as_array_mut() {
                targets.iter_mut().for_each(|t| *t = rebase(t));
            }
        }
    }
    if let Some(Value::Array(roots)) = options.get_mut("typeRoots") {
        roots.iter_mut().for_each(|t| *t = rebase(t));
        if !roots.iter().any(|r| r == "./node_modules/@types") {
            roots.push("./node_modules/@types".into());
        }
    }
    options.entry("strict").or_insert(json!(false));
    options.entry("skipLibCheck").or_insert(json!(true));

    if let Some(polyfills) = polyfills
        && let Some(files) = config["files"].as_array_mut()
        && !files.iter().any(|f| f == polyfills)
    {
        files.push(polyfills.into());
    }
}

fn ensure_polyfills(project: &Project) -> Result<String> {
    let own = project.app_dir().join("polyfills.ts");
    let candidates = [
        own.clone(),
        project.dir.join("src/polyfills.ts"),
        project.dir.join("app/polyfills.ts"),
    ];
    let shown = |path: &Path| format!("./{}", fsx::relative(&project.dir, path).display());
    if let Some(found) = candidates.iter().find(|p| p.exists()) {
        return Ok(shown(found));
    }
    let template = tempfile::tempdir()?;
    packages::extract("@nativescript/template-hello-world-ng", template.path())?;
    fsx::copy(&template.path().join("src/polyfills.ts"), &own)?;
    STATUS.succeed(&format!("Created fresh {}", ui::cyan("polyfills.ts")));
    Ok(shown(&own))
}

fn npx(dir: &Path, args: &[&str]) -> Result<()> {
    run("npx").arg("-y").args(args).cwd(dir).capture().map(drop)
}

fn migrate_webpack_config(ctx: &Ctx, project: &Project) -> Result<()> {
    let file = ui::yellow("webpack.config.js");
    let path = project.dir.join("webpack.config.js");
    if std::fs::read_to_string(&path).is_ok_and(|text| text.contains("webpack.init(")) {
        STATUS.succeed(&format!("Project already using new {file}"));
        return Ok(());
    }
    clean_paths(&project.dir, &["webpack.config.js"]);
    STATUS.info(&format!("Initializing new {file}"));
    let version = ctx.packages().resolve("@nativescript/webpack", WEBPACK_RANGE);
    let package = format!(
        "@nativescript/webpack@{}",
        version.unwrap_or_else(|| WEBPACK_RANGE.into())
    );
    match npx(&project.dir, &["--package", &package, "nativescript-webpack", "init"]) {
        Ok(()) => STATUS.succeed(&format!("Initialized new {file}")),
        Err(_) => {
            STATUS.fail(&format!("Failed to initialize {file}"));
            ui::markdown("You can try again by running `npm install` (or yarn, pnpm) and then `npx @nativescript/webpack init`.");
        }
    }
    migrate_main(project)
}

fn migrate_main(project: &Project) -> Result<()> {
    let mut project = project.clone();
    let package = fsx::read_json(&project.dir.join("package.json"))?;
    let main = package["main"].as_str().unwrap_or("app.js").to_string();
    let typed = match main.strip_suffix("js") {
        Some(stem) => format!("{stem}ts"),
        None => main.clone(),
    };
    let names = [main.as_str(), typed.as_str(), "main.js", "main.ts"];
    let mut candidates: Vec<PathBuf> = names.iter().map(|n| project.app_dir().join(n)).collect();
    for folder in ["app", "src"] {
        candidates.extend(names[..2].iter().map(|n| project.dir.join(folder).join(n)));
    }
    for folder in ["app", "src"] {
        candidates.extend(names[2..].iter().map(|n| project.dir.join(folder).join(n)));
    }
    match candidates.into_iter().find(|path| path.exists()) {
        Some(found) => {
            let found = format!("./{}", fsx::relative(&project.dir, &found).display()).replace('\\', "/");
            project.update_package(|package| drop(package.insert("main".into(), found.as_str().into())))?;
            STATUS.info(&format!(
                "Updated {} main field to {}",
                ui::yellow("package.json"),
                ui::green(&found)
            ));
        }
        None => {
            ui::warn("");
            ui::warn("Note:\n-----");
            ui::markdown("Could not determine the correct `main` field for `package.json`. Make sure to update it manually, pointing to the actual entry file relative to the `package.json`.\n");
        }
    }
    Ok(())
}

pub fn migrate(ctx: &Ctx, project: &Project) -> Result<()> {
    let dir = project.dir.clone();
    if let Err(error) = is_repository_clean(ctx, &dir) {
        STATUS.fail("Pre-Migration verification failed");
        return Err(error);
    }
    STATUS.succeed("Pre-Migration verification complete");

    STATUS.info("Backing up project files before migration");
    let mut saved: Vec<String> = [
        "lib",
        "hooks",
        "webpack.config.js",
        "package.json",
        "package-lock.json",
        "tsconfig.tns.json",
        "karma.conf.js",
        CONFIG_LEGACY,
    ]
    .map(String::from)
    .into();
    saved.push(format!("{}/package.json", project.app_relative()));
    back_up(&dir, &saved)?;
    STATUS.succeed("Project files have been backed up");

    STATUS.info("Cleaning up project files before migration");
    clean_paths(&dir, &["hooks", &project.build_relative(), "node_modules", "package-lock.json"]);
    if listed(project, "@nativescript/schematics").is_none() {
        clean_paths(&dir, &["tsconfig.tns.json"]);
    }
    STATUS.succeed("Project files have been cleaned up");

    STATUS.info("Cleaning up old artifacts");
    drop_generated_files(project)?;
    STATUS.succeed("Cleaned old artifacts");

    if !dir.join(CONFIG_TS).exists() {
        let file = ui::green(CONFIG_TS);
        STATUS.info(&format!("Migrating project to use {file}"));
        migrate_config(ctx, project)?;
        if listed(project, "nativescript").is_none()
            && let Some(version) = cli_dependency(ctx.packages(), ctx.version())
        {
            project
                .clone()
                .update_package(|package| set_dependency(package, "nativescript", &version, true))?;
        }
        STATUS.succeed(&format!("Project has been migrated to use {file}"));
    }

    STATUS.info("Updating project dependencies");
    Migration { ctx, before: project }.run()?;
    STATUS.succeed("Project dependencies have been updated");

    let polyfills = match listed(project, "@nativescript/angular") {
        Some(_) => Some(ensure_polyfills(project)?),
        None => None,
    };
    let tsconfig = dir.join("tsconfig.json");
    if let Ok(mut config) = fsx::read_json(&tsconfig) {
        let file = ui::yellow("tsconfig.json");
        STATUS.info(&format!("Updating {file}"));
        modernize_tsconfig(&mut config, polyfills.as_deref());
        fsx::write_json(&tsconfig, &config)?;
        STATUS.succeed(&format!("Updated {file}"));
    }
    migrate_webpack_config(ctx, &ctx.reload_project()?)?;

    let spinner = STATUS.spin("Running ESLint fixes");
    let fixed = npx(&dir, &["@nativescript/eslint-plugin", &dir.to_string_lossy()]);
    drop(spinner);
    match fixed {
        Ok(()) => STATUS.succeed("Applied ESLint fixes"),
        Err(_) => STATUS.fail("Failed to apply ESLint fixes"),
    }
    STATUS.succeed("Migration complete.");
    ui::info("");
    ui::markdown("Project has been successfully migrated. The next step is to run `ns run <platform>` to ensure everything is working properly.\n\nPlease note that you may need additional changes to complete the migration.");
    Ok(())
}

const UPDATABLE: [(&str, bool); 5] = [
    ("@nativescript/core", false),
    ("@nativescript/webpack", true),
    ("@nativescript/types", true),
    ("@nativescript/ios", true),
    ("@nativescript/android", true),
];

struct Update {
    name: &'static str,
    dev: bool,
    /// What package.json should say. `None` when there is no such version.
    version: Option<String>,
}

fn is_version(text: &str) -> bool {
    semver::valid(text) || semver::range(text).is_some()
}

/// The dependencies that would change to follow a version or a tag.
fn updates(ctx: &Ctx, project: &Project, wanted: &str) -> Vec<Update> {
    let manager = ctx.packages();
    let differs = |name: &str, wanted: &str| {
        listed(project, name)
            .and_then(|range| manager.resolve(name, &range))
            .is_some_and(|installed| installed != wanted)
    };
    UPDATABLE
        .into_par_iter()
        .filter(|(name, _)| listed(project, name).is_some())
        .filter_map(|(name, dev)| {
            let target = match is_version(wanted) {
                true => Some(wanted.to_string()),
                false => manager.tag_version(name, wanted),
            };
            let Some(target) = target else {
                return Some(Update { name, dev, version: None });
            };
            if !differs(name, &target) {
                return None;
            }
            let stable = semver::parse(&target).is_some_and(|v| !v.is_prerelease());
            let version = if stable && target != wanted { format!("~{target}") } else { target };
            Some(Update { name, dev, version: Some(version) })
        })
        .collect()
}

fn cli_update(ctx: &Ctx, project: &Project) -> Option<String> {
    let spec = cli_dependency(ctx.packages(), ctx.version())?;
    let current = listed(project, "nativescript")
        .and_then(|range| ctx.packages().resolve("nativescript", &range));
    (current.as_deref() != Some(spec.trim_start_matches('~'))).then_some(spec)
}

fn runs_from(modules: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().ok();
    let exe = std::env::current_exe().ok().and_then(|exe| real(&exe));
    matches!((exe, real(modules)), (Some(exe), Some(modules)) if exe.starts_with(&modules))
}

/// Offers to move the config to `defineConfig`. True when it was rewritten.
fn update_config(ctx: &Ctx, project: &Project) -> Result<bool> {
    let files = "nativescript.config.(js|ts)";
    let asked = ctx.options.get("defineConfig").and_then(Value::as_bool);
    if asked == Some(false) {
        return Ok(false);
    }
    let Some((path, source)) = config::define(&project.dir, ctx.string("config")) else {
        return Ok(false);
    };
    let installed = installed_version("nativescript", &project.dir);
    if !installed.is_some_and(|version| semver::gte(&version, ctx.version())) {
        if asked == Some(true) {
            ui::warn(format!("{files} was not changed: the nativescript version installed in the project is older than the one running."));
        }
        return Ok(false);
    }
    if asked.is_none() {
        let benefit = format!("{files} can use defineConfig, which lets it depend on the command, platform and build. NativeScript CLI versions before 9.2 cannot read it, so everyone working on the project, and its CI, needs 9.2 or later.");
        if !ui::is_interactive() {
            ui::info(format!("{benefit} To switch, run 'ns update --define-config'."));
            return Ok(false);
        }
        if !ui::confirm(&format!("{benefit} Switch now?"), false) {
            return Ok(false);
        }
    }
    fsx::write(&path, source)?;
    Ok(true)
}

pub fn update(ctx: &Ctx, project: &Project) -> Result<()> {
    let files = "nativescript.config.(js|ts)";
    let wanted = ctx.arg(0).unwrap_or("latest");
    let updates = updates(ctx, project, wanted);
    let cli = cli_update(ctx, project);
    if cli.is_none() && updates.iter().all(|u| u.version.is_none()) {
        if update_config(ctx, project)? {
            ui::info(format!("{files} now uses defineConfig from the CLI."));
        }
        ui::markdown("__This project is up to date.__");
        return Ok(());
    }

    let dir = project.dir.clone();
    STATUS.info("Backing up project files before update");
    back_up(
        &dir,
        &[
            "lib",
            "hooks",
            "webpack.config.js",
            "package.json",
            "package-lock.json",
            CONFIG_LEGACY,
            CONFIG_TS,
            CONFIG_JS,
        ]
        .map(String::from),
    )?;
    STATUS.succeed("Project files have been backed up");

    STATUS.info("Cleaning up project files before update");
    let build = project.build_relative();
    let mut stale = vec!["hooks", build.as_ref()];
    if !runs_from(&dir.join("node_modules")) {
        stale.push("node_modules");
    }
    stale.push("package-lock.json");
    clean_paths(&dir, &stale);
    STATUS.succeed("Project files have been cleaned up");

    STATUS.info("Updating project dependencies");
    let mut changed = project.clone();
    for Update { name, dev, version } in updates {
        let shown = ui::yellow(name);
        let Some(version) = version else {
            ui::info(format!(
                "  - {shown} does not have version/tag {}. {}",
                ui::green(wanted),
                ui::yellow("Skipping.")
            ));
            continue;
        };
        changed.update_package(|package| set_dependency(package, name, &version, dev))?;
        ui::info(format!("  - {shown} has been updated to {}", ui::green(&version)));
    }
    if let Some(version) = cli {
        changed.update_package(|package| set_dependency(package, "nativescript", &version, true))?;
        ui::info(format!(
            "  - {} has been set to {}",
            ui::yellow("nativescript"),
            ui::green(&version)
        ));
    }
    STATUS.succeed("Project dependencies have been updated");

    STATUS.info("Installing project dependencies");
    if let Err(error) = ctx.packages().install_all(&dir, &[]) {
        STATUS.fail("Installing project dependencies failed");
        return Err(fail(format!(
            "Installing the updated dependencies failed: {error:#}\nThe files the update changed were backed up to {BACKUP}."
        )));
    }
    STATUS.succeed("Project dependencies have been installed");
    if update_config(ctx, project)? {
        STATUS.succeed(&format!("{files} now uses defineConfig from the CLI"));
    }
    STATUS.succeed("Update complete.");
    ui::info("");
    ui::markdown("Project has been successfully updated. The next step is to run `ns run <platform>` to ensure everything is working properly.\n\nPlease note that you may need additional changes to complete the update.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::tests::sample;

    #[test]
    fn tsconfig_paths_survive_without_a_base_url() {
        let mut config = json!({
            "compilerOptions": {
                "baseUrl": "./src",
                "downlevelIteration": true,
                "paths": {"~/*": ["*"], "@/*": ["../lib/*", "/abs"]},
                "lib": ["dom"],
            },
            "files": ["./references.d.ts"],
        });
        modernize_tsconfig(&mut config, Some("./src/polyfills.ts"));
        let options = &config["compilerOptions"];
        assert_eq!(options["paths"], json!({"~/*": ["./src/*"], "@/*": ["./lib/*", "/abs"]}));
        assert_eq!(options["lib"], json!(["dom", "ESNext"]));
        assert!(options["baseUrl"].is_null() && options["downlevelIteration"].is_null());
        assert_eq!(options["strict"], false);
        assert_eq!(config["files"], json!(["./references.d.ts", "./src/polyfills.ts"]));
    }

    #[test]
    fn dependencies_move_between_groups() {
        let mut package = json!({"dependencies": {"typescript": "3", "b": "1"}});
        let map = package.as_object_mut().unwrap();
        set_dependency(map, "typescript", "~6.0.0", true);
        remove_dependency(map, "b");
        assert_eq!(
            package,
            json!({"dependencies": {}, "devDependencies": {"typescript": "~6.0.0"}})
        );
    }

    #[test]
    fn compiled_files_are_recognized_by_their_source() {
        let (_dir, project) = sample(json!({}), "export default { id: 'a.b', appPath: 'app' }");
        let app = project.app_dir();
        for name in ["a.ts", "a.js", "a.js.map", "b.js", "c.scss", "c.css", "d.css"] {
            fsx::write(&app.join(name), "").unwrap();
        }
        let mut names: Vec<String> = generated_files(&app)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["a.js", "a.js.map", "c.css"]);
    }
}
