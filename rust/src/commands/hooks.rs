use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};

use crate::ctx::Ctx;
use crate::errors::{fail, fail_with_help};
use crate::fsx;
use crate::plugins::{self, Dependency};
use crate::ui;

const LOCK: &str = "nativescript-lock.json";

struct Hook<'a> {
    kind: &'a str,
    script: &'a str,
    json: &'a Value,
}

fn hooks(plugin: &Dependency) -> Vec<Hook<'_>> {
    plugin.nativescript["hooks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|json| {
            Some(Hook {
                kind: json["type"].as_str()?,
                script: json["script"].as_str()?,
                json,
            })
        })
        .collect()
}

pub fn valid_argument(ctx: &Ctx) -> Result<bool> {
    match ctx.arg(0) {
        Some(other) if other != "list" => Err(fail_with_help(format!(
            "Invalid argument {other}. Supported argument is \"list\"."
        ))),
        _ => Ok(true),
    }
}

fn with_hooks(ctx: &Ctx) -> Result<Option<Vec<Dependency>>> {
    let mut found = plugins::installed(ctx, &ctx.project()?)?;
    if found.is_empty() {
        return Ok(None);
    }
    found.retain(|p| !hooks(p).is_empty());
    Ok(Some(found))
}

pub fn list(ctx: &Ctx) -> Result<()> {
    let Some(plugins) = with_hooks(ctx)? else {
        return Ok(());
    };
    let rows: Vec<Vec<String>> = plugins
        .iter()
        .flat_map(|p| {
            hooks(p)
                .into_iter()
                .map(|h| vec![p.name.clone(), h.kind.into(), h.script.into()])
        })
        .collect();
    ui::info("Hooks:");
    ui::info(ui::table(&["Plugin", "HookName", "HookPath"], &rows));
    Ok(())
}

fn install_one(hooks_dir: &Path, plugin: &Dependency, hook: &Hook) -> Result<()> {
    let dir = hooks_dir.join(hook.kind);
    fsx::ensure_dir(&dir)?;
    if fsx::list(&dir).iter().any(|entry| entry.contains(&plugin.name)) {
        ui::info(format!(
            "Hook already installed: {} at location: {}",
            plugin.name,
            dir.display()
        ));
        return Ok(());
    }
    let extension = Path::new(hook.script)
        .extension()
        .map_or("mjs".into(), |e| e.to_string_lossy());
    let name = hook.json["name"].as_str().unwrap_or(&plugin.name);
    let file = format!("{}.{extension}", name.replace('@', "").replace('/', "-"));
    let module = format!("{}/{}", plugin.name, hook.script);
    let trampoline = match extension.as_ref() {
        "mjs" => format!("import hooks from \"{module}\";\nexport default hooks;"),
        "js" | "cjs" => {
            let injected = !matches!(hook.json["inject"], Value::Null | Value::Bool(false));
            let export = if injected { "module.exports = " } else { "" };
            format!("{export}require(\"{module}\");")
        }
        _ => String::new(),
    };
    fsx::write(&dir.join(file), format!("{trampoline}\n"))
}

pub fn install(ctx: &Ctx) -> Result<()> {
    if ctx.arg(0) == Some("list") {
        return list(ctx);
    }
    let Some(plugins) = with_hooks(ctx)? else {
        return Ok(());
    };
    let dir = ctx.project()?.dir;
    if dir.join(LOCK).exists() {
        verify_lock(&plugins, &dir.join(LOCK))?;
    }
    let hooks_dir = dir.join("hooks");
    if plugins.is_empty() {
        fsx::ensure_dir(&hooks_dir)?;
    }
    for plugin in &plugins {
        for hook in hooks(plugin) {
            install_one(&hooks_dir, plugin, &hook)?;
        }
    }
    Ok(())
}

pub fn lock(ctx: &Ctx) -> Result<()> {
    let Some(plugins) = with_hooks(ctx)? else {
        ui::info("No plugins with hooks found.");
        return Ok(());
    };
    let locked: Vec<Value> = plugins
        .iter()
        .map(|plugin| {
            let hashes: Vec<Value> = hooks(plugin)
                .into_iter()
                .filter_map(|hook| match fsx::file_sha256(&plugin.dir.join(hook.script)) {
                    Ok(hash) => Some(json!({"type": hook.kind, "hash": hash})),
                    Err(_) => {
                        ui::warn(format!(
                            "Warning: Failed to read script '{}' for plugin '{}'. Skipping this hook.",
                            hook.script, plugin.name
                        ));
                        None
                    }
                })
                .collect();
            json!({"name": plugin.name, "hooks": hashes})
        })
        .collect();
    let path = ctx.project()?.dir.join(LOCK);
    fsx::write(&path, fsx::to_json(&locked.into(), "  "))
        .map_err(|error| fail(format!("❌ Failed to write {LOCK}: {error}")))?;
    ui::info(format!("✅ {LOCK} written to: {}", path.display()));
    Ok(())
}

