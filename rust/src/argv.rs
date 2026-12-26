use std::collections::{BTreeMap, HashMap};

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OptionType {
    String,
    Boolean,
    Number,
    Object,
    Array,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OptionDecl {
    #[serde(rename = "type")]
    pub kind: OptionType,
    #[serde(default)]
    pub default: Option<Value>,
    #[serde(default)]
    pub alias: Option<String>,
}

pub type OptionTable = BTreeMap<String, OptionDecl>;

#[derive(Debug, Clone, Default)]
pub struct Argv {
    pub positionals: Vec<String>,
    values: HashMap<String, Value>,
    explicit: Vec<String>,
    pub warnings: Vec<String>,
}

pub fn kebab(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

pub fn camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for c in name.chars() {
        if c == '-' && !out.is_empty() {
            upper = true;
        } else if upper {
            out.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn resolve<'a>(table: &'a OptionTable, spelled: &str) -> Option<(&'a String, &'a OptionDecl)> {
    table
        .get_key_value(spelled)
        .or_else(|| table.get_key_value(&camel(spelled)))
        .or_else(|| {
            table
                .iter()
                .find(|(name, _)| kebab(name) == kebab(spelled))
        })
}

/// The type of the option an argument spells, as `--name` or `-n`.
pub fn kind_of(table: &OptionTable, arg: &str) -> Option<OptionType> {
    match arg.strip_prefix("--") {
        Some(name) => resolve(table, name).map(|(_, decl)| decl.kind),
        None => {
            let short = arg.chars().last()?;
            short_aliases(table).get(&short).map(|name| table[name].kind)
        }
    }
}

/// yargs lets two options share a short alias; `--config` keeps `-c`.
fn short_aliases(table: &OptionTable) -> HashMap<char, String> {
    let mut shorts = HashMap::new();
    for (name, decl) in table {
        let mut chars = decl.alias.as_deref().unwrap_or("").chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && (!shorts.contains_key(&c) || name == "config")
        {
            shorts.insert(c, name.clone());
        }
    }
    shorts
}

fn literal(raw: &str) -> Value {
    match raw {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    let numeric = raw.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.')
        && !(raw.len() > 1 && raw.starts_with('0') && !raw.starts_with("0."));
    if numeric {
        if let Ok(n) = raw.parse::<i64>() {
            return n.into();
        }
        if let Some(n) = raw.parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
            return Value::Number(n);
        }
    }
    Value::String(raw.into())
}

fn insert_path(target: &mut Value, path: &[&str], value: Value) {
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let map = target.as_object_mut().unwrap();
    let key = path[0].to_string();
    if path.len() == 1 {
        map.insert(key, value);
    } else {
        insert_path(map.entry(key).or_insert(Value::Null), &path[1..], value);
    }
}

struct Normalized {
    args: Vec<String>,
    dotted: Vec<(String, Vec<String>, Value)>,
    unknown: Vec<String>,
}

/// Rewrites the yargs-only spellings (`--no-x`, `--env.a.b=c`, `--flag false`)
/// into ones clap accepts, and lifts out options no command declares.
fn normalize(args: &[String], table: &OptionTable) -> Normalized {
    let mut out = Normalized {
        args: vec![],
        dotted: vec![],
        unknown: vec![],
    };
    let mut iter = args.iter().peekable();
    let is_value = |arg: &str| !arg.starts_with('-') || arg.parse::<f64>().is_ok();

    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.args.push(arg.clone());
            out.args.extend(iter.by_ref().cloned());
            break;
        }

        let Some(body) = arg.strip_prefix("--") else {
            let short = arg.strip_prefix('-').and_then(|s| s.chars().next());
            if let Some(c) = short.filter(|c| !c.is_ascii_digit() && *c != '.')
                && !short_aliases(table).contains_key(&c)
            {
                out.unknown.push(c.to_string());
                if arg.len() == 2 {
                    iter.next_if(|n| is_value(n));
                }
                continue;
            }
            out.args.push(arg.clone());
            if let Some(c) = arg.strip_prefix('-').and_then(|s| s.chars().last()) {
                let boolean = short_aliases(table)
                    .get(&c)
                    .is_some_and(|name| table[name].kind == OptionType::Boolean);
                if boolean
                    && let Some(next) = iter.next_if(|n| *n == "true" || *n == "false")
                {
                    out.args.pop();
                    out.args.push(format!("{arg}={next}"));
                }
            }
            continue;
        };

        let (name, inline) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (body, None),
        };

        if name.contains('.') {
            let mut parts = name.split('.');
            let root = parts.next().unwrap().to_string();
            let path: Vec<String> = parts.map(Into::into).collect();
            let value = match inline {
                Some(value) => literal(&value),
                None => iter
                    .next_if(|n| is_value(n))
                    .map_or(Value::Bool(true), |v| literal(v)),
            };
            if resolve(table, &root).is_none() {
                out.unknown.push(root.clone());
            }
            out.dotted.push((root, path, value));
            continue;
        }

        if let Some((canonical, decl)) = resolve(table, name) {
            let long = kebab(canonical);
            if decl.kind == OptionType::Boolean {
                let value =
                    inline.or_else(|| iter.next_if(|n| *n == "true" || *n == "false").cloned());
                out.args
                    .push(format!("--{long}={}", value.as_deref().unwrap_or("true")));
            } else if let Some(value) = inline {
                out.args.push(format!("--{long}={value}"));
            } else {
                out.args.push(format!("--{long}"));
            }
            continue;
        }

        if let Some(negated) = name.strip_prefix("no-")
            && let Some((canonical, _)) = resolve(table, negated)
        {
            out.args.push(format!("--{}=false", kebab(canonical)));
            continue;
        }

        out.unknown.push(name.to_string());
        if inline.is_none() && !name.starts_with("no-") {
            iter.next_if(|n| is_value(n));
        }
    }

    out
}

