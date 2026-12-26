use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

use anyhow::Result;
use serde_json::{Value, json};

use super::build::{AAB, RELEASE, require_keys};
use super::run::{platform_of, require_host};
use crate::ctx::Ctx;
use crate::devices::{Devices, Search};
use crate::errors::{KARMA_FAILED, NEEDS_TEST_INIT, fail, fail_with_code};
use crate::native::{Platform, ipc};
use crate::proc::run as exec;
use crate::project::Project;
use crate::run::{self, origin};
use crate::{cleanup, doctor, dispatch, fsx, migrate, net, plugins, ui};

const RUNNER: &str = "@nativescript/unit-test-runner";
const VITEST_CONFIGS: [&str; 4] =
    ["vitest.config.mts", "vitest.config.ts", "vitest.config.mjs", "vitest.config.js"];

fn uses_vitest(project: &Project) -> bool {
    VITEST_CONFIGS.iter().any(|name| project.dir.join(name).exists())
}

fn is_configured(project: &Project) -> bool {
    let has = |name| fsx::resolve_package(name, &project.dir).is_some();
    match uses_vitest(project) {
        true => has("vitest"),
        false => (project.depends_on(RUNNER) || has(RUNNER)) && has("karma"),
    }
}

fn platform(ctx: &Ctx) -> Platform {
    platform_of(ctx).unwrap_or(Platform::Ios)
}

pub fn can_test(ctx: &Ctx) -> Result<bool> {
    let (project, platform) = (ctx.project()?, platform(ctx));
    if matches!(platform, Platform::Visionos | Platform::Tvos) && !uses_vitest(&project) {
        return Err(fail(format!(
            "{} unit testing requires the Vitest runner. Run '$ ns test init --framework vitest' to configure your project.",
            platform.title()
        )));
    }
    if !ctx.flag("force") {
        if ctx.flag("hmr") {
            return Err(fail("The `--hmr` option is not supported for this command."));
        }
        migrate::validate(ctx, &project, platform.name())?;
    }
    require_host(platform)?;
    doctor::require_for(ctx, &project, platform)?;
    if !is_configured(&project) {
        return Err(fail_with_code(
            "Error: In order to run unit tests, your project must already be configured by running $ ns test init.",
            NEEDS_TEST_INIT,
        ));
    }
    if platform == Platform::Android {
        require_keys(ctx, &[RELEASE, AAB])?;
    }
    Ok(true)
}

fn run_vitest(ctx: &Ctx, project: &Project) -> Result<()> {
    let package = fsx::resolve_package("vitest", &project.dir).ok_or_else(|| {
        fail("Unable to find 'vitest' in the project. Run '$ ns test init --framework vitest' first.")
    })?;
    if ctx.options.is_explicit("watch") && ctx.flag("watch") {
        ui::warn("'--watch' is not supported for on-device Vitest runs yet; running once.");
    }
    let mut command = exec("node")
        .arg(package.join("vitest.mjs"))
        .arg("run")
        .cwd(&project.dir)
        .env("NS_PLATFORM", platform(ctx).name());
    if ctx.env().get("codeCoverage").is_some_and(is_truthy) {
        command = command.arg("--coverage");
    }
    if let Some(device) = ctx.string("device") {
        command = command.env("NS_DEVICE", device);
    }
    match command.status()? {
        0 => Ok(()),
        _ => Err(fail("Test run failed.")),
    }
}

fn is_truthy(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false))
}

fn karma_options(ctx: &Ctx, project: &Project) -> Value {
    let platform = platform(ctx).name();
    let watch = ctx.flag("watch");
    let mut config = json!({
        "browsers": [platform],
        "configFile": project.dir.join("karma.conf.js"),
        "_NS": {
            "log": ui::level_name(),
            "path": ctx.string("path"),
            "tns": std::env::current_exe().ok(),
            "node": crate::proc::which("node".as_ref()),
            "env": ctx.env(),
            "options": {
                "debugTransport": ctx.flag("debugTransport"),
                "debugBrk": ctx.flag("debugBrk"),
                "watch": watch,
                "bundle": true,
                "appDirectoryRelativePath": project.app_relative(),
            },
        },
        "projectDir": project.dir,
        "bundle": true,
        "debugBrk": ctx.flag("debugBrk"),
        "appPath": project.app_relative(),
        "platform": platform,
    });
    if ui::enabled(ui::Level::Trace) {
        config["logLevel"] = "DEBUG".into();
    }
    if !watch {
        config["singleRun"] = true.into();
    }
    if ctx.flag("debugBrk") {
        config["browserNoActivityTimeout"] = 1_000_000_000.into();
    }
    config
}

