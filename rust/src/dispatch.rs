use anyhow::Result;
use serde_json::{Value, json};

use crate::argv::{self, Argv};
use crate::commands::{self, Params, Spec};
use crate::ctx::{Ctx, registry};
use crate::errors::{CliError, EXIT_FAILURE, EXIT_NOT_STARTED, fail, fail_with_help};
use crate::net;
use crate::packages::semver;
use crate::registry::{Route, display_name};
use crate::settings::{default_profile_dir, profile_dir};
use crate::{extensions, help, ui};

fn normalize(options: &mut Argv) -> Result<()> {
    if options.is_explicit("release")
        && options.flag("release")
        && options.is_explicit("hmr")
        && options.flag("hmr")
    {
        return Err(fail(
            "The options --release and --hmr cannot be used simultaneously.",
        ));
    }
    for (alias, name) in [
        ("ts", "tsc"),
        ("typescript", "tsc"),
        ("angular", "ng"),
        ("vuejs", "vue"),
        ("javascript", "js"),
        ("simulator", "emulator"),
    ] {
        if options.flag(alias) {
            options.set(name, true.into());
        }
    }
    if options.flag("justlaunch") {
        options.set("watch", false.into());
    }
    let hot = options.flag("hmr")
        && !["release", "debugBrk", "justlaunch"]
            .iter()
            .any(|name| options.flag(name));
    options.set("hmr", hot.into());
    Ok(())
}

fn check_params(spec: &Spec, ctx: &Ctx) -> Result<()> {
    let given = ctx.args.len();
    match spec.params {
        Params::Any => Ok(()),
        Params::None if given > 0 => {
            Err(fail_with_help("This command doesn't accept parameters."))
        }
        Params::None => Ok(()),
        Params::UpTo(most) if given > most => Err(fail_with_help(format!(
            "This command accepts at most {most} parameter(s), but {given} were provided."
        ))),
        Params::UpTo(_) => Ok(()),
        Params::One(missing) if given == 0 => Err(fail_with_help(format!(
            "You need to provide all the required parameters.\n{missing}"
        ))),
        Params::One(_) if given > 1 => Err(fail_with_help(format!(
            "This command accepts at most 1 parameter(s), but {given} were provided."
        ))),
        Params::One(_) => Ok(()),
    }
}

fn can_execute(spec: &Spec, ctx: &Ctx) -> Result<bool> {
    check_params(spec, ctx)?;
    if spec.project {
        ctx.project()?;
    }
    match spec.can {
        Some(can) => can(ctx),
        None => Ok(true),
    }
}

fn refusal(ctx: &Ctx) -> String {
    let words: Vec<&str> = std::iter::once(ctx.command.as_str())
        .chain(ctx.args.iter().map(String::as_str))
        .collect();
    format!("Command '{}' cannot be executed.", words.join(" "))
}

pub fn refused(ctx: &Ctx) -> anyhow::Error {
    fail_with_help(refusal(ctx))
}

/// Runs another command in this process, with the options already parsed.
pub fn run_nested(ctx: &Ctx) -> Result<()> {
    let spec = commands::find(&ctx.command)
        .ok_or_else(|| fail(format!("Unknown command '{}'.", display_name(&ctx.command))))?;
    if !can_execute(&spec, ctx)? {
        return Err(refused(ctx));
    }
    (spec.run)(ctx)
}

pub fn report(error: &anyhow::Error, command: &str) -> i32 {
    let known = error.downcast_ref::<CliError>();
    let text = format!("{error:#}");
    if !text.is_empty() {
        ui::error(text);
    }
    if known.is_some_and(|e| e.suggest_help) {
        help::suggest(Some(command));
    }
    known.map_or(EXIT_FAILURE, |e| e.code)
}

pub fn run_command(ctx: &Ctx) -> i32 {
    if let Some(extension) = registry().find(&ctx.command).and_then(|c| c.extension.as_ref()) {
        return match extensions::run(ctx, extension) {
            Ok(code) => code,
            Err(error) => report(&error, &ctx.command),
        };
    }
    let Some(spec) = commands::find(&ctx.command) else {
        ui::error(format!(
            "Command '{}' is not available in this version of the CLI.",
            display_name(&ctx.command)
        ));
        return EXIT_FAILURE;
    };
    match can_execute(&spec, ctx) {
        Ok(true) => {}
        Ok(false) => return report(&refused(ctx), &ctx.command),
        Err(error) => return report(&error, &ctx.command),
    }
    match (spec.run)(ctx) {
        Ok(()) => 0,
        Err(error) => report(&error, &ctx.command),
    }
}