const POSITIONALS: &str = "_";

/// The options that appear in normalized arguments.
fn used<'a>(args: &[String], table: &'a OptionTable) -> Vec<(&'a String, &'a OptionDecl, Option<char>)> {
    let shorts: HashMap<String, char> = match args.iter().any(|a| a.starts_with('-')) {
        true => short_aliases(table).into_iter().map(|(c, name)| (name, c)).collect(),
        false => return vec![],
    };
    let long = |name: &str| {
        let name = kebab(name);
        let spelled = |arg: &String| {
            arg.strip_prefix("--").is_some_and(|a| a.split('=').next() == Some(&name))
        };
        args.iter().any(spelled)
    };
    let short = |c: char| args.iter().any(|a| !a.starts_with("--") && a.starts_with('-') && a.contains(c));
    table
        .iter()
        .map(|(name, decl)| (name, decl, shorts.get(name).copied()))
        .filter(|(name, _, c)| long(name) || c.is_some_and(short))
        .collect()
}

fn build_command(options: &[(&String, &OptionDecl, Option<char>)]) -> Command {
    let mut command = Command::new("ns")
        .no_binary_name(true)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .arg(
            Arg::new(POSITIONALS)
                .action(ArgAction::Append)
                .num_args(0..)
                .allow_negative_numbers(true),
        );

    for (name, decl, short) in options {
        let mut arg = Arg::new((*name).clone())
            .long(kebab(name))
            .action(ArgAction::Append);
        if let Some(short) = short {
            arg = arg.short(*short);
        }
        arg = match decl.kind {
            OptionType::Boolean => arg
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("true"),
            OptionType::Array => arg.num_args(0..),
            _ => arg.num_args(0..=1).default_missing_value(""),
        };
        command = command.arg(arg);
    }
    command
}

pub fn parse(args: &[String], table: &OptionTable) -> Result<Argv, clap::Error> {
    let normalized = normalize(args, table);
    let options = used(&normalized.args, table);
    let mut argv = Argv::default();
    let mut matches = ArgMatches::default();
    if normalized.args.iter().any(|a| a.starts_with('-')) {
        matches = build_command(&options).try_get_matches_from(&normalized.args)?;
        argv.positionals = matches
            .get_many::<String>(POSITIONALS)
            .map(|v| v.cloned().collect())
            .unwrap_or_default();
    } else {
        argv.positionals = normalized.args.clone();
    }

    for (name, decl) in table {
        if let Some(default) = &decl.default {
            argv.values.insert(name.clone(), default.clone());
        }
    }

    for name in &normalized.unknown {
        argv.warnings
            .push(format!("The option '{name}' is not supported."));
    }

    let mut seen: Vec<(usize, &String)> = options
        .iter()
        .filter_map(|(name, ..)| Some((matches.indices_of(name)?.next()?, *name)))
        .collect();
    seen.sort();

    for (_, name) in seen {
        let kind = table[name].kind;
        let raw: Vec<String> = matches
            .get_many::<String>(name)
            .map(|v| v.cloned().collect())
            .unwrap_or_default();
        let occurrences = matches.get_occurrences::<String>(name).map_or(0, |o| o.len());

        if kind == OptionType::Array {
            if raw.iter().all(String::is_empty) {
                argv.warnings.push(format!(
                    "The option '{}' requires one or more values, separated by a space.",
                    kebab(name)
                ));
            }
            argv.values.insert(name.clone(), raw.into());
        } else {
            let last = raw.last().cloned().unwrap_or_default();
            if occurrences > 1 && kind != OptionType::Boolean {
                argv.warnings.push(format!(
                    "The '{}' option requires a single value.",
                    kebab(name)
                ));
            } else if kind == OptionType::String && last.trim().is_empty() {
                argv.warnings.push(format!(
                    "The option '{}' requires non-empty value.",
                    kebab(name)
                ));
            }
            let value = match kind {
                OptionType::Boolean => Value::Bool(last == "true"),
                OptionType::Number | OptionType::Object => literal(&last),
                _ => Value::String(last),
            };
            argv.values.insert(name.clone(), value);
        }
        argv.explicit.push(name.clone());
    }

    for (root, path, value) in normalized.dotted {
        let key = resolve(table, &root).map_or(root, |(name, _)| name.clone());
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        insert_path(argv.values.entry(key).or_insert(Value::Null), &path, value);
    }

    Ok(argv)
}