/// Tells the app where the Karma server is.
fn describe_server(runner: &Path, message: &Value) -> Result<()> {
    let host = message["url"]["host"].as_str();
    if let Some(host) = host {
        let client = net::get_text(&format!("http://{host}/socket.io/socket.io.js"))?;
        fsx::write(&runner.join("socket.io.js"), client)?;
    }
    if let Some(options) = message["launcherConfig"].as_str() {
        let config = json!({
            "port": message["url"]["port"],
            "ips": origin::addresses(),
            "options": fsx::parse_json(options)?,
        });
        fsx::write(&runner.join("config.js"), format!("module.exports = {config}"))?;
    }
    Ok(())
}

/// Starts Karma; the CLI ends when it does.
fn start_karma(ctx: &Ctx, project: &Project) -> Result<Receiver<Value>> {
    let command = exec("node")
        .args(["-e", include_str!("../../assets/karma.cjs")])
        .cwd(&project.dir)
        .command();
    let (mut child, channel) = ipc::spawn(command)?;
    cleanup::kill(child.id());
    let (messages, mut karma) = channel.split();
    ipc::send(&mut karma, &json!({"karmaConfig": karma_options(ctx, project)}))?;
    let (sender, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for message in messages {
            if is_truthy(&message["url"]) || is_truthy(&message["launcherConfig"]) {
                let _ = sender.send(message);
            }
        }
        let code = child.wait().ok().and_then(|status| status.code());
        drop(karma);
        cleanup::keep(child.id());
        if cleanup::is_interrupted() {
            return;
        }
        let code = match code {
            Some(0) => 0,
            _ => dispatch::report(&fail("Test run failed."), ""),
        };
        cleanup::exit(code);
    });
    Ok(ready)
}

fn run_karma(ctx: &Ctx, project: &Project) -> Result<()> {
    ui::warn("Karma-based unit testing is deprecated and will be removed in a future release. Re-initialize your tests with '$ ns test init --framework vitest' to migrate.");
    let platform = platform(ctx);
    let search = Search { platform: Some(platform), start_emulator: true, ..Search::by_options(ctx) };
    let debugged = match ctx.flag("debugBrk") {
        true => Some(Devices::find(ctx, search)?.pick(ctx.flag("forDevice"), ctx.flag("emulator"))?),
        false => None,
    };
    let mut ctx = ctx.with(&ctx.command, vec![]);
    let mut env = ctx.env();
    env.insert("unitTesting".into(), true.into());
    ctx.options.set("env", env.into());

    plugins::ensure_installed(&ctx, project)?;
    let runner = fsx::resolve_package(RUNNER, &project.dir)
        .unwrap_or_else(|| project.dir.join("node_modules").join(RUNNER));
    let ready = start_karma(&ctx, project)?;
    let Ok(message) = ready.recv() else {
        return wait_for_karma();
    };
    describe_server(&runner, &message)
        .and_then(|()| run::run(&ctx, Some(platform), debugged))
        .map_err(|error| fail_with_code(format!("{error:#}"), KARMA_FAILED))?;
    wait_for_karma()
}

fn wait_for_karma() -> Result<()> {
    loop {
        std::thread::park();
    }
}

pub fn test(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    match uses_vitest(&project) {
        true => run_vitest(ctx, &project),
        false => run_karma(ctx, &project),
    }
}

const FRAMEWORKS: [&str; 4] = ["vitest", "jasmine", "mocha", "qunit"];
const KARMA: &[&str] = &["jasmine", "mocha", "qunit"];

struct Module {
    name: &'static str,
    version: &'static str,
    frameworks: &'static [&'static str],
    typescript_only: bool,
    is_dependency: bool,
}

const fn module(
    name: &'static str,
    version: &'static str,
    frameworks: &'static [&'static str],
) -> Module {
    Module { name, version, frameworks, typescript_only: false, is_dependency: false }
}

const fn types(
    name: &'static str,
    version: &'static str,
    frameworks: &'static [&'static str],
) -> Module {
    Module { typescript_only: true, ..module(name, version, frameworks) }
}

