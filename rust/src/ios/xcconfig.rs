use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::Regex;

use crate::fsx;
use crate::ui;

const INHERITED: &str = r"\$[({]inherited[)}]";
const FLAGS: &str = "OTHER_LDFLAGS";

/// Linker flags that take a value, with how they are written back.
const FLAG_KINDS: [(&str, &str); 5] = [
    ("-l", "-l"),
    ("-framework", "-framework "),
    ("-weak_framework", "-weak_framework "),
    ("@", "@"),
    ("-force_load", "-force_load "),
];

#[derive(Debug, Default)]
struct Config {
    settings: BTreeMap<String, String>,
    plain_flags: BTreeSet<String>,
    flags: [BTreeSet<String>; 5],
}

fn words(text: &str) -> Vec<String> {
    let (mut all, mut word, mut open) = (vec![], String::new(), false);
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', None | Some('"')) => {
                word.extend(chars.next());
                open = true;
            }
            (c, Some(q)) if c == q => quote = None,
            (c, Some(_)) => word.push(c),
            ('"' | '\'', None) => {
                quote = Some(c);
                open = true;
            }
            (c, None) if c.is_whitespace() => {
                if open {
                    all.push(std::mem::take(&mut word));
                }
                open = false;
            }
            (c, None) => {
                word.push(c);
                open = true;
            }
        }
    }
    if open {
        all.push(word);
    }
    all
}

impl Config {
    fn read(path: &Path) -> Self {
        let mut config = Self::default();
        let Ok(text) = std::fs::read_to_string(path) else {
            return config;
        };
        let assignment = Regex::new(r"^([^=\[]+(?:\[[^\]=]*(?:=[^\]]*)?\])*)\s*=(.*)$").unwrap();
        let inherited = Regex::new(INHERITED).unwrap();
        for line in text.lines() {
            let line = line.split("//").next().unwrap_or_default();
            if line.trim_start().starts_with("#include") {
                continue;
            }
            let Some(parts) = assignment.captures(line) else { continue };
            let (key, mut value) = (parts[1].trim().to_string(), parts[2].trim().to_string());
            if let Some(before) = config.settings.get(&key) {
                value = inherited.replace_all(&value, regex::NoExpand(before)).into_owned();
            }
            config.settings.insert(key, value);
        }
        if let Some(flags) = config.settings.remove(FLAGS) {
            config.add_flags(&flags);
        }
        config
    }

    fn add_flags(&mut self, flags: &str) {
        let mut waiting = None;
        for word in words(flags) {
            if let Some(kind) = waiting.take() {
                let set: &mut BTreeSet<String> = &mut self.flags[kind];
                set.insert(word);
            } else if let Some(kind) = FLAG_KINDS.iter().position(|(flag, _)| *flag == word) {
                waiting = Some(kind);
            } else if let Some(library) = word.strip_prefix("-l") {
                self.flags[0].insert(library.into());
            } else if let Some(file) = word.strip_prefix('@') {
                self.flags[3].insert(file.into());
            } else {
                self.plain_flags.insert(word);
            }
        }
    }

    fn flags(&self) -> String {
        let mut all: Vec<String> = self.plain_flags.iter().cloned().collect();
        for ((name, written), values) in FLAG_KINDS.iter().zip(&self.flags) {
            all.extend(values.iter().map(|value| match *name {
                "-force_load" => format!("{written}{value}"),
                _ => format!("{written}\"{value}\""),
            }));
        }
        all.join(" ")
    }

    fn print(mut self) -> String {
        let flags = self.flags();
        if !flags.is_empty() {
            self.settings.insert(FLAGS.into(), flags);
        }
        self.settings
            .iter()
            .filter(|(_, v)| !matches!(v.trim(), "$(inherited)" | "${inherited}"))
            .map(|(k, v)| format!("{}\n", format!("{k} = {v}").trim()))
            .collect()
    }
}

/// Adds the settings of `source` that `target` does not have yet.
pub fn merge(source: &Path, target: &Path) -> Result<()> {
    let (mut config, added) = (Config::read(target), Config::read(source));
    let inherited = Regex::new(INHERITED).unwrap();
    for (key, incoming) in added.settings {
        let Some(kept) = config.settings.get_mut(&key) else {
            config.settings.insert(key, incoming);
            continue;
        };
        if inherited.is_match(kept) {
            let appended = inherited.replace_all(&incoming, "").trim().to_string();
            let (known, new) = (words(kept), words(&appended));
            if new.iter().any(|word| !known.contains(word)) {
                *kept = format!("{} {appended}", kept.trim());
            }
        } else if *kept != incoming {
            ui::warn(format!(
                "Ignoring {key} = {incoming} from {}: already set to {kept} by a higher precedence xcconfig. The app's App_Resources xcconfig is applied first, then each plugin's in dependency order.",
                source.display()
            ));
        }
    }
    config.plain_flags.extend(added.plain_flags);
    for (ours, theirs) in config.flags.iter_mut().zip(added.flags) {
        ours.extend(theirs);
    }
    fsx::write(target, config.print())
}

/// The last value given to a setting whose name contains `name`.
pub fn value(path: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .filter_map(|line| {
            let line = line.split("//").next()?;
            let value = line.contains(name).then(|| line.split('=').nth(1))??;
            if value.is_empty() {
                return None;
            }
            let value = value.trim();
            Some(value.strip_suffix(';').unwrap_or(value).to_string())
        })
        .last()
}

/// The configurations every plugin's settings are collected in, by build.
pub fn collected(root: &Path) -> [(&'static str, PathBuf); 2] {
    ["debug", "release"].map(|build| (build, root.join(format!("plugins-{build}.xcconfig"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_settings_stay_and_flags_add_up() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second, target) = (
            dir.path().join("1.xcconfig"),
            dir.path().join("2.xcconfig"),
            dir.path().join("out.xcconfig"),
        );
        fsx::write(&first, "A = 1 // one\nP = $(inherited) x\nOTHER_LDFLAGS = $(inherited) -ObjC -framework \"B\"\nK[sdk=iphoneos*] = z\nE = $(inherited)\n").unwrap();
        fsx::write(&second, "#include \"x\"\nA = 2\nP = $(inherited) x y\nN = new;\nOTHER_LDFLAGS = -l\"z\" -framework A -force_load f\n").unwrap();
        merge(&first, &target).unwrap();
        merge(&second, &target).unwrap();
        assert_eq!(
            fsx::read_text(&target).unwrap(),
            "A = 1\nK[sdk=iphoneos*] = z\nN = new;\nOTHER_LDFLAGS = $(inherited) -ObjC -l\"z\" -framework \"A\" -framework \"B\" -force_load f\nP = $(inherited) x x y\n"
        );
        assert_eq!(value(&target, "N").as_deref(), Some("new"));
        assert_eq!(value(&target, "P").as_deref(), Some("$(inherited) x x y"));
        assert_eq!(value(&first, "MISSING"), None);
    }
}
