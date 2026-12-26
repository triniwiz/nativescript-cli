use std::fmt::Write;

use anyhow::{Result, anyhow};
use indexmap::IndexMap;

const HEADER: &str = "// !$*UTF8*$!";

/// A value of the old-style property list Xcode projects are written in.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Text(String),
    List(Vec<Item>),
    Dict(Dict),
}

/// A list entry with the comment that follows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub value: Node,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub value: Node,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Dict(IndexMap<String, Entry>);

impl From<&str> for Node {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

impl From<String> for Node {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<Dict> for Node {
    fn from(dict: Dict) -> Self {
        Self::Dict(dict)
    }
}

impl From<Vec<Item>> for Node {
    fn from(items: Vec<Item>) -> Self {
        Self::List(items)
    }
}

impl Node {
    pub fn text(&self) -> &str {
        match self {
            Self::Text(text) => text,
            _ => "",
        }
    }

    pub fn dict(&self) -> Option<&Dict> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    /// The texts of a list, or the one text this is.
    pub fn texts(&self) -> Vec<String> {
        match self {
            Self::Text(text) => vec![text.clone()],
            Self::List(items) => items.iter().map(|i| i.value.text().to_string()).collect(),
            Self::Dict(_) => vec![],
        }
    }
}

impl Item {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            value: Node::Text(text.into()),
            comment: None,
        }
    }

    pub fn reference(id: &str, comment: &str) -> Self {
        Self {
            value: id.into(),
            comment: Some(comment.into()),
        }
    }

    pub fn is(&self, id: &str) -> bool {
        self.value.text() == id
    }
}

impl Dict {
    pub fn get(&self, key: &str) -> Option<&Node> {
        self.0.get(key).map(|e| &e.value)
    }

    pub fn text(&self, key: &str) -> &str {
        self.get(key).map_or("", Node::text)
    }

    pub fn dict(&self, key: &str) -> Option<&Dict> {
        self.get(key)?.dict()
    }

    pub fn items(&self, key: &str) -> &[Item] {
        match self.get(key) {
            Some(Node::List(items)) => items,
            _ => &[],
        }
    }

