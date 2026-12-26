pub mod appstore;
pub mod autocomplete;
pub mod build;
pub mod clean;
pub mod config;
pub mod create;
pub mod devices;
pub mod extension;
pub mod hooks;
pub mod info;
pub mod live;
pub mod native;
pub mod open;
pub mod platform;
pub mod plugin;
pub mod proxy;
pub mod resources;
pub mod run;
pub mod settings;
pub mod start;
pub mod test;
pub mod typings;
pub mod update;
pub mod widget;

use anyhow::Result;

use crate::ctx::Ctx;

#[derive(Debug, Clone, Copy)]
pub enum Params {
    None,
    Any,
    UpTo(usize),
    /// Exactly one, with the message for when it is missing.
    One(&'static str),
}

#[derive(Clone, Copy)]
pub struct Spec {
    pub params: Params,
    pub hooks: bool,
    pub project: bool,
    pub can: Option<fn(&Ctx) -> Result<bool>>,
    pub run: fn(&Ctx) -> Result<()>,
}

impl Spec {
    const fn new(params: Params, run: fn(&Ctx) -> Result<()>) -> Self {
        Self {
            params,
            hooks: true,
            project: false,
            can: None,
            run,
        }
    }

    const fn in_project(mut self) -> Self {
        self.project = true;
        self
    }

    const fn without_hooks(mut self) -> Self {
        self.hooks = false;
        self
    }

