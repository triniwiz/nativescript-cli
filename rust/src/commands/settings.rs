use anyhow::Result;

use crate::ctx::Ctx;
use crate::errors::{fail, fail_with_help};
use crate::packages::{MANAGERS, Manager};
use crate::ui;

pub fn known_state(ctx: &Ctx) -> Result<bool> {
    let state = ctx.arg(0).unwrap_or_default();
    if ["", "enable", "disable", "status"].contains(&state.to_lowercase().as_str()) {
        return Ok(true);
    }
    Err(fail_with_help(format!(
        "The value '{state}' is not valid. Valid values are 'enable', 'disable' and 'status'."
    )))
}

fn reporting(ctx: &Ctx, key: &str, name: &str) -> Result<()> {
    let settings = ctx.settings();
    match ctx.arg(0).unwrap_or_default().to_lowercase().as_str() {
        "enable" => {
            settings.set(key, "true".into())?;
            ui::info(format!("{name} is now enabled."));
        }
        "disable" => {
            settings.set(key, "false".into())?;
            ui::info(format!("{name} is now disabled."));
        }
        _ => {
            let enabled = settings.get(key).map(|v| v == "true" || v == true);
            if ctx.flag("json") {
                ui::info(serde_json::json!({ "enabled": enabled }).to_string());
            } else {
                let status = match enabled {
                    Some(true) => "enabled",
                    Some(false) => "disabled",
                    None => "disabled until confirmed",
                };
                ui::info(format!("{name} is {status}."));
            }
        }
    }
    Ok(())
}

pub fn usage_reporting(ctx: &Ctx) -> Result<()> {
    reporting(ctx, "TrackFeatureUsage", "Usage reporting")
}

pub fn error_reporting(ctx: &Ctx) -> Result<()> {
    reporting(ctx, "TrackExceptions", "Error reporting")
}

pub fn package_manager(ctx: &Ctx) -> Result<()> {
    let name = ctx.settings().string("packageManager");
    ui::markdown(&format!(
        "Your current package manager is `{}`.",
        name.as_deref().unwrap_or("npm")
    ));
    Ok(())
}

pub fn set_package_manager(ctx: &Ctx) -> Result<()> {
    let name = ctx.arg(0).unwrap_or("undefined");
    if Manager::parse(name).is_none() {
        return Err(fail(format!(
            "{name} is not a valid package manager. Supported values are: {}.",
            MANAGERS.join(", ")
        )));
    }
    ctx.settings().set("packageManager", name.into())?;
    ui::markdown(&format!(
        "Please ensure you have the directory containing `{name}` executable available in your PATH."
    ));
    ui::markdown(&format!("You've successfully set `{name}` as your package manager."));
    Ok(())
}
