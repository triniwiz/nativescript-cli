use std::path::Path;

use anyhow::{Context, Result};
use plist::{Dictionary, Value};
use regex::Regex;

use crate::fsx;
use crate::ui;

const URL_TYPES: &str = "CFBundleURLTypes";
const QUERIED: &str = "LSApplicationQueriesSchemes";

/// Drops text between elements, which Xcode and other parsers ignore as well.
fn without_stray_text(text: &str) -> String {
    let comment = Regex::new(r"(?s)<!--.*?-->").unwrap();
    let stray = Regex::new(r"(</\w+>|<\w+\s*/>|<dict>|<array>)[^<]+").unwrap();
    stray.replace_all(&comment.replace_all(text, ""), "$1").into_owned()
}

pub fn read(path: &Path) -> Result<Dictionary> {
    plist::from_file(path)
        .or_else(|error| {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            plist::from_bytes(without_stray_text(&text).as_bytes()).map_err(|_| error)
        })
        .with_context(|| format!("Unable to parse {}", path.display()))
}

pub fn write(path: &Path, dictionary: &Dictionary) -> Result<()> {
    let mut out = vec![];
    plist::to_writer_xml(&mut out, dictionary)?;
    out.push(b'\n');
    fsx::write(path, out)
}

pub fn string(dictionary: &Dictionary, key: &str) -> Option<String> {
    dictionary.get(key)?.as_string().map(String::from)
}

/// Merges property lists in the order they are added, later ones winning.
pub struct Merge {
    what: &'static str,
    pub merged: Dictionary,
    pub any: bool,
}

impl Merge {
    pub fn new(what: &'static str) -> Self {
        Self {
            what,
            merged: Dictionary::new(),
            any: false,
        }
    }

    pub fn file(&mut self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        ui::trace(format!("{}: Patch '{}'", self.what, path.display()));
        self.add(read(path)?);
        Ok(())
    }

    pub fn add(&mut self, patch: Dictionary) {
        self.any = true;
        merge(&mut self.merged, patch, self.what);
    }
}

fn merge(base: &mut Dictionary, patch: Dictionary, what: &str) {
    for (key, value) in patch {
        match (base.get_mut(&key), value) {
            (Some(Value::Array(base)), Value::Array(patch)) if key == URL_TYPES => {
                merge_url_types(base, patch, what);
            }
            (Some(Value::Array(base)), Value::Array(patch)) if key == QUERIED => {
                for scheme in patch {
                    if !base.contains(&scheme) {
                        base.push(scheme);
                    }
                }
            }
            (Some(Value::Dictionary(base)), Value::Dictionary(patch)) => merge(base, patch, what),
            (_, value) => drop(base.insert(key, value)),
        }
    }
}

fn merge_url_types(base: &mut Vec<Value>, patch: Vec<Value>, what: &str) {
    let role = |value: &Value| {
        value
            .as_dictionary()
            .and_then(|d| string(d, "CFBundleTypeRole"))
    };
    for added in patch {
        let mut merged = false;
        for known in base.iter_mut() {
            let (ours, theirs) = (role(known), role(&added));
            if ours.is_none() || theirs.is_none() {
                ui::warn(format!(
                    "{what}: Merging {URL_TYPES}: Property CFBundleTypeRole is required!"
                ));
            }
            if ours != theirs {
                continue;
            }
            let schemes = added
                .as_dictionary()
                .and_then(|d| d.get("CFBundleURLSchemes")?.as_array().cloned())
                .unwrap_or_default();
            if let Some(known) = known.as_dictionary_mut() {
                match known.get_mut("CFBundleURLSchemes") {
                    Some(Value::Array(all)) => all.extend(schemes),
                    _ => drop(known.insert("CFBundleURLSchemes".into(), schemes.into())),
                }
            }
            merged = true;
        }
        if !merged {
            base.push(added);
        }
    }
}

/// `CFBundleURLTypes` with one scheme, which debug builds are opened through.
pub fn url_type(scheme: &str) -> Dictionary {
    let schemes: Vec<Value> = vec![scheme.into()];
    let kind: Dictionary = [
        ("CFBundleTypeRole".to_string(), Value::from("Editor")),
        ("CFBundleURLSchemes".to_string(), schemes.into()),
    ]
    .into_iter()
    .collect();
    let types: Vec<Value> = vec![kind.into()];
    [(URL_TYPES.to_string(), Value::from(types))].into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictionary(json: serde_json::Value) -> Dictionary {
        plist::to_value(&json).unwrap().into_dictionary().unwrap()
    }

    #[test]
    fn later_files_win_but_schemes_add_up() {
        use serde_json::json;
        let mut merge = Merge::new("Info.plist");
        merge.add(dictionary(json!({
            "A": {"x": 1, "y": 2},
            "L": ["one"],
            "LSApplicationQueriesSchemes": ["a"],
        })));
        merge.add(url_type("first"));
        merge.add(dictionary(json!({
            "A": {"y": 3},
            "L": ["two"],
            "LSApplicationQueriesSchemes": ["a", "b"],
        })));
        merge.add(url_type("second"));
        let expected = dictionary(json!({
            "A": {"x": 1, "y": 3},
            "L": ["two"],
            "LSApplicationQueriesSchemes": ["a", "b"],
            "CFBundleURLTypes": [
                {"CFBundleTypeRole": "Editor", "CFBundleURLSchemes": ["first", "second"]},
            ],
        }));
        assert_eq!(merge.merged, expected);
    }

    #[test]
    fn stray_text_does_not_matter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Info.plist");
        let text = "<plist version=\"1.0\"><dict><!-- <key>x</key> y --><key>A</key>∂\n<string>a b</string><key>B</key><true/>x</dict></plist>";
        std::fs::write(&path, text).unwrap();
        let values = read(&path).unwrap();
        assert_eq!(string(&values, "A").as_deref(), Some("a b"));
        assert_eq!(values.get("B"), Some(&Value::Boolean(true)));
        std::fs::write(&path, "<plist><dict><key>A</key></plist>").unwrap();
        assert!(read(&path).is_err());
    }
}