fn unknown(name: &str) -> i32 {
    ui::error(format!("Unknown command '{name}'."));
    help::suggest(None);
    let similar = registry().similar(name);
    if !similar.is_empty() {
        ui::error(format!("Did you mean?\n\t{}", similar.join("\n\t")));
    }
    0
}

fn print_version(ctx: &Ctx) {
    ui::info(ctx.version());
    if ctx.flag("json") {
        return;
    }
    let status = ui::Status { silent: false };
    let spinner = status.spin("Checking for updates...");
    let latest = ctx.packages().latest_version("nativescript");
    drop(spinner);
    match latest {
        Ok(latest) if semver::gte(ctx.version(), &latest) => status.succeed("Up to date."),
        Ok(latest) => status.info(&format!(
            "New version of NativeScript CLI is available ({latest}), run '{}' to update.",
            ctx.packages().global_update_command()
        )),
        Err(error) => {
            ui::trace(format!("{error:#}"));
            status.warn("Unable to check for updates.");
        }
    }
}

fn show_help(name: &str, args: &[String]) -> i32 {
    let (page, known) = match registry().route(name, args) {
        Route::Command { name, .. } | Route::Group { name } => (name, true),
        Route::Unknown { name } => (name, false),
    };
    if help::print(&page) || (page.contains('|') && help::print(name)) {
        return 0;
    }
    ui::error(if known {
        format!("Unable to find help for '{name}'")
    } else {
        format!(
            "Unknown command '{}'. Try '$ ns help' for a full list of supported commands.",
            display_name(&page)
        )
    });
    EXIT_FAILURE
}

fn complete(words: &[String]) {
    let current = words.last().map_or("", String::as_str);
    if current.starts_with('-') {
        for name in registry().globals.keys() {
            println!("--{}", argv::kebab(name));
        }
        return;
    }
    let depth = words.len().saturating_sub(1);
    let mut seen = vec![];
    for command in &registry().commands {
        let parts: Vec<&str> = command.name.split('|').collect();
        let prefix = parts.iter().zip(words).take(depth);
        if command.name == "/?" || !prefix.clone().all(|(part, word)| part == word) {
            continue;
        }
        if let Some(part) = parts.get(depth).map(|p| p.trim_start_matches('*'))
            && !part.is_empty()
            && !seen.contains(&part)
        {
            seen.push(part);
            println!("{part}");
        }
    }
}

pub fn warn_about_options(options: &Argv) -> Result<()> {
    let strict = std::env::var("NS_STRICT_OPTIONS").is_ok_and(|v| v == "error");
    for warning in &options.warnings {
        if strict {
            return Err(fail_with_help(warning));
        }
        ui::warn(format!(
            "{warning} This will become an error in a future release. Set NS_STRICT_OPTIONS=error to preview that behavior."
        ));
    }
    Ok(())
}

pub fn parse(args: &[String], table: &argv::OptionTable) -> Result<Argv> {
    let mut options = argv::parse(args, table)?;
    normalize(&mut options)?;
    Ok(options)
}

pub fn main(args: Vec<String>) -> i32 {
    let code = execute_line(args);
    crate::cleanup::run_all();
    code
}

/// Lets `resolveCommand` hooks see, and replace, what is about to run.
fn resolve(options: Argv, name: String, words: Vec<String>) -> Result<(String, Vec<String>)> {
    let args = json!({
        "commandName": name,
        "commandArguments": words,
        "argv": std::env::args().collect::<Vec<_>>(),
    });
    let ctx = Ctx::new(options, &name, words);
    let outcome = ctx.before("resolveCommand", None, args.clone())?;
    ctx.after("resolveCommand", None, args)?;
    let resolved = outcome.result.unwrap_or(outcome.args);
    Ok((
        resolved["commandName"].as_str().map_or(name, Into::into),
        serde_json::from_value(resolved["commandArguments"].clone()).unwrap_or(ctx.args),
    ))
}