const MODULES: &[Module] = &[
    module("vitest", "~4.1.10", &["vitest"]),
    module("@vitest/runner", "~4.1.10", &["vitest"]),
    module(RUNNER, "^5.0.0-alpha.0", &["vitest"]),
    Module {
        is_dependency: true,
        ..module("@valor/nativescript-websockets", "^2.0.3", &["vitest"])
    },
    module("@jsdevtools/coverage-istanbul-loader", "3.0.5", KARMA),
    module("karma", "6.4.4", KARMA),
    module("karma-coverage", "2.2.1", KARMA),
    module("karma-nativescript-launcher", "1.0.0", KARMA),
    module("mocha", "12.0.3", &["mocha"]),
    module("karma-mocha", "2.0.1", &["mocha"]),
    module("karma-chai", "0.1.0", &["mocha"]),
    module("karma-jasmine", "4.0.2", &["jasmine"]),
    module("karma-qunit", "4.2.3", &["qunit"]),
    types("@types/karma-chai", "0.1.8", &["mocha"]),
    types("@types/mocha", "10.0.10", &["mocha"]),
    types("@types/jasmine", "7.0.0", &["jasmine"]),
    types("@types/qunit", "2.19.14", &["qunit"]),
    module("nyc", "18.0.0", KARMA),
];

/// The files `test init` puts into a project, by framework and extension.
fn asset(name: &str) -> &'static str {
    match name {
        "example.jasmine.js" => include_str!("../../assets/test/example.jasmine.js"),
        "example.jasmine.ts" => include_str!("../../assets/test/example.jasmine.ts"),
        "example.mocha.js" => include_str!("../../assets/test/example.mocha.js"),
        "example.mocha.ts" => include_str!("../../assets/test/example.mocha.ts"),
        "example.qunit.js" => include_str!("../../assets/test/example.qunit.js"),
        "example.qunit.ts" => include_str!("../../assets/test/example.qunit.ts"),
        "example.vitest.js" => include_str!("../../assets/test/example.vitest.js"),
        "example.vitest.ts" => include_str!("../../assets/test/example.vitest.ts"),
        "test-main.js" => include_str!("../../assets/test/test-main.js"),
        "test-main.ts" => include_str!("../../assets/test/test-main.ts"),
        "test-main.vitest.js" => include_str!("../../assets/test/test-main.vitest.js"),
        "test-main.vitest.ts" => include_str!("../../assets/test/test-main.vitest.ts"),
        _ => unreachable!("{name} is not a test asset"),
    }
}

fn install_module(ctx: &Ctx, dir: &Path, module: &Module) -> Result<()> {
    let manager = ctx.packages();
    let mut flags =
        vec![if module.is_dependency { "--save" } else { "--save-dev" }, "--save-exact"];
    if ctx.flag("ignoreScripts") {
        flags.push("--ignore-scripts");
    }
    manager.install_package(&format!("{}@{}", module.name, module.version), dir, &flags)?;
    let manifest = dir.join("node_modules").join(module.name).join("package.json");
    let installed = fsx::read_json(&manifest)?;
    let project = fsx::read_json(&dir.join("package.json"))?;
    let peers = installed["peerDependencies"].as_object().cloned().unwrap_or_default();
    flags[0] = "--save-dev";
    for (peer, version) in peers {
        let is_optional = installed["peerDependenciesMeta"][&peer]["optional"] == true;
        let has = |key: &str| project[key].get(&peer).is_some();
        if is_optional || has("dependencies") || has("devDependencies") {
            continue;
        }
        let version = version.as_str().filter(|v| !v.is_empty()).unwrap_or("*");
        if let Err(error) = manager.install_package(&format!("{peer}@{version}"), dir, &flags) {
            ui::error(format!("{error:#}"));
        }
    }
    Ok(())
}

