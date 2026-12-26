mod table;

use std::path::PathBuf;

use crate::argv::{OptionDecl, OptionTable, OptionType};

enum Fallback {
    None,
    Flag(bool),
    Text(&'static str),
}

/// An option: its name, type, default and short alias.
struct Row(&'static str, OptionType, Fallback, &'static str);

struct Entry {
    name: &'static str,
    parent: bool,
    allow_unknown_options: bool,
    options: &'static [Row],
}

fn declared(rows: &'static [Row]) -> impl Iterator<Item = (String, OptionDecl)> {
    rows.iter().map(|Row(name, kind, fallback, alias)| {
        let decl = OptionDecl {
            kind: *kind,
            default: match fallback {
                Fallback::None => None,
                Fallback::Flag(value) => Some((*value).into()),
                Fallback::Text(value) => Some((*value).into()),
            },
            alias: (!alias.is_empty()).then(|| alias.to_string()),
        };
        (name.to_string(), decl)
    })
}

pub struct CommandSpec {
    pub name: String,
    pub parent: bool,
    pub allow_unknown_options: bool,
    options: &'static [Row],
    /// The installed extension that adds it.
    pub extension: Option<String>,
}

pub struct Registry {
    pub version: &'static str,
    pub globals: OptionTable,
    pub commands: Vec<CommandSpec>,
    /// Folders with the help pages of extensions.
    pub docs: Vec<PathBuf>,
}

#[derive(Debug, PartialEq)]
pub enum Route {
    Command { name: String, args: Vec<String> },
    Group { name: String },
    Unknown { name: String },
}

impl CommandSpec {
    pub fn own_options(&self) -> OptionTable {
        declared(self.options).collect()
    }
}

impl Registry {
    pub fn load() -> Self {
        let commands = table::COMMANDS.iter().map(|entry| CommandSpec {
            name: entry.name.into(),
            parent: entry.parent,
            allow_unknown_options: entry.allow_unknown_options,
            options: entry.options,
            extension: None,
        });
        Self {
            version: table::VERSION,
            globals: declared(table::GLOBALS).collect(),
            commands: commands.collect(),
            docs: vec![],
        }
    }

    pub fn find(&self, name: &str) -> Option<&CommandSpec> {
        self.commands.iter().find(|c| c.name == name)
    }

    /// Adds a command of an extension, or tells why it can't be.
    pub fn add(&mut self, name: &str, extension: &str) -> Result<(), String> {
        let lower = name.to_lowercase();
        if name != lower {
            return Err(format!(
                "command names are matched in lower case, so '{name}' can never be dispatched; declare it as '{lower}'"
            ));
        }
        if let Some(known) = self.find(name) {
            return match &known.extension {
                _ if known.parent => Err("it is already in use as the parent of its subcommands".into()),
                Some(owner) if owner == extension => Ok(()),
                Some(owner) => Err(format!("it is already registered by {owner}")),
                None => Err("it is already provided by the CLI".into()),
            };
        }
        let spec = |name: &str, parent| CommandSpec {
            name: name.into(),
            parent,
            allow_unknown_options: true,
            options: &[],
            extension: Some(extension.into()),
        };
        if let Some((parent, _)) = name.split_once('|') {
            match self.find(parent) {
                Some(known) if !known.parent => {
                    return Err(format!(
                        "'{parent}' is already registered as a command of its own, so the subcommand could never be reached"
                    ));
                }
                Some(_) => {}
                None => self.commands.push(spec(parent, true)),
            }
        }
        self.commands.push(spec(name, false));
        Ok(())
    }

    pub fn options_for(&self, command: &CommandSpec) -> OptionTable {
        let mut table = self.globals.clone();
        table.extend(declared(command.options));
        table
    }

    fn subcommands<'a>(&'a self, parent: &'a str) -> impl Iterator<Item = &'a str> {
        self.commands.iter().filter_map(move |c| {
            c.name
                .strip_prefix(parent)
                .and_then(|rest| rest.strip_prefix('|'))
        })
    }

    pub fn route(&self, name: &str, args: &[String]) -> Route {
        let Some(command) = self.find(name) else {
            return Route::Unknown { name: name.into() };
        };
        if !command.parent {
            return Route::Command {
                name: name.into(),
                args: args.to_vec(),
            };
        }

        let mut path = String::new();
        let mut matched = None;
        for (i, arg) in args.iter().enumerate() {
            if !path.is_empty() {
                path.push('|');
            }
            path.push_str(&arg.to_lowercase());
            if let Some(sub) = self
                .subcommands(name)
                .find(|s| *s == path || s.strip_prefix('*') == Some(&path))
            {
                matched = Some((sub, args[i + 1..].to_vec()));
            }
        }

        let fallback = || {
            self.subcommands(name)
                .find(|s| s.starts_with('*'))
                .map(|s| (s, args.to_vec()))
        };

        match matched.or_else(fallback) {
            Some((sub, args)) => Route::Command {
                name: format!("{name}|{sub}"),
                args,
            },
            None => Route::Group { name: name.into() },
        }
    }

