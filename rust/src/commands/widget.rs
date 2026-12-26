use std::path::Path;

use anyhow::Result;
use plist::Value as Plist;
use serde_json::json;

use crate::config::{self, value::Js};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::ios::plists;
use crate::project::Project;
use crate::{fsx, ui};

const SHARED: &str = "Shared_Resources/iOS/SharedWidget";
const APP_GROUPS: &str = "com.apple.security.application-groups";
const SWIFT_BUILD: &str = "# Swift\n.build\n.swiftpm";

struct Widget {
    name: String,
    capital: String,
    id: String,
    live_activity: bool,
    home_screen: bool,
}

impl Widget {
    fn new(name: &str, id: &str, live_activity: bool, home_screen: bool) -> Self {
        let name = name.to_lowercase();
        let mut letters = name.chars();
        let capital = letters
            .next()
            .map(|first| first.to_uppercase().chain(letters).collect())
            .unwrap_or_default();
        Self { name, capital, id: id.into(), live_activity, home_screen }
    }

    fn fill(&self, template: &str) -> String {
        template
            .replace("{{capital}}", &self.capital)
            .replace("{{name}}", &self.name)
            .replace("{{id}}", &self.id)
    }

    fn share(&self, ctx: &Ctx, project: &Project) -> Result<()> {
        let dir = project.dir.join(SHARED);
        let model = dir.join(format!("Sources/SharedWidget/{}Model.swift", self.capital));
        if model.exists() {
            return Ok(());
        }
        let package = dir.join("Package.swift");
        let is_new = !package.exists();
        if is_new {
            fsx::write(&package, include_str!("../../assets/widget/Package.swift"))?;
        }
        fsx::write(&model, self.fill(include_str!("../../assets/widget/Model.swift")))?;
        self.depend_on_shared(ctx, project)?;
        let ignored = project.dir.join(".gitignore");
        if let Ok(text) = fsx::read_text(&ignored)
            && !text.contains(SWIFT_BUILD)
        {
            fsx::write(&ignored, format!("{text}\n{SWIFT_BUILD}\n"))?;
        }
        if is_new {
            ui::info(format!("\nCreated Shared Resources: {SHARED}.\n"));
        }
        Ok(())
    }

    fn depend_on_shared(&self, ctx: &Ctx, project: &Project) -> Result<()> {
        let (name, env) = (ctx.string("config"), ctx.config_env());
        let config = config::read(&project.dir, name, &env)?;
        let mut packages = match config.at("ios.SPMPackages") {
            Some(packages) => packages.to_json(),
            None => json!([]),
        };
        let all = packages.as_array_mut().ok_or_else(|| fail("ios.SPMPackages is not a list."))?;
        match all.iter_mut().find(|p| p["name"] == "SharedWidget") {
            Some(shared) => match shared["targets"].as_array_mut() {
                Some(targets) if targets.contains(&json!(self.name)) => return Ok(()),
                Some(targets) => targets.push(json!(self.name)),
                None => shared["targets"] = json!([self.name]),
            },
            None => all.push(json!({
                "name": "SharedWidget",
                "libs": ["SharedWidget"],
                "path": format!("./{SHARED}"),
                "targets": [self.name],
            })),
        }
        let updated =
            config::set(&project.dir, name, &env, "ios.SPMPackages", &Js::from_json(&packages))?;
        if !updated {
            ui::warn(format!("Add this to your config: ios.SPMPackages = {packages}"));
        }
        Ok(())
    }

    fn write_extension(&self, resources: &Path) -> Result<()> {
        let extensions = resources.join("extensions");
        let dir = extensions.join(&self.name);
        if dir.join("extension.json").exists() {
            return Ok(());
        }
        let file = |name: &str, template: &str| fsx::write(&dir.join(name), self.fill(template));
        let shown = |is_shown: bool, view: &str| match is_shown {
            true => format!("{}{view}()", self.capital),
            false => String::new(),
        };
        file("Info.plist", include_str!("../../assets/widget/Info.plist"))?;
        file("PrivacyInfo.xcprivacy", include_str!("../../assets/widget/PrivacyInfo.xcprivacy"))?;
        file(
            &format!("{}Bundle.swift", self.capital),
            &include_str!("../../assets/widget/Bundle.swift")
                .replace("{{home}}", &shown(self.home_screen, "HomeScreenWidget"))
                .replace("{{live}}", &shown(self.live_activity, "LiveActivity")),
        )?;
        if self.live_activity {
            file(
                &format!("{}LiveActivity.swift", self.capital),
                include_str!("../../assets/widget/LiveActivity.swift"),
            )?;
        }
        if self.home_screen {
            file(
                &format!("{}HomeScreenWidget.swift", self.capital),
                include_str!("../../assets/widget/HomeScreenWidget.swift"),
            )?;
        }
        self.add_profile(&extensions.join("provisioning.json"))?;
        let entitlements = include_str!("../../assets/widget/app.entitlements");
        file(&format!("{}.entitlements", self.name), entitlements)?;
        self.allow_in_app(resources, entitlements)?;
        file("extension.json", include_str!("../../assets/widget/extension.json"))?;
        self.announce();
        Ok(())
    }