/// Android blocks the unencrypted connection to the test server unless the app allows it.
fn allow_local_traffic(project: &Project) -> Result<Vec<String>> {
    let main = project.resources_dir().join("Android/src/main");
    let manifest = main.join("AndroidManifest.xml");
    let Ok(text) = fsx::read_text(&manifest) else {
        return Ok(vec![ui::yellow("Could not locate App_Resources/Android/src/main/AndroidManifest.xml. For Android test runs, allow cleartext traffic to 10.0.2.2 and 127.0.0.1 via a network security config.")]);
    };
    if text.contains("networkSecurityConfig") {
        return Ok(vec![ui::yellow("AndroidManifest.xml already sets android:networkSecurityConfig — make sure it permits cleartext traffic to 10.0.2.2 and 127.0.0.1 for test runs.")]);
    }
    let mut notes = vec![];
    let config = main.join("res/xml/network_security.xml");
    if !config.exists() {
        fsx::write(&config, include_str!("../../assets/test/network_security.xml"))?;
        notes.push(format!(
            "Added {}",
            ui::yellow("App_Resources/Android/src/main/res/xml/network_security.xml")
        ));
    }
    let tag = regex::Regex::new(r"<application\b").unwrap();
    let with = r#"<application android:networkSecurityConfig="@xml/network_security""#;
    fsx::write(&manifest, tag.replace(&text, with).as_bytes())?;
    notes.push(format!(
        "Set {} in AndroidManifest.xml",
        ui::yellow("android:networkSecurityConfig")
    ));
    Ok(notes)
}

fn closing_notes(vitest: bool) -> Vec<String> {
    let command = |line: &str| format!("  {} {}", ui::grey("$"), ui::green(line));
    let mut notes = vec![];
    if vitest {
        notes.push(ui::yellow("Note: emulator/simulator test runs connect over the local loopback. When testing on a physical Android device, keep it connected over USB (adb reverse is set up automatically); for a physical iOS, visionOS or tvOS device, pass a reachable 'url' to the coordinator in your test entry."));
    } else {
        notes.extend([
            ui::yellow("Note: @nativescript/unit-test-runner was included in \"dependencies\" as a convenience to automatically adjust your app's Info.plist on iOS and AndroidManifest.xml on Android to ensure the socket connects properly."),
            String::new(),
            ui::yellow("For production you may want to move to \"devDependencies\" and manage the settings yourself."),
            String::new(),
            ui::yellow("Karma-based unit testing is deprecated and will be removed in a future release. Consider '$ ns test init --framework vitest'."),
        ]);
    }
    notes.extend(["", "", "You can now run your tests:", ""].map(String::from));
    notes.extend([command("ns test ios"), command("ns test android")]);
    if vitest {
        notes.extend([
            command("ns test visionos"),
            command("ns test tvos"),
            String::new(),
            "or directly through Vitest (editor extensions, CI):".into(),
            String::new(),
            command("NS_PLATFORM=ios npx vitest run"),
        ]);
    }
    notes.push(String::new());
    notes
}

pub fn init(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    let framework = match ctx.string("framework") {
        Some(framework) => framework.to_string(),
        None => {
            let names = FRAMEWORKS.map(String::from);
            names[ui::select("Select testing framework:", &names)?].clone()
        }
    };
    let framework = framework.as_str();
    if !FRAMEWORKS.contains(&framework) {
        return Err(fail(format!(
            "Unknown or unsupported unit testing framework: {framework}."
        )));
    }
    let typescript = matches!(project.flavor(), "Pure TypeScript" | "Angular");
    let extension = if typescript { ".ts" } else { ".js" };
    let vitest = framework == "vitest";
    if !ctx.flag("disableNpmInstall") {
        let wanted = |m: &&Module| {
            m.frameworks.contains(&framework) && (typescript || !m.typescript_only)
        };
        for module in MODULES.iter().filter(wanted) {
            install_module(ctx, &project.dir, module)?;
        }
    }
    if !vitest {
        plugins::add(ctx, &ctx.reload_project()?, &format!("{RUNNER}@^4.0.0"))?;
    }
    ui::clear_screen();

    let (app, dir) = (project.app_dir(), &project.dir);
    let shown = |path: &Path| ui::yellow(&fsx::relative(dir, path).display().to_string());
    let tests = app.join("tests");
    let mut notes = vec![];
    let has_tests = tests.exists();
    if has_tests {
        notes.push(ui::yellow(&format!(
            "Note: The \"{}\" directory already exists, will not create example tests in the project.\nYou may create \"<filename>.spec{extension}\" files anywhere you'd like.\n",
            fsx::relative(dir, &tests).display()
        )));
    }
    fsx::ensure_dir(&tests)?;
    if vitest {
        fsx::write(
            &dir.join("vitest.config.mts"),
            include_str!("../../assets/test/vitest.config.mts"),
        )?;
        notes.push(format!("Added/replaced {}", ui::yellow("vitest.config.mts")));
        notes.extend(allow_local_traffic(&project)?);
    } else {
        let frameworks = match framework {
            "mocha" => "'mocha', 'chai'".into(),
            other => format!("'{other}'"),
        };
        let config = migrate::karma_config(&project.app_relative(), &frameworks);
        fsx::write(&dir.join("karma.conf.js"), config)?;
    }
    if !has_tests {
        let example = tests.join(format!("example.spec{extension}"));
        fsx::write(&example, asset(&format!("example.{framework}{extension}")))?;
        notes.push(format!("Added example test: {}", shown(&example)));
    }
    let main: PathBuf = app.join(format!("test{extension}"));
    if !main.exists() {
        let kind = if vitest { ".vitest" } else { "" };
        fsx::write(&main, asset(&format!("test-main{kind}{extension}")))?;
        notes.push(format!("Main test entrypoint created: {}", shown(&main)));
    }
    if !vitest || typescript {
        let config = include_str!("../../assets/test/tsconfig.spec.json")
            .replace("${ basePath }", &project.app_relative());
        fsx::write(&dir.join("tsconfig.spec.json"), config)?;
        notes.push(format!("Added/replaced {}", ui::yellow("tsconfig.spec.json")));
    }
    let done = format!(
        "{} {} {}",
        ui::green("Tests using"),
        ui::cyan(framework),
        ui::green("were successfully initialized.")
    );
    let mut lines = vec![done, String::new()];
    lines.extend(notes);
    lines.push(String::new());
    lines.extend(closing_notes(vitest));
    ui::info(lines.join("\n"));
    Ok(())
}

