use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};

use crate::config;
use crate::ctx::Ctx;
use crate::errors::{fail, fail_with_help};
use crate::fsx;
use crate::packages::{self, Manager, semver, split_spec};
use crate::proc::run as exec;
use crate::project::{Project, default_app_id};
use crate::ui;

const DEFAULT_TEMPLATE: &str = "@nativescript/template-hello-world";

const METADATA: [&str; 14] = [
    "name",
    "version",
    "displayName",
    "templateType",
    "description",
    "author",
    "license",
    "repository",
    "publishConfig",
    "files",
    "keywords",
    "homepage",
    "bugs",
    "nativescript",
];

fn reserved(name: &str) -> &str {
    match name {
        "default" | "javascript" => DEFAULT_TEMPLATE,
        "tsc" | "typescript" => "@nativescript/template-hello-world-ts",
        "vue" => "@nativescript/template-blank-vue",
        "ng" | "angular" => "@nativescript/template-hello-world-ng",
        "react" | "reactjs" => "@nativescript/template-blank-react",
        "solid" | "solidjs" => "@nativescript/template-blank-solid",
        "solidts" => "@nativescript/template-blank-solid-ts",
        "svelte" => "@nativescript/template-blank-svelte",
        "vision" => "@nativescript/template-hello-world-ts-vision",
        "vision-vue" => "@nativescript/template-blank-vue-vision",
        "vision-ng" => "@nativescript/template-hello-world-ng-vision",
        "vision-react" => "@nativescript/template-blank-react-vision",
        "vision-solid" => "@nativescript/template-blank-solid-vision",
        "vision-svelte" => "@nativescript/template-blank-svelte-vision",
        other => other,
    }
}

fn is_vision(ctx: &Ctx) -> bool {
    ["", "-ng", "-react", "-solid", "-svelte", "-vue"]
        .iter()
        .any(|s| ctx.flag(&format!("vision{s}")))
}

fn template_from_options(ctx: &Ctx) -> Option<String> {
    let vue = ctx.flag("vue") || ctx.flag("vuejs");
    let vision = ctx.flag("vision");
    for flavor in ["ng", "react", "solid", "svelte", "vue"] {
        let chosen = if flavor == "vue" { vue } else { ctx.flag(flavor) };
        let name = format!("vision-{flavor}");
        if ctx.flag(&name) || (vision && chosen) {
            return Some(name);
        }
    }
    if vue && ctx.flag("tsc") {
        return Some("@nativescript/template-blank-vue-ts".into());
    }
    let flavors = [
        (vision, "vision"),
        (ctx.flag("js"), "javascript"),
        (ctx.flag("tsc"), "typescript"),
        (ctx.flag("ng"), "angular"),
        (vue, "vue"),
        (ctx.flag("solid"), "solid"),
        (ctx.flag("react"), "react"),
        (ctx.flag("svelte"), "svelte"),
    ];
    flavors
        .into_iter()
        .find(|(chosen, _)| *chosen)
        .map(|(_, name)| name.to_string())
        .or_else(|| ctx.string("template").map(Into::into))
}