fn verify_lock(plugins: &[Dependency], path: &Path) -> Result<()> {
    let locked = fsx::try_json(path).filter(Value::is_array).ok_or_else(|| {
        fail(format!("❌ Failed to read or parse {LOCK} at {}", path.display()))
    })?;
    let entry = |list: &Value, key: &str, value: &str| {
        list.as_array()
            .and_then(|items| items.iter().rfind(|item| item[key] == value).cloned())
    };
    let mut problems = vec![];
    for plugin in plugins {
        let name = &plugin.name;
        let Some(known) = entry(&locked, "name", name) else {
            problems.push(format!("❌ Plugin '{name}' not found in {LOCK}"));
            continue;
        };
        for Hook { kind, script, .. } in hooks(plugin) {
            let Some(expected) = entry(&known["hooks"], "type", kind) else {
                problems.push(format!("❌ Missing hook '{kind}' for plugin '{name}' in {LOCK}"));
                continue;
            };
            match fsx::file_sha256(&plugin.dir.join(script)) {
                Err(_) => problems.push(format!(
                    "❌ Cannot read script file '{script}' for hook '{kind}' in plugin '{name}'"
                )),
                Ok(actual) if expected["hash"] != actual => problems.extend([
                    format!("❌ Hash mismatch for '{script}' ({kind} in {name}):"),
                    format!("   Expected: {}", expected["hash"].as_str().unwrap_or_default()),
                    format!("   Actual:   {actual}"),
                ]),
                Ok(_) => {}
            }
        }
    }
    if problems.is_empty() {
        ui::info("✅ All hooks verified successfully. No issues found.");
        return Ok(());
    }
    problems.iter().for_each(ui::error);
    Err(fail("❌ One or more hooks failed verification."))
}

pub fn verify(ctx: &Ctx) -> Result<()> {
    match with_hooks(ctx)? {
        Some(plugins) => verify_lock(&plugins, &ctx.project()?.dir.join(LOCK)),
        None => {
            ui::info("No plugins with hooks found.");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(dir: &Path, script: &str, inject: bool) -> Dependency {
        fsx::write(&dir.join(script), "code").unwrap();
        Dependency {
            name: "@scope/plugin".into(),
            dir: dir.into(),
            version: "1.0.0".into(),
            depth: 0,
            dependencies: vec![],
            nativescript: json!({"hooks": [{"type": "before-prepare", "script": script, "inject": inject}]}),
        }
    }

    #[test]
    fn hooks_are_installed_as_trampolines() {
        let dir = tempfile::tempdir().unwrap();
        let hooks_dir = dir.path().join("hooks");
        for (script, inject, expected) in [
            ("a.js", true, "module.exports = require(\"@scope/plugin/a.js\");\n"),
            ("b.cjs", false, "require(\"@scope/plugin/b.cjs\");\n"),
            ("c.mjs", true, "import hooks from \"@scope/plugin/c.mjs\";\nexport default hooks;\n"),
        ] {
            let plugin = plugin(dir.path(), script, inject);
            install_one(&hooks_dir, &plugin, &hooks(&plugin)[0]).unwrap();
            let extension = script.rsplit('.').next().unwrap();
            let file = hooks_dir.join(format!("before-prepare/scope-plugin.{extension}"));
            assert_eq!(std::fs::read_to_string(file).unwrap(), expected);
        }
    }

    #[test]
    fn a_changed_script_fails_verification() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = plugin(dir.path(), "a.js", true);
        let lock = dir.path().join(LOCK);
        let hash = fsx::sha256("code");
        let content = json!([{"name": "@scope/plugin", "hooks": [{"type": "before-prepare", "hash": hash}]}]);
        fsx::write_json(&lock, &content).unwrap();
        let plugins = [plugin];
        assert!(verify_lock(&plugins, &lock).is_ok());
        fsx::write(&dir.path().join("a.js"), "changed").unwrap();
        assert!(verify_lock(&plugins, &lock).is_err());
    }
}