const PREVIEW: &str = "@nativescript/preview-cli";

pub fn preview(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    let manager = ctx.packages();
    if !ctx.flag("disableNpmInstall") {
        manager.install_package(
            &format!("{PREVIEW}@latest"),
            &project.dir,
            &["--save-dev", "--save-exact"],
        )?;
    }
    let Some(package) = fsx::resolve_package(PREVIEW, &project.dir) else {
        let add = match manager.name() {
            "yarn" | "yarn2" => "yarn add -D",
            "pnpm" => "pnpm install --save-dev",
            "bun" => "bun add --dev",
            _ => "npm install --save-dev",
        };
        ui::info(
            [
                "Uhh ohh, no Preview CLI found.",
                "",
                "This should not happen under regular circumstances, but seems like it did somehow... :(",
                "Good news though, you can install the Preview CLI by running",
                "",
                &format!("  {}", ui::green(&format!("{add} {PREVIEW}"))),
                "",
                "Once installed, run this command again and everything should work!",
                "If it still fails, you can invoke the preview-cli directly as a last resort with",
                "",
                &ui::cyan("  ./node_modules/.bin/preview-cli"),
                "",
                "And if you are still having issues, try again - or reach out on Discord/open an issue on GitHub.",
            ]
            .join("\n"),
        );
        return Err(fail("Running preview failed."));
    };
    let args = std::env::args().skip_while(|arg| arg != "preview").skip(1);
    exec("node").arg(package.join("dist/index.js")).args(args).status().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_framework_has_its_files_and_modules() {
        for framework in FRAMEWORKS {
            for extension in [".js", ".ts"] {
                assert!(!asset(&format!("example.{framework}{extension}")).is_empty());
            }
            assert!(MODULES.iter().any(|m| m.frameworks.contains(&framework)));
        }
    }

    #[test]
    fn android_apps_get_a_network_security_config_once() {
        let (_dir, project) = crate::project::tests::sample(json!({"name": "a"}), "export default { id: 'a.b' }");
        assert!(allow_local_traffic(&project).unwrap()[0].contains("Could not locate"));
        let manifest = project.resources_dir().join("Android/src/main/AndroidManifest.xml");
        fsx::write(&manifest, "<manifest><application android:name=\"x\"/></manifest>").unwrap();
        assert_eq!(allow_local_traffic(&project).unwrap().len(), 2);
        assert_eq!(
            fsx::read_text(&manifest).unwrap(),
            "<manifest><application android:networkSecurityConfig=\"@xml/network_security\" android:name=\"x\"/></manifest>"
        );
        assert!(allow_local_traffic(&project).unwrap()[0].contains("already sets"));
    }
}