type Choice = (&'static str, &'static str, &'static str);

const HELLO: (&str, &str) = ("Hello World", "A Hello World app");
const BLANK: (&str, &str) = ("Blank", "A blank app");
const DRAWER: (&str, &str) = (
    "SideDrawer",
    "An app with pre-built pages that uses a drawer for navigation",
);
const TABS: (&str, &str) = (
    "Tabs",
    "An app with pre-built pages that uses tabs for navigation",
);
const VISION: (&str, &str) = ("visionOS", "A visionOS app");

const fn choice(kind: (&'static str, &'static str), template: &'static str) -> Choice {
    (kind.0, kind.1, template)
}

const FLAVORS: [(&str, &str, &[Choice]); 7] = [
    (
        "Angular",
        "Learn more at https://nativescript.org/angular",
        &[
            choice(HELLO, "angular"),
            choice(DRAWER, "@nativescript/template-drawer-navigation-ng"),
            choice(TABS, "@nativescript/template-tab-navigation-ng"),
            choice(VISION, "vision-ng"),
        ],
    ),
    (
        "React",
        "Learn more at https://github.com/shirakaba/react-nativescript",
        &[choice(HELLO, "react"), choice(VISION, "vision-react")],
    ),
    (
        "Vue.js",
        "Learn more at https://nativescript.org/vue",
        &[
            choice(BLANK, "vue"),
            (
                "Blank Typescript",
                "A blank typescript app",
                "@nativescript/template-blank-vue-ts",
            ),
            choice(DRAWER, "@nativescript/template-drawer-navigation-vue"),
            choice(TABS, "@nativescript/template-tab-navigation-vue"),
            choice(VISION, "vision-vue"),
        ],
    ),
    (
        "Solid",
        "Learn more at https://www.solidjs.com",
        &[
            choice(HELLO, "solid"),
            (
                "Hello World using TypeScript",
                "A Hello World app using TypeScript",
                "solidts",
            ),
            choice(VISION, "vision-solid"),
        ],
    ),
    (
        "Svelte",
        "Learn more at https://svelte-native.technology",
        &[choice(HELLO, "svelte"), choice(VISION, "vision-svelte")],
    ),
    (
        "Plain TypeScript",
        "Learn more at https://nativescript.org/typescript",
        &[
            choice(HELLO, "typescript"),
            choice(DRAWER, "@nativescript/template-drawer-navigation-ts"),
            choice(TABS, "@nativescript/template-tab-navigation-ts"),
            choice(VISION, "vision"),
        ],
    ),
    (
        "Plain JavaScript",
        "Use NativeScript without any framework",
        &[
            choice(HELLO, "javascript"),
            choice(DRAWER, "@nativescript/template-drawer-navigation"),
            choice(TABS, "@nativescript/template-tab-navigation"),
        ],
    ),
];

fn pick<T>(message: &str, items: &[T], label: impl Fn(&T) -> (&str, &str)) -> Result<usize> {
    let labels: Vec<String> = items
        .iter()
        .map(|item| {
            let (name, about) = label(item);
            format!("{name} {}", ui::grey(&format!("- {about}")))
        })
        .collect();
    ui::select(message, &labels)
}

fn ask_for_template(flavor_adverb: &str, template_adverb: &str) -> Result<String> {
    let flavor = pick(
        &format!("{flavor_adverb}, which style of NativeScript project would you like to use:"),
        &FLAVORS,
        |(name, about, _)| (*name, *about),
    )?;
    ui::info("");
    let templates = FLAVORS[flavor].2;
    let template = pick(
        &format!("{template_adverb}, which template would you like to start from:"),
        templates,
        |(name, about, _)| (*name, *about),
    )?;
    Ok(templates[template].2.into())
}

fn name_problem(name: &str) -> Option<&'static str> {
    let allowed = Regex::new(r"^[a-zA-Z0-9_.\- ]*$").unwrap();
    let stem = name.split('.').next().unwrap_or_default();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
    };
    Some(if name.trim().is_empty() {
        "Name cannot be empty."
    } else if !allowed.is_match(name) {
        "Name should contain only the following symbols: A-Z, a-z, 0-9, _, ., - and space"
    } else if ["~", "CON", "PRN", "AUX", "NUL"].contains(&stem) || numbered("COM") || numbered("LPT") {
        "Name is among the reserved names: ~, CON, PRN, AUX, NUL, COM1, COM2, COM3, COM4, COM5, COM6, COM7, COM8, COM9, LPT1, LPT2, LPT3, LPT4, LPT5, LPT6, LPT7, LPT8, and LPT9."
    } else if name.len() > 30 {
        "Name is too long."
    } else if name.starts_with(' ') {
        "Name cannot contain leading spaces."
    } else if name.ends_with('.') {
        "Name cannot contain trailing dots."
    } else if name.ends_with(' ') {
        "Name cannot contain trailing spaces."
    } else {
        return None;
    })
}

fn ensure_valid_name(mut name: String, force: bool) -> Result<String> {
    if force {
        return Ok(name);
    }
    loop {
        if let Some(problem) = name_problem(&name) {
            return Err(fail(problem));
        }
        let advice = " If You want to create project with this name add --force to the create command.";
        let problem = if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
            "The project name does not start with letter and will fail to build for Android."
        } else if name.eq_ignore_ascii_case("app") {
            "You cannot build applications named 'app' in Xcode. Consider creating a project with different name."
        } else {
            return Ok(name);
        };
        if !ui::is_interactive() {
            return Err(fail(format!("{problem}{advice}")));
        }
        ui::warn(problem);
        if ui::confirm("Do you want to create the project with this name?", false) {
            return Ok(name);
        }
        name = ui::prompt("Enter the new project name:")?;
    }
}

