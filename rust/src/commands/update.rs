use anyhow::Result;

use crate::config::{self, Js};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::migrate as migration;
use crate::ui;

const PLATFORMS: [&str; 2] = ["android", "ios"];

pub fn migrate(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    if !migration::is_needed(ctx, &project, &PLATFORMS, false) {
        ui::markdown(&format!(
            "__Project is compatible with NativeScript `v{}`__",
            ctx.version()
        ));
        return Ok(());
    }
    migration::migrate(ctx, &project)
}

pub fn can_update(ctx: &Ctx) -> Result<bool> {
    if migration::is_needed(ctx, &ctx.project()?, &PLATFORMS, true) {
        return Err(fail("This project is not compatible with the current NativeScript version and cannot be updated. Use \"ns migrate\" to make your project compatible."));
    }
    Ok(ctx.args.len() < 2)
}

pub fn update(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    if ctx.flag("markingMode") {
        let none = Js::String("none".into());
        config::set(
            &project.dir,
            ctx.string("config"),
            &ctx.config_env(),
            "android.markingMode",
            &none,
        )?;
        return Ok(());
    }
    migration::update(ctx, &project)
}