    pub fn comment(&self, key: &str) -> &str {
        self.0
            .get(key)
            .and_then(|e| e.comment.as_deref())
            .unwrap_or_default()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    pub fn set(&mut self, key: &str, value: impl Into<Node>) {
        self.0
            .entry(key.into())
            .or_insert(Entry {
                value: Node::Text(String::new()),
                comment: None,
            })
            .value = value.into();
    }

    pub fn set_commented(&mut self, key: &str, comment: &str, value: impl Into<Node>) {
        self.set(key, value);
        self.0[key].comment = Some(comment.into());
    }

    pub fn with(mut self, key: &str, value: impl Into<Node>) -> Self {
        self.set(key, value);
        self
    }

    pub fn with_reference(mut self, key: &str, id: &str, comment: &str) -> Self {
        self.set_commented(key, comment, id);
        self
    }

    pub fn dict_mut(&mut self, key: &str) -> &mut Dict {
        let entry = self.0.entry(key.into()).or_insert(Entry {
            value: Dict::default().into(),
            comment: None,
        });
        if !matches!(entry.value, Node::Dict(_)) {
            entry.value = Dict::default().into();
        }
        match &mut entry.value {
            Node::Dict(dict) => dict,
            _ => unreachable!(),
        }
    }

    /// The list under `key`; a lone text becomes its first item.
    pub fn list_mut(&mut self, key: &str) -> &mut Vec<Item> {
        let entry = self.0.entry(key.into()).or_insert(Entry {
            value: vec![].into(),
            comment: None,
        });
        if !matches!(entry.value, Node::List(_)) {
            entry.value = match std::mem::replace(&mut entry.value, vec![].into()) {
                Node::Text(text) => vec![Item::text(text)].into(),
                _ => vec![].into(),
            };
        }
        match &mut entry.value {
            Node::List(items) => items,
            _ => unreachable!(),
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<Node> {
        self.0.shift_remove(key).map(|e| e.value)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Entry)> {
        self.0.iter().map(|(k, e)| (k.as_str(), e))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&str, &mut Entry)> {
        self.0.iter_mut().map(|(k, e)| (k.as_str(), e))
    }

    pub fn dicts(&self) -> impl Iterator<Item = (&str, &Dict)> {
        self.iter().filter_map(|(k, e)| Some((k, e.value.dict()?)))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Wraps text in quotes when the format needs them.
pub fn quote(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_./$".contains(c);
    if !text.is_empty() && text.chars().all(plain) && !text.contains("//") {
        return text.into();
    }
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn unquote(text: &str) -> String {
    let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) else {
        return text.into();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(c) => out.push(c),
                None => {}
            },
            (c, _) => out.push(c),
        }
    }
    out
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Parser<'a> {
    fn error(&self, what: &str) -> anyhow::Error {
        let line = self.text[..self.at].matches('\n').count() + 1;
        anyhow!("Expected {what} at line {line} of the Xcode project.")
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    /// Skips white space and returns the last comment passed.
    fn space(&mut self) -> Result<Option<String>> {
        let mut comment = None;
        loop {
            let rest = &self.text[self.at..];
            let trimmed = rest.trim_start();
            self.at += rest.len() - trimmed.len();
            if let Some(body) = trimmed.strip_prefix("/*") {
                let end = body.find("*/").ok_or_else(|| self.error("the end of a comment"))?;
                comment = Some(body[..end].trim().to_string());
                self.at += end + 4;
            } else if trimmed.starts_with("//") {
                self.at += trimmed.find('\n').unwrap_or(trimmed.len());
            } else {
                return Ok(comment);
            }
        }
    }

    fn expect(&mut self, c: u8) -> Result<()> {
        if self.peek() != Some(c) {
            return Err(self.error(&format!("'{}'", c as char)));
        }
        self.at += 1;
        Ok(())
    }

    fn word(&mut self) -> Result<&'a str> {
        let rest = &self.text[self.at..];
        let bytes = rest.as_bytes();
        let end = if bytes.first() == Some(&b'"') {
            let mut i = 1;
            loop {
                match bytes.get(i) {
                    Some(b'\\') => i += 2,
                    Some(b'"') => break i + 1,
                    Some(_) => i += 1,
                    None => return Err(self.error("the end of a string")),
                }
            }
        } else {
            rest.find(|c: char| c.is_whitespace() || "(){}=;,".contains(c))
                .unwrap_or(rest.len())
        };
        if end == 0 {
            return Err(self.error("a value"));
        }
        self.at += end;
        Ok(&rest[..end])
    }

    fn node(&mut self) -> Result<Node> {
        match self.peek() {
            Some(b'{') => self.dict().map(Node::Dict),
            Some(b'(') => self.list().map(Node::List),
            _ => self.word().map(Node::from),
        }
    }

    fn list(&mut self) -> Result<Vec<Item>> {
        self.expect(b'(')?;
        let mut items = vec![];
        loop {
            self.space()?;
            if self.peek() == Some(b')') {
                self.at += 1;
                return Ok(items);
            }
            let value = self.node()?;
            let comment = self.space()?;
            items.push(Item { value, comment });
            if self.peek() == Some(b',') {
                self.at += 1;
            }
        }
    }

    fn dict(&mut self) -> Result<Dict> {
        self.expect(b'{')?;
        let mut dict = Dict::default();
        loop {
            self.space()?;
            if self.peek() == Some(b'}') {
                self.at += 1;
                return Ok(dict);
            }
            let key = self.word()?.to_string();
            let before = self.space()?;
            self.expect(b'=')?;
            self.space()?;
            let value = self.node()?;
            let after = self.space()?;
            self.expect(b';')?;
            dict.0.insert(
                key,
                Entry {
                    value,
                    comment: before.or(after),
                },
            );
        }
    }
}

pub fn parse(text: &str) -> Result<Dict> {
    let mut parser = Parser { text, at: 0 };
    parser.space()?;
    let mut root = parser.dict()?;
    // Sections are written per class, so objects are filed under theirs.
    let objects = root.remove("objects");
    let mut sections = Dict::default();
    if let Some(Node::Dict(objects)) = objects {
        for (id, entry) in objects.0 {
            let isa = entry.value.dict().map_or(String::new(), |d| unquote(d.text("isa")));
            sections.dict_mut(&isa).0.insert(id, entry);
        }
    }
    let root_object = root.0.shift_remove("rootObject");
    root.set("objects", sections);
    if let Some(entry) = root_object {
        root.0.insert("rootObject".into(), entry);
    }
    Ok(root)
}

fn commented(comment: &Option<String>) -> String {
    comment
        .as_ref()
        .map_or(String::new(), |c| format!(" /* {c} */"))
}

fn write_inline(out: &mut String, node: &Node) {
    match node {
        Node::Text(text) => out.push_str(text),
        Node::List(items) => {
            out.push('(');
            for item in items {
                write_inline(out, &item.value);
                let _ = write!(out, "{}, ", commented(&item.comment));
            }
            out.push(')');
        }
        Node::Dict(dict) => {
            out.push('{');
            for (key, entry) in dict.iter() {
                let _ = write!(out, "{key} = ");
                write_inline(out, &entry.value);
                let _ = write!(out, "{}; ", commented(&entry.comment));
            }
            out.push('}');
        }
    }
}

fn write_node(out: &mut String, node: &Node, depth: usize) {
    let indent = "\t".repeat(depth);
    match node {
        Node::Text(text) => out.push_str(text),
        Node::List(items) => {
            out.push_str("(\n");
            for item in items {
                let _ = write!(out, "{indent}\t");
                write_node(out, &item.value, depth + 1);
                let _ = writeln!(out, "{},", commented(&item.comment));
            }
            let _ = write!(out, "{indent})");
        }
        Node::Dict(dict) => {
            out.push_str("{\n");
            for (key, entry) in dict.iter() {
                let _ = write!(out, "{indent}\t");
                write_entry(out, key, entry, depth + 1);
            }
            let _ = write!(out, "{indent}}}");
        }
    }
}

fn write_entry(out: &mut String, key: &str, entry: &Entry, depth: usize) {
    let comment = commented(&entry.comment);
    if let Node::Text(text) = &entry.value {
        let _ = writeln!(out, "{key} = {text}{comment};");
        return;
    }
    let _ = write!(out, "{key}{comment} = ");
    write_node(out, &entry.value, depth);
    out.push_str(";\n");
}

pub fn print(root: &Dict) -> String {
    let mut out = format!("{HEADER}\n{{\n");
    for (key, entry) in root.iter() {
        if key != "objects" {
            out.push('\t');
            write_entry(&mut out, key, entry, 1);
            continue;
        }
        out.push_str("\tobjects = {\n");
        for (section, objects) in entry.value.dict().into_iter().flat_map(Dict::dicts) {
            if objects.is_empty() {
                continue;
            }
            let _ = writeln!(out, "\n/* Begin {section} section */");
            for (id, object) in objects.iter() {
                out.push_str("\t\t");
                if matches!(section, "PBXBuildFile" | "PBXFileReference") {
                    let _ = write!(out, "{id}{} = ", commented(&object.comment));
                    write_inline(&mut out, &object.value);
                    out.push_str(";\n");
                } else {
                    write_entry(&mut out, id, object, 2);
                }
            }
            let _ = writeln!(out, "/* End {section} section */");
        }
        out.push_str("\t};\n");
    }
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {
	};
	objects = {

/* Begin PBXBuildFile section */
		A1 /* main.m in Sources */ = {isa = PBXBuildFile; fileRef = B1 /* main.m */; settings = {ATTRIBUTES = (Weak, ); }; };
/* End PBXBuildFile section */

/* Begin PBXGroup section */
		C1 = {
			isa = PBXGroup;
			children = (
				B1 /* main.m */,
				"\"a b\"",
			);
			name = "Supporting Files";
		};
/* End PBXGroup section */
	};
	rootObject = D1 /* Project object */;
}
"#;

    #[test]
    fn projects_survive_a_round_trip() {
        assert_eq!(print(&parse(SAMPLE).unwrap()), SAMPLE);
    }

    #[test]
    fn quotes_come_and_go() {
        for text in ["a b", "x", "a\"b", "", "$(inherited)", "a\nb", "c\\d", "-x"] {
            assert_eq!(unquote(&quote(text)), text);
        }
        assert_eq!(quote("internal/main.m"), "internal/main.m");
        assert_eq!(quote("https://x"), "\"https://x\"");
    }

    #[test]
    fn broken_projects_say_where() {
        let error = parse("{\n a = (1, 2;\n}").unwrap_err().to_string();
        assert!(error.contains("line 2"), "{error}");
    }
}
