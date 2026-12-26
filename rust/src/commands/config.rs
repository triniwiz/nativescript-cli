use anyhow::Result;

use crate::config::{self, Js, PLATFORMS};
use crate::ctx::Ctx;
use crate::errors::{fail, fail_with_help};
use crate::ui;

fn describe(value: &Js, depth: usize) -> String {
    let lines = |entries: Vec<(String, &Js)>| {
        let lines: Vec<String> = entries
            .into_iter()
            .map(|(key, value)| {
                let label = format!("{}{key}: ", "  ".repeat(depth));
                ui::green(&label) + &describe(value, depth + 1)
            })
            .collect();
        format!("{}{}", if depth > 0 { "\n" } else { "" }, lines.join("\n"))
    };
    match value {
        Js::Object(map) => lines(map.iter().map(|(k, v)| (k.clone(), v)).collect()),
        Js::Array(items) => {
            lines(items.iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect())
        }
        Js::Function(_) => ui::yellow("(function)"),
        other => ui::yellow(&other.display()),
    }
}

pub fn known_platform(ctx: &Ctx) -> Result<bool> {
    match ctx.string("platform") {
        Some(name) if !PLATFORMS.contains(&name.to_lowercase().as_str()) => {
            Err(fail_with_help(format!(
                "Unknown platform {name}. Use one of: {}.",
                PLATFORMS.join(", ")
            )))
        }
        _ => Ok(true),
    }
}

fn needs_key(ctx: &Ctx) -> Result<()> {
    match ctx.arg(0) {
        Some(key) if !key.is_empty() => Ok(()),
        _ => Err(fail_with_help("You must specify a key. Eg: ios.id")),
    }
}

pub fn can_get(ctx: &Ctx) -> Result<bool> {
    needs_key(ctx)?;
    known_platform(ctx)
}

pub fn can_set(ctx: &Ctx) -> Result<bool> {
    needs_key(ctx)?;
    match ctx.arg(1) {
        Some(value) if !value.is_empty() => Ok(true),
        _ => Err(fail_with_help("You must specify a value.")),
    }
}

fn read(ctx: &Ctx) -> Result<Js> {
    let dir = ctx.project_dir().unwrap_or_else(|| ctx.base_dir());
    let mut env = ctx.config_env();
    env.platform = ctx.string("platform").map(str::to_lowercase);
    config::read(&dir, ctx.string("config"), &env)
}

pub fn list(ctx: &Ctx) -> Result<()> {
    match read(ctx) {
        Ok(config) => ui::info(describe(&config, 0)),
        Err(error) => ui::info(format!("Failed to read config. Error is:  {error:#}")),
    }
    Ok(())
}

pub fn get(ctx: &Ctx) -> Result<()> {
    let key = ctx.arg(0).unwrap_or_default();
    match read(ctx) {
        Ok(config) => ui::info(match config.at(key) {
            Some(Js::String(text)) => text.clone(),
            Some(value) => value.inspect(),
            None => "undefined".into(),
        }),
        Err(error) => ctx.trace_error(&format!("Failed to read {key}."), &error),
    }
    Ok(())
}

pub fn set(ctx: &Ctx) -> Result<()> {
    let (key, raw) = (ctx.arg(0).unwrap_or_default(), ctx.arg(1).unwrap_or_default());
    let dir = ctx.project_dir().unwrap_or_else(|| ctx.base_dir());
    let current = read(ctx)?.at(key).cloned();
    if current.as_ref().is_some_and(Js::is_container) {
        return Err(fail("Unable to change object values. Please update individual values instead.\nEg: ns config set android.codeCache true"));
    }
    let value = match serde_json::from_str(raw) {
        Ok(json) => Js::from_json(&json),
        Err(_) => Js::String(raw.into()),
    };
    let shown = current.as_ref().filter(|c| c.truthy()).map(|c| ui::yellow(&c.display()));
    let (verb, from) = match current {
        Some(_) => ("Updating", format!(" from {} ", shown.unwrap_or_default())),
        None => ("Setting", " ".into()),
    };
    ui::info(format!(
        "{verb} {}{from}to {}",
        ui::green(key),
        ui::cyan(&value.display())
    ));
    let updated = config::set(&dir, ctx.string("config"), &ctx.config_env(), key, &value)
        .unwrap_or_else(|error| {
            ctx.trace_error("Could not update config.", &error);
            false
        });
    if !updated {
        return Err(fail(format!("Could not set {key}.")));
    }
    ui::info("Done");
    Ok(())
}