    fn add_profile(&self, path: &Path) -> Result<()> {
        let mut profiles = fsx::try_json(path).filter(|p| p.is_object()).unwrap_or(json!({}));
        let id = format!("{}.{}", self.id, self.name);
        if profiles.get(&id).is_none() {
            profiles[id] = json!("{set-your-provision-profile-id}");
        }
        fsx::write(path, fsx::to_json(&profiles, "    "))
    }

    fn allow_in_app(&self, resources: &Path, entitlements: &str) -> Result<()> {
        let info = resources.join("Info.plist");
        if info.exists() {
            let mut values = plists::read(&info)?;
            if values.get("NSSupportsLiveActivities").is_none() {
                values.insert("NSSupportsLiveActivities".into(), true.into());
                plists::write(&info, &values)?;
            }
        }
        let own = resources.join("app.entitlements");
        if !own.exists() {
            return fsx::write(&own, self.fill(entitlements));
        }
        let mut values = plists::read(&own)?;
        if values.get(APP_GROUPS).is_none() {
            let group = Plist::from(format!("group.{}", self.id));
            values.insert(APP_GROUPS.into(), vec![group].into());
            plists::write(&own, &values)?;
        }
        Ok(())
    }

    fn announce(&self) {
        let (name, capital) = (&self.name, &self.capital);
        ui::info(format!(
            "🚀 Your widget is now ready to develop: App_Resources/iOS/extensions/{name}.\n"
        ));
        let mut steps = vec![
            "Followup steps:".to_string(),
            "- Check\t\tApp_Resources/iOS/build.xcconfig uses IPHONEOS_DEPLOYMENT_TARGET = 17 or higher.".into(),
            "- Update\tApp_Resources/iOS/extensions/provisioning.json with your profile id.".into(),
        ];
        if self.live_activity {
            steps.push(format!("- Customize\tApp_Resources/iOS/extensions/{name}/{capital}LiveActivity.swift for your display."));
            steps.push(format!("- Customize\t{SHARED}/Sources/SharedWidget/{capital}Model.swift for your data."));
        }
        ui::info(steps.join("\n"));
    }

    fn write_app_side(&self, project: &Project, resources: &Path) -> Result<()> {
        let (import, activity) = match self.live_activity {
            true => ("import SharedWidget", include_str!("../../assets/widget/activity.swift")),
            false => ("", ""),
        };
        let utilities = include_str!("../../assets/widget/AppleWidgetUtils.swift")
            .replace("{{import}}", import)
            .replace("{{activity}}", activity);
        fsx::write(&resources.join("src/AppleWidgetUtils.swift"), self.fill(&utilities))?;

        let types = include_str!("../../assets/widget/references.d.ts");
        let references = project.dir.join("references.d.ts");
        let existing = fsx::read_text(&references).unwrap_or_else(|_| {
            ["android/index.d.ts", "ios/complete.d.ts"]
                .map(|file| {
                    format!("/// <reference path=\"./node_modules/@nativescript/types-{file}\" />")
                })
                .join("\n")
        });
        if existing.contains("AppleWidgetUtils") {
            return Ok(());
        }
        fsx::write(&references, format!("{existing}\n{types}"))
    }

    fn generate(&self, ctx: &Ctx, project: &Project) -> Result<()> {
        let resources = project.resources_dir().join("iOS");
        if self.live_activity {
            self.share(ctx, project)?;
        }
        self.write_extension(&resources)?;
        self.write_app_side(project, &resources)
    }
}

pub fn ios(ctx: &Ctx) -> Result<()> {
    let project = ctx.project()?;
    let name = ui::prompt_or(
        "What name would you like for this widget? (Default is 'widget')",
        "widget",
    )?;
    let kinds = [
        "Live Activity - This will create a Live Activity that will display on the iOS Lock Screen.",
        "Live Activity with Home Screen Widget - This will create a Live Activity that will display on the iOS Lock Screen with ability to also display a Home Screen Widget.",
        "Home Screen Widget - This will create just a Home Screen Widget.",
    ];
    let kind =
        ui::select_from("What type of widget would you like?", &kinds.map(String::from), 1)?;
    Widget::new(name.trim(), &project.id("ios"), kind != 2, kind != 0).generate(ctx, &project)
}