impl Argv {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    pub fn string(&self, name: &str) -> Option<&str> {
        self.get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    pub fn flag(&self, name: &str) -> bool {
        self.get(name).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn is_explicit(&self, name: &str) -> bool {
        self.explicit.iter().any(|n| n == name)
    }

    pub fn to_json(&self) -> Value {
        self.values
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Map<_, _>>()
            .into()
    }

    pub fn explicit(&self) -> &[String] {
        &self.explicit
    }

    pub fn set(&mut self, name: &str, value: Value) {
        self.values.insert(name.into(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;

    fn parsed(line: &str) -> Argv {
        let args: Vec<String> = line.split_whitespace().map(Into::into).collect();
        parse(&args, &Registry::load().globals).unwrap()
    }

    #[test]
    fn accepts_both_spellings_anywhere() {
        for line in [
            "run ios --key-store-path a.p12 --release",
            "--keyStorePath=a.p12 run -r ios",
        ] {
            let argv = parsed(line);
            assert_eq!(argv.positionals, ["run", "ios"]);
            assert_eq!(argv.string("keyStorePath"), Some("a.p12"));
            assert!(argv.flag("release"));
            assert!(argv.warnings.is_empty());
        }
    }

    #[test]
    fn boolean_flags_do_not_swallow_positionals() {
        let argv = parsed("--json devices ios --release false");
        assert_eq!(argv.positionals, ["devices", "ios"]);
        assert!(argv.flag("json"));
        assert!(!argv.flag("release"));
    }

    #[test]
    fn negation_and_defaults() {
        assert!(parsed("run").flag("hmr"));
        assert!(!parsed("run --no-hmr").flag("hmr"));
    }

    #[test]
    fn dotted_options_nest() {
        let argv = parsed("build ios --env.production --env.appPath=src --env.a.b 3");
        assert_eq!(
            argv.get("env").unwrap(),
            &serde_json::json!({"production": true, "appPath": "src", "a": {"b": 3}})
        );
        assert_eq!(argv.positionals, ["build", "ios"]);
    }

    #[test]
    fn unknown_options_warn_and_consume_their_value() {
        let argv = parsed("config --bogus x list --no-foo");
        assert_eq!(argv.positionals, ["config", "list"]);
        assert_eq!(
            argv.warnings,
            [
                "The option 'bogus' is not supported.",
                "The option 'no-foo' is not supported."
            ]
        );
    }

    #[test]
    fn unknown_short_options_only_warn() {
        let argv = parsed("config -z on get -zz -1");
        assert_eq!(argv.positionals, ["config", "get", "-1"]);
        assert_eq!(argv.warnings.len(), 2);
    }

    #[test]
    fn missing_string_value_warns() {
        assert_eq!(
            parsed("config --path").warnings,
            ["The option 'path' requires non-empty value."]
        );
    }

    #[test]
    fn every_command_table_builds() {
        let registry = Registry::load();
        for command in &registry.commands {
            let table = registry.options_for(command);
            let every: Vec<String> = table
                .iter()
                .flat_map(|(name, decl)| {
                    let short = decl.alias.as_ref().map(|alias| format!("-{alias}"));
                    [Some(format!("--{}", kebab(name))), short]
                })
                .flatten()
                .collect();
            let options = used(&every, &table);
            assert_eq!(options.len(), table.len());
            build_command(&options).debug_assert();
        }
    }
}