fn execute_line(mut args: Vec<String>) -> i32 {
    args.retain(|a| a != "--no-local-cli");
    if let [option, file] = &args[..]
        && option == extensions::SERVE
    {
        return extensions::serve(file.as_ref());
    }
    if let Some(at) = args.iter().position(|a| a == "--get-yargs-completions") {
        extensions::register(&default_profile_dir());
        complete(args.get(at + 2..).unwrap_or_default());
        return 0;
    }
    let options = match parse(&args, &registry().globals) {
        Ok(options) => options,
        Err(error) => return report(&error, ""),
    };
    match options.string("log") {
        Some(level) => ui::set_level(level),
        None if options.flag("verbose") => ui::set_level("TRACE"),
        None => {}
    }

    extensions::register(&profile_dir(&options));

    let mut words = options.positionals.clone();
    let mut wants_help = options.flag("help") || words.is_empty();
    if words.len() > 1 && words.last().is_some_and(|w| w == "/?" || w == "?") {
        words.pop();
        wants_help = true;
    }
    let name = if words.is_empty() {
        String::new()
    } else {
        words.remove(0).to_lowercase()
    };

    if options.flag("version") {
        print_version(&Ctx::new(options, "", vec![]));
        return 0;
    }
    if wants_help {
        return match (name.as_str(), words.split_first()) {
            ("help" | "/?", Some((name, rest))) => show_help(&name.to_lowercase(), rest),
            ("help" | "/?", None) => show_help("", &[]),
            _ => show_help(&name, &words),
        };
    }
    if matches!(name.as_str(), "help" | "/?") {
        return match words.split_first() {
            Some((name, rest)) => show_help(&name.to_lowercase(), rest),
            None => show_help("", &[]),
        };
    }

    let (name, words) = match resolve(options, name, words) {
        Ok(resolved) => resolved,
        Err(error) => {
            report(&error, "");
            return EXIT_NOT_STARTED;
        }
    };
    let (command, arguments) = match registry().route(&name, &words) {
        Route::Command { name, args } => (name, args),
        Route::Group { name } => {
            let message = format!("The input is not valid sub-command for '{name}' command.");
            return report(&fail_with_help(message), &name);
        }
        Route::Unknown { name } => return unknown(&name),
    };

    let spec = registry().find(&command).expect("routed commands exist");
    let options = match parse(&args, &registry().options_for(spec)) {
        Ok(options) => options,
        Err(error) => return report(&error, &command),
    };
    if !spec.allow_unknown_options {
        if let Err(error) = warn_about_options(&options) {
            return report(&error, &command);
        }
    }

    let ctx = Ctx::new(options, &command, arguments);
    if let Some(proxy) = commands::proxy::configured(&ctx) {
        net::use_proxy(proxy);
    }
    run_command(&ctx)
}

/// The value hooks receive as `hookArgs`, for methods that take the project.
pub fn hook_args(project: &crate::project::Project, extra: Value) -> Value {
    let mut args = json!({ "projectData": project.to_json() });
    if let (Some(args), Value::Object(extra)) = (args.as_object_mut(), extra) {
        args.extend(extra);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(line: &str) -> Result<Argv> {
        let args: Vec<String> = line.split_whitespace().map(Into::into).collect();
        parse(&args, &registry().globals)
    }

    #[test]
    fn hot_reload_is_off_for_builds_that_cannot_use_it() {
        assert!(options("run ios").unwrap().flag("hmr"));
        for line in ["run --release", "run --justlaunch", "debug --debug-brk", "run --no-hmr"] {
            assert!(!options(line).unwrap().flag("hmr"), "{line}");
        }
        assert!(options("run --release --hmr").is_err());
        assert!(!options("run --justlaunch").unwrap().flag("watch"));
    }

    #[test]
    fn hooks_can_replace_the_command_that_runs() {
        let (_dir, project) = crate::project::tests::sample(
            json!({"dependencies": {"@nativescript/core": "9.0.0"}}),
            "export default { id: 'a.b', appPath: 'app' }",
        );
        let hook = "module.exports = (hookArgs) => { hookArgs.commandArguments.push('id'); }";
        crate::fsx::write(&project.dir.join("hooks/before-resolveCommand.js"), hook).unwrap();
        let options = options(&format!("config get --path {}", project.dir.display())).unwrap();
        let (name, words) = resolve(options, "config".into(), vec!["get".into()]).unwrap();
        assert_eq!((name.as_str(), words), ("config", vec!["get".to_string(), "id".into()]));
    }

    #[test]
    fn every_registered_command_has_an_implementation() {
        let missing: Vec<&str> = registry()
            .commands
            .iter()
            .filter(|c| !c.parent)
            .map(|c| c.name.as_str())
            .filter(|name| !matches!(*name, "help" | "/?"))
            .filter(|name| commands::find(name).is_none())
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    }
}