    pub fn similar(&self, typed: &str) -> Vec<String> {
        let mut rated: Vec<(f64, &str)> = self
            .commands
            .iter()
            .map(|c| c.name.as_str())
            .filter(|n| !n.contains('|') && !n.starts_with("dev-"))
            .filter_map(|name| {
                if typed.len() > 3 && name.contains(typed) {
                    return Some((1.0, name));
                }
                let score = similarity(typed, name);
                (score >= 0.65).then_some((score, name))
            })
            .collect();
        rated.sort_by(|a, b| b.0.total_cmp(&a.0));
        rated.into_iter().take(5).map(|(_, n)| n.into()).collect()
    }
}

/// Jaro-Winkler as the JavaScript CLI computes it: letters in the same position always
/// match, and transpositions are counted along a single index.
fn similarity(a: &str, b: &str) -> f64 {
    let folded = |s: &str| s.to_lowercase().chars().collect::<Vec<char>>();
    let (x, y) = (folded(a), folded(b));
    if x.is_empty() || y.is_empty() {
        return 0.0;
    }
    let window = (x.len().max(y.len()) / 2).saturating_sub(1);
    let (mut in_x, mut in_y) = (vec![false; x.len()], vec![false; y.len()]);
    let mut matches = 0.0;
    for i in 0..x.len() {
        if y.get(i) == Some(&x[i]) {
            (in_x[i], in_y[i]) = (true, true);
            matches += 1.0;
            continue;
        }
        for k in i.saturating_sub(window)..=(i + window).min(y.len() - 1) {
            if x[i] == y[k] {
                if !in_x[i] && !in_y[k] {
                    matches += 1.0;
                }
                (in_x[i], in_y[k]) = (true, true);
                break;
            }
        }
    }
    if matches == 0.0 {
        return 0.0;
    }
    let (mut swapped, mut k) = (0.0, 0);
    for letter in &x {
        if !in_x.get(k).is_some_and(|m| *m) {
            continue;
        }
        while in_y.get(k) == Some(&false) {
            k += 1;
        }
        if y.get(k).is_some_and(|other| other != letter) {
            swapped += 0.5;
        }
        k += 1;
    }
    let share = |len: usize| matches / len as f64;
    let jaro = (share(x.len()) + share(y.len()) + (matches - swapped) / matches) / 3.0;
    let prefix = a.chars().zip(b.chars()).take(4).take_while(|(a, b)| a == b).count();
    jaro + prefix as f64 * 0.1 * (1.0 - jaro)
}

pub fn display_name(name: &str) -> String {
    match name.find("|*") {
        Some(i) => name[..i].replace('|', " "),
        None => name.replace('|', " "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(line: &str) -> Route {
        let words: Vec<String> = line.split(' ').map(Into::into).collect();
        Registry::load().route(&words[0], &words[1..])
    }

    fn command(name: &str, args: &[&str]) -> Route {
        Route::Command {
            name: name.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn routes_subcommands_and_defaults() {
        assert_eq!(route("config get id"), command("config|get", &["id"]));
        assert_eq!(route("config"), command("config|*list", &[]));
        assert_eq!(route("config list"), command("config|*list", &[]));
        assert_eq!(route("config extra"), command("config|*list", &["extra"]));
        assert_eq!(
            route("resources generate icons a.png"),
            command("resources|generate|icons", &["a.png"])
        );
        assert_eq!(
            route("native add swift Foo"),
            command("native|add|swift", &["Foo"])
        );
    }

    #[test]
    fn groups_without_a_default_are_not_commands() {
        assert_eq!(route("native"), Route::Group { name: "native".into() });
        assert_eq!(route("nope"), Route::Unknown { name: "nope".into() });
    }

    #[test]
    fn extensions_add_commands_that_are_free() {
        let mut registry = Registry::load();
        let words = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        registry.add("compile|ios", "a").unwrap();
        registry.add("build|cloud", "a").unwrap();
        assert_eq!(registry.route("compile", &words("ios x")), command("compile|ios", &["x"]));
        assert_eq!(registry.route("build", &words("cloud")), command("build|cloud", &[]));
        assert_eq!(registry.route("compile", &[]), Route::Group { name: "compile".into() });
        assert!(registry.add("compile|ios", "a").is_ok());
        assert!(registry.add("compile|ios", "b").unwrap_err().contains("registered by a"));
        assert!(registry.add("build|ios", "b").unwrap_err().contains("by the CLI"));
        assert!(registry.add("prepare|cloud", "b").unwrap_err().contains("never be reached"));
        assert!(registry.add("Compile|x", "b").unwrap_err().contains("lower case"));
    }

    #[test]
    fn suggests_near_misses() {
        assert_eq!(Registry::load().similar("platfrom")[0], "platform");
        assert!(Registry::load().similar("bogus").is_empty());
        assert!(Registry::load().similar("helo-world").contains(&"apple-login".into()));
    }
}
