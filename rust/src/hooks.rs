use std::path::{Path, PathBuf};

use anyhow::Result;
use oxc::allocator::Allocator;
use oxc::ast::ast::{AssignmentOperator, AssignmentTarget, Expression, Statement};
use oxc::parser::Parser;
use oxc::span::SourceType;
use regex::Regex;
use serde_json::{Value, json};

use crate::config::{self, Js};
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::proc::run;
use crate::ui;

#[derive(Debug, Default)]
pub struct Outcome {
    pub args: Value,
    pub result: Option<Value>,
    pub skipped: bool,
}

fn files_named(dir: &Path, name: Option<&str>) -> Vec<PathBuf> {
    fsx::list(dir)
        .into_iter()
        .map(|file| dir.join(file))
        .filter(|path| path.is_file())
        .filter(|path| {
            name.is_none_or(|name| {
                path.file_stem()
                    .is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case(name))
            })
        })
        .collect()
}

fn find(project_dir: &Path, config: Option<&Js>, name: &str) -> Vec<PathBuf> {
    let dir = project_dir.join("hooks");
    let mut hooks = files_named(&dir, Some(name));
    hooks.extend(files_named(&dir.join(name), None));
    if let Some(Js::Array(custom)) = config.and_then(|c| c.at("hooks")) {
        hooks.extend(
            custom
                .iter()
                .filter(|hook| hook.str_at("type") == Some(name))
                .filter_map(|hook| hook.str_at("script"))
                .map(|script| project_dir.join(script))
                .filter(|path| path.is_file()),
        );
    }
    hooks
}

fn exports_an_entry_point(source: &str) -> bool {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::unambiguous()).parse();
    parsed.program.body.iter().any(|statement| {
        let Statement::ExpressionStatement(statement) = statement else {
            return false;
        };
        let Expression::AssignmentExpression(assignment) = &statement.expression else {
            return false;
        };
        let AssignmentTarget::StaticMemberExpression(member) = &assignment.left else {
            return false;
        };
        let Expression::Identifier(object) = &member.object else {
            return false;
        };
        assignment.operator == AssignmentOperator::Assign
            && matches!(
                (object.name.as_str(), member.property.name.as_str()),
                ("module", "exports") | ("exports", "default")
            )
    })
}

fn interpreter(source: &str) -> Option<String> {
    let shebang = Regex::new(r"^#!(?:/usr/bin/env )?([^\r\n]+)").unwrap();
    let shell = Regex::new(r"bin/((?:ba)?sh)$").unwrap();
    let program = shebang.captures(source)?[1].to_string();
    Some(match shell.captures(&program) {
        Some(c) => c[1].to_string(),
        None => program,
    })
}

struct Call<'a> {
    ctx: &'a Ctx,
    project_dir: &'a Path,
    name: &'a str,
    original: Option<&'a Value>,
    middlewares: bool,
}

impl Call<'_> {
    fn in_node(&self, hook: &Path, args: &Value) -> Result<Outcome> {
        let dir = tempfile::tempdir()?;
        let (request, result) = (dir.path().join("request"), dir.path().join("result"));
        let project = self.ctx.project_at(self.project_dir).ok();
        fsx::write(
            &request,
            json!({
                "hook": hook,
                "hookName": self.name,
                "hookArgs": args,
                "projectDir": self.project_dir,
                "projectData": project.map(|p| p.to_json()),
                "consumesMiddlewares": self.middlewares,
                "original": self.original,
                "options": self.ctx.options.to_json(),
                "version": self.ctx.version(),
                "colors": ui::colors(),
                "logLevel": ui::level_name(),
                "packageManager": self.ctx.packages().name(),
            })
            .to_string(),
        )?;
        let status = run("node")
            .args(["--no-warnings", "--input-type=module", "-e"])
            .arg(concat!(include_str!("../assets/node/services.mjs"), include_str!("../assets/node/hook.mjs")))
            .arg(&request)
            .arg(&result)
            .cwd(self.project_dir)
            .status()?;
        let Some(outcome) = fsx::try_json(&result) else {
            return Err(fail(format!(
                "Failed to execute hook: {}. Node.js exited with code {status}.",
                hook.display()
            )));
        };
        if let Some(error) = outcome["error"].as_str() {
            return Err(fail(error));
        }
        Ok(Outcome {
            args: outcome["hookArgs"].clone(),
            result: outcome.get("result").cloned(),
            skipped: outcome["skipped"] == true,
        })
    }

    fn as_program(&self, program: &str, hook: &Path) -> Result<()> {
        let mut words = program.split_whitespace();
        let status = run(words.next().unwrap_or(program))
            .args(words)
            .arg(hook)
            .cwd(self.project_dir)
            .env(
                "NS-COMMANDLINE",
                std::env::args().collect::<Vec<_>>().join(" "),
            )
            .env("NS-HOOK_FULL_PATH", hook)
            .env("NS-VERSION", self.ctx.version())
            .status()?;
        match status {
            0 => Ok(()),
            code => Err(fail(format!(
                "The hook {} failed with exit code {code}.",
                hook.display()
            ))),
        }
    }

    fn execute(&self, hook: &Path, args: &Value) -> Result<Option<Outcome>> {
        let source = String::from_utf8_lossy(&std::fs::read(hook)?).into_owned();
        if let Some(program) = interpreter(&source) {
            self.as_program(&program, hook)?;
            return Ok(None);
        }
        let extension = hook.extension().unwrap_or_default().to_string_lossy();
        match extension.to_lowercase().as_str() {
            "mjs" => self.in_node(hook, args).map(Some),
            "js" | "cjs" if exports_an_entry_point(&source) => self.in_node(hook, args).map(Some),
            "js" | "cjs" => self.as_program("node", hook).map(|()| None),
            _ => {
                let program = hook.display().to_string();
                let status = run(&program).arg(hook).cwd(self.project_dir).status()?;
                match status {
                    0 => Ok(None),
                    code => Err(fail(format!("The hook {program} failed with exit code {code}."))),
                }
            }
        }
    }
}