    const fn when(mut self, can: fn(&Ctx) -> Result<bool>) -> Self {
        self.can = Some(can);
        self
    }
}

pub fn find(name: &str) -> Option<Spec> {
    use Params::*;
    let spec = Spec::new;
    let name = match name.strip_prefix("devices|") {
        Some(rest) => &format!("device|{rest}"),
        Option::None => name,
    };
    Some(match name {
        "usage-reporting" => spec(UpTo(1), settings::usage_reporting).when(settings::known_state),
        "error-reporting" => spec(UpTo(1), settings::error_reporting).when(settings::known_state),
        "package-manager|*get" => spec(None, settings::package_manager),
        "package-manager|set" => spec(UpTo(1), settings::set_package_manager),
        "autocomplete|*default" => spec(None, autocomplete::offer),
        "autocomplete|enable" => spec(None, autocomplete::enable),
        "autocomplete|disable" => spec(None, autocomplete::disable),
        "autocomplete|status" => spec(None, autocomplete::status),
        "proxy|*get" => spec(None, proxy::get),
        "proxy|set" => spec(UpTo(3), proxy::set),
        "proxy|clear" => spec(None, proxy::clear),
        "extension|*list" => spec(None, extension::list),
        "extension|install" => spec(One(extension::INSTALL), extension::install),
        "extension|uninstall" => spec(One(extension::UNINSTALL), extension::uninstall),
        "config|*list" => spec(None, config::list).when(config::known_platform),
        "config|get" => spec(Any, config::get).when(config::can_get),
        "config|set" => spec(Any, config::set).when(config::can_set),
        "clean" => spec(None, clean::run),
        "create" => spec(UpTo(1), create::run).without_hooks(),
        "generate" => spec(Any, |_| {
            crate::ui::info("If you have ideas for this command, please discuss at https://nativescript.org/discord");
            Ok(())
        }),
        "plugin|*list" => spec(None, plugin::list).in_project(),
        "plugin|scan" => spec(None, plugin::scan).in_project(),
        "plugin|add" | "plugin|install" => spec(Any, plugin::add).in_project().when(plugin::can_add),
        "plugin|remove" => spec(Any, plugin::remove).in_project().when(plugin::can_remove),
        "plugin|update" => spec(Any, plugin::update).in_project().when(plugin::can_update),
        "plugin|create" => spec(Any, plugin::create).when(plugin::can_create),
        "hooks|*list" => spec(Any, hooks::list).in_project().when(hooks::valid_argument),
        "hooks|install" => spec(Any, hooks::install).in_project().when(hooks::valid_argument),
        "hooks|lock" => spec(Any, hooks::lock).in_project(),
        "hooks|verify" => spec(Any, hooks::verify).in_project(),
        "info" => spec(None, info::run),
        "fonts" => spec(None, resources::fonts).in_project(),
        "resources|update" => spec(Any, resources::update).in_project().when(resources::can_update),
        "resources|generate|icons" => spec(One(resources::IMAGE), resources::icons).in_project(),
        "resources|generate|splashes" => spec(One(resources::IMAGE), resources::splashes).in_project(),
        "native|add" => spec(Any, native::usage).in_project().when(native::never),
        "native|add|java" => spec(Any, native::java).in_project().when(native::one_name),
        "native|add|kotlin" => spec(Any, native::kotlin).in_project().when(native::one_name),
        "native|add|swift" => spec(Any, native::swift).in_project().when(native::one_name),
        "native|add|objective-c" => spec(Any, native::objective_c).in_project().when(native::one_name),
        "open|ios" => spec(None, open::ios).in_project(),
        "open|visionos" | "open|vision" => spec(None, open::visionos).in_project(),
        "open|android" => spec(None, open::android).in_project(),
        "typings" => spec(Any, typings::run).in_project().when(typings::can_run),
        "platform|*list" => spec(None, platform::list).in_project(),
        "platform|add" => spec(Any, platform::add).in_project().when(platform::can_add),
        "platform|remove" => spec(Any, platform::remove).in_project().when(platform::can_remove),
        "platform|update" => spec(Any, platform::update).in_project().when(platform::can_update),
        "platform|clean" => spec(Any, platform::clean).in_project().when(platform::can_clean),
        "prepare" => spec(UpTo(1), build::prepare).in_project().when(build::can_prepare),
        "build|ios" | "build|android" | "build|vision" | "build|visionos" | "build|tvos" => {
            spec(None, build::build).in_project().when(build::can_build)
        }
        "run|*all" | "run|ios" | "run|android" | "run|vision" | "run|visionos" | "run|tvos" => {
            spec(Any, run::run).in_project().when(run::can_run)
        }
        "debug|ios" | "debug|android" | "debug|vision" | "debug|visionos" => {
            spec(Any, run::debug).in_project().when(run::can_debug)
        }
        "deploy" => spec(UpTo(1), run::deploy).in_project().when(run::can_deploy),
        "start" => spec(Any, start::start),
        "embed" => spec(UpTo(3), build::embed).in_project().when(build::can_embed),
        "install" => spec(UpTo(1), build::install).in_project().without_hooks(),
        "plugin|build" => spec(Any, plugin::build).when(plugin::can_build),
        "test|ios" | "test|android" | "test|vision" | "test|visionos" | "test|tvos" => {
            spec(Any, test::test).in_project().when(test::can_test)
        }
        "test|init" => spec(None, test::init).in_project(),
        "dev-generate-messages" | "dev-generate-help" => spec(None, |_| {
            crate::ui::info("Messages and help pages are part of this program; there is nothing to generate.");
            Ok(())
        }),
        "apple-login" => spec(UpTo(2), appstore::login),
        "appstore|*list" => spec(UpTo(2), appstore::list).in_project(),
        "appstore|upload" | "publish|ios" => {
            spec(Any, appstore::upload).in_project().when(appstore::can_upload)
        }
        "widget|ios" => spec(Any, widget::ios).in_project(),
        "preview" => spec(Any, test::preview).in_project(),
        "live" => spec(Any, live::live),
        "doctor|*all" => spec(None, |ctx| crate::doctor::report(ctx, Option::None)),
        "doctor|ios" => spec(None, |ctx| crate::doctor::report(ctx, Some("ios"))),
        "doctor|android" => spec(None, |ctx| crate::doctor::report(ctx, Some("android"))),
        "setup|*" => spec(None, |_| crate::doctor::run_setup_script()),
        "migrate" => spec(None, update::migrate).in_project(),
        "update" => spec(Any, update::update).in_project().when(update::can_update),
        "device|*list" => spec(UpTo(1), devices::list),
        "device|android" => spec(None, devices::android),
        "device|ios" => spec(None, devices::ios),
        "device|log" => spec(None, devices::log),
        "device|run" => spec(UpTo(2), devices::run),
        "device|stop" => spec(UpTo(3), devices::stop),
        "device|list-applications" => spec(None, devices::list_applications),
        "device|uninstall" => spec(UpTo(1), devices::uninstall),
        "device|list-files" => spec(UpTo(2), devices::list_files),
        "device|get-file" => spec(UpTo(2), devices::get_file),
        "device|put-file" => spec(UpTo(3), devices::put_file),
        _ => return Option::None,
    })
}