/// What `nativescript` in devDependencies should say, so the project's own copy
/// of the CLI can read the config this one writes.
pub fn cli_dependency(manager: Manager, running: &str) -> Option<String> {
    let mut version = manager
        .tag_version("nativescript", "latest")
        .filter(|v| semver::valid(v))?;
    let published = || {
        manager
            .versions("nativescript")
            .is_ok_and(|all| all.iter().any(|v| v == running))
    };
    if semver::lt(&version, running) && published() {
        version = running.into();
    }
    let prerelease = semver::parse(&version).is_some_and(|v| v.is_prerelease());
    Some(if prerelease { version } else { format!("~{version}") })
}

fn app_manifest(template: Value, name: &str, cli: Option<String>) -> Value {
    let mut package = json!({
        "name": name,
        "main": "",
        "version": "1.0.0",
        "private": true,
        "dependencies": {},
        "devDependencies": {},
    });
    if let Value::Object(template) = template {
        for (key, value) in template {
            if !key.starts_with('_') && !METADATA.contains(&key.as_str()) {
                package[key] = value;
            }
        }
    }
    let listed = ["dependencies", "devDependencies"]
        .iter()
        .any(|key| !package[key]["nativescript"].is_null());
    if let Some(cli) = cli.filter(|_| !listed) {
        package["devDependencies"]["nativescript"] = cli.into();
    }
    package
}

fn template_spec(ctx: &Ctx, template: &str) -> String {
    let (name, version) = split_spec(template);
    let name = reserved(name);
    if let Some(version) = version {
        return format!("{name}@{version}");
    }
    if Path::new(name).exists() || name.contains("://") || name.contains(".tgz") {
        return name.into();
    }
    let major = semver::parse(ctx.version()).map_or(0, |v| v.major());
    format!("{name}@^{major}.0.0")
}

pub fn ensure_app_resources(ctx: &Ctx, dir: &Path) -> Result<()> {
    let resources = Project::load(dir, None, &ctx.config_env())?.resources_dir();
    if resources.exists() {
        return Ok(());
    }
    let staging = tempfile::Builder::new().prefix("ns-default-template").tempdir()?;
    packages::extract(DEFAULT_TEMPLATE, staging.path())?;
    let template = Project::load(staging.path(), None, &ctx.config_env())?;
    fsx::copy(&template.resources_dir(), &resources)
}

fn populate(ctx: &Ctx, dir: &Path, name: &str, app_id: &str, template: &str) -> Result<()> {
    let spec = template_spec(ctx, template);
    let manager = ctx.packages();
    let (extracted, cli) = std::thread::scope(|scope| {
        let cli = scope.spawn(|| cli_dependency(manager, ctx_version()));
        (packages::extract(&spec, dir), cli.join().ok().flatten())
    });
    extracted?;
    let manifest = dir.join("package.json");
    let package = app_manifest(fsx::read_json(&manifest)?, name, cli);
    fsx::write_json(&manifest, &package)?;
    config::write_default(dir, app_id)?;
    ensure_app_resources(ctx, dir)?;
    ctx.install_all(dir)
}

fn ctx_version() -> &'static str {
    crate::ctx::registry().version
}

fn init_git(ctx: &Ctx, dir: &Path) {
    let git = |args: &[&str]| exec("git").arg("-C").arg(dir).args(args).capture();
    if !ctx.flag("force") && git(&["rev-parse", "--is-inside-work-tree"]).is_ok() {
        ui::trace("Unable to initialize git repository. Already part of a git repository.");
        return;
    }
    let done = git(&["init"])
        .and_then(|_| git(&["add", "--all"]))
        .and_then(|_| git(&["commit", "--no-verify", "-m", "init"]));
    if let Err(error) = done {
        ctx.trace_error("Unable to initialize git repository.", &error);
    }
}

fn introduce(shown: &mut bool) {
    if std::mem::replace(shown, true) {
        return;
    }
    ui::info("");
    ui::markdown("# Let’s create a NativeScript app!");
    ui::markdown("\nAnswer the following questions to help us build the right app for you. (Note: you\ncan skip this prompt next time using the --template option, or using --ng, --react, --solid, --svelte, --vue, --ts, or --js flags.)\n");
}