impl Ctx {
    fn hooks(
        &self,
        name: String,
        dir: Option<&Path>,
        args: Value,
        original: Option<&Value>,
        middlewares: bool,
    ) -> Result<Outcome> {
        let mut outcome = Outcome {
            args,
            ..Default::default()
        };
        if !self.flag("hooks") {
            return Ok(outcome);
        }
        let Some(dir) = dir.map(Into::into).or_else(|| self.project_dir()) else {
            return Ok(outcome);
        };
        let project = self.project_at(&dir).ok();
        if project.is_none() {
            config::read(&dir, self.string("config"), &self.config_env())?;
        }
        let hooks = find(&dir, project.as_ref().map(|p| &p.config), &name);
        if hooks.is_empty() {
            return Ok(outcome);
        }
        let mut original = original.cloned();
        for hook in hooks {
            ui::trace(format!("Executing {name} hook from {}", hook.display()));
            let call = Call {
                ctx: self,
                project_dir: &dir,
                name: &name,
                original: original.as_ref(),
                middlewares,
            };
            if let Some(done) = call.execute(&hook, &outcome.args)? {
                if !done.args.is_null() {
                    outcome.args = done.args;
                }
                if done.result.is_some() {
                    original = done.result.clone();
                    outcome.result = done.result;
                }
                outcome.skipped |= done.skipped;
            }
        }
        Ok(outcome)
    }

    pub fn before(&self, point: &str, dir: Option<&Path>, args: Value) -> Result<Outcome> {
        let name = point.split('|').next().unwrap_or(point);
        self.hooks(format!("before-{name}"), dir, args, None, true)
    }

    pub fn after(&self, point: &str, dir: Option<&Path>, args: Value) -> Result<()> {
        let name = point.split('|').next().unwrap_or(point);
        self.hooks(format!("after-{name}"), dir, args, None, false)
            .map(drop)
    }

    /// Runs `action` between its before and after hooks.
    pub fn hooked<T>(
        &self,
        point: &str,
        dir: &Path,
        args: Value,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.before(point, Some(dir), args.clone())?;
        let value = action()?;
        self.after(point, Some(dir), args)?;
        Ok(value)
    }

    /// Lets `before-<point>` middlewares replace a value the CLI has computed.
    pub fn filtered(&self, point: &str, dir: &Path, args: Value, value: Value) -> Result<Value> {
        let outcome = self.hooks(
            format!("before-{point}"),
            Some(dir),
            args.clone(),
            Some(&value),
            true,
        )?;
        self.after(point, Some(dir), args)?;
        Ok(outcome.result.unwrap_or(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_points_are_recognised_by_their_export() {
        assert!(exports_an_entry_point("module.exports = function ($logger) {}"));
        assert!(exports_an_entry_point("'use strict'; exports.default = () => 1"));
        assert!(!exports_an_entry_point("// module.exports = 1\nconsole.log(1)"));
        assert!(!exports_an_entry_point("module.exports.x = 1"));
    }

    #[test]
    fn shebangs_name_the_interpreter() {
        assert_eq!(interpreter("#!/bin/bash\nx").as_deref(), Some("bash"));
        assert_eq!(interpreter("#!/usr/bin/env node\n").as_deref(), Some("node"));
        assert_eq!(interpreter("console.log(1)"), None);
    }

    #[test]
    fn hooks_come_from_files_directories_and_the_config() {
        let dir = tempfile::tempdir().unwrap();
        for file in [
            "hooks/before-prepare.js",
            "hooks/after-prepare.js",
            "hooks/before-prepare/plugin.js",
            "tools/custom.js",
        ] {
            fsx::write(&dir.path().join(file), "").unwrap();
        }
        let config = Js::from_json(&json!({
            "hooks": [{"type": "before-prepare", "script": "tools/custom.js"}]
        }));
        let found: Vec<_> = find(dir.path(), Some(&config), "before-prepare")
            .iter()
            .map(|p| p.strip_prefix(dir.path()).unwrap().display().to_string())
            .collect();
        assert_eq!(
            found,
            [
                "hooks/before-prepare.js",
                "hooks/before-prepare/plugin.js",
                "tools/custom.js"
            ]
        );
    }
}