pub fn run(ctx: &Ctx) -> Result<()> {
    let flavored = ["tsc", "ng", "vue", "react", "solid", "svelte", "js"];
    if flavored.iter().any(|f| ctx.flag(f)) && ctx.string("template").is_some() {
        return Err(fail_with_help("You cannot use a flavor option like --ng, --vue, --react, --solid, --svelte, --tsc and --js together with --template."));
    }
    let interactive = ui::is_interactive();
    let mut adverbs = ["First", "Next", "Finally"].into_iter();
    let mut introduced = false;

    let mut name = ctx.arg(0).unwrap_or_default().to_string();
    if name.is_empty() && interactive {
        introduce(&mut introduced);
        name = ui::prompt(&format!(
            "{}, what will be the name of your app?",
            adverbs.next().unwrap_or("Next")
        ))?;
        ui::info("");
    }
    if name.is_empty() {
        return Err(fail_with_help(
            "You must specify <App name> when creating a new project.",
        ));
    }
    let name = ensure_valid_name(name, ctx.flag("force"))?;
    let dir: PathBuf = fsx::resolve(&ctx.base_dir(), &name);
    if dir.exists() && !fsx::is_empty_dir(&dir) {
        return Err(fail(format!("Path already exists and is not empty {}", dir.display())));
    }
    let template = match template_from_options(ctx) {
        Some(template) => template,
        None if interactive => {
            introduce(&mut introduced);
            let first = adverbs.next().unwrap_or("Next");
            ask_for_template(first, adverbs.next().unwrap_or("Next"))?
        }
        None => "default".into(),
    };
    let app_id = ctx
        .string("appid")
        .map_or_else(|| default_app_id(&name), Into::into);

    fsx::ensure_dir(&dir)?;
    if let Err(error) = populate(ctx, &dir, &name, &app_id, &template) {
        fsx::remove(&dir)?;
        return Err(error);
    }
    ctx.after(
        "createProject",
        Some(&dir),
        json!({
            "template": template,
            "projectDir": dir,
            "ignoreScripts": ctx.flag("ignoreScripts"),
            "appId": app_id,
            "projectName": name,
        }),
    )?;
    if ctx.flag("git") {
        init_git(ctx, &dir);
    }
    print_next_steps(ctx, &dir, &name);
    Ok(())
}

fn print_next_steps(ctx: &Ctx, dir: &Path, name: &str) {
    ui::clear_screen();
    let command = |line: &str| format!("  {} {}", ui::grey("$"), ui::green(line));
    let mut lines = vec![
        format!(
            "{} {} {}",
            ui::green("Project"),
            ui::cyan(name),
            ui::green("was successfully created.")
        ),
        String::new(),
        format!(
            "Now you can navigate to your project with {} and then:",
            ui::cyan(&format!("cd {}", fsx::relative(&fsx::absolute("."), dir).display()))
        ),
        String::new(),
    ];
    if is_vision(ctx) {
        lines.extend([
            "Run the project on Vision Pro with:".into(),
            String::new(),
            command("ns run visionos --no-hmr"),
        ]);
    } else {
        lines.extend([
            "Run the project on multiple devices:".into(),
            String::new(),
            command("ns run ios"),
            command("ns run android"),
            String::new(),
            "Debug the project with Chrome DevTools:".into(),
            String::new(),
            command("ns debug ios"),
            command("ns debug android"),
        ]);
    }
    lines.extend([
        String::new(),
        format!(
            "For more options consult the docs or run {}",
            ui::green("ns --help")
        ),
        String::new(),
    ]);
    ui::info(lines.join("\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked_like_file_names() {
        for good in ["my-app", "My App", "a.b"] {
            assert_eq!(name_problem(good), None, "{good}");
        }
        for bad in ["", "a/b", "CON", "COM1.x", " a", "a.", "a ", "a234567890123456789012345678901"] {
            assert!(name_problem(bad).is_some(), "{bad}");
        }
        assert_eq!(name_problem("COM10"), None);
    }

    #[test]
    fn the_template_manifest_becomes_the_apps() {
        let package = app_manifest(
            json!({
                "name": "@nativescript/template-x",
                "version": "9.0.0",
                "_id": 1,
                "main": "app/app.js",
                "dependencies": {"@nativescript/core": "~9.0.0"},
            }),
            "my-app",
            Some("~9.2.0".into()),
        );
        assert_eq!(
            package,
            json!({
                "name": "my-app",
                "main": "app/app.js",
                "version": "1.0.0",
                "private": true,
                "dependencies": {"@nativescript/core": "~9.0.0"},
                "devDependencies": {"nativescript": "~9.2.0"},
            })
        );
    }
}
