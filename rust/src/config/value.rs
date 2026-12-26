use serde_json::Value as Json;

#[derive(Debug, Clone, PartialEq)]
pub enum Js {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Js>),
    Object(Vec<(String, Js)>),
    Function(String),
}

pub fn number(n: f64) -> String {
    if n == n.trunc() && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        n.to_string()
    }
}

impl Js {
    pub fn get(&self, key: &str) -> Option<&Js> {
        match self {
            Js::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            Js::Array(items) => key.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => None,
        }
    }

    /// `a.b[0].c`, the way lodash's `get` reads it.
    pub fn at(&self, path: &str) -> Option<&Js> {
        path.split(['.', '[', ']'])
            .filter(|part| !part.is_empty())
            .try_fold(self, |value, part| value.get(part))
            .filter(|v| **v != Js::Undefined)
    }

    pub fn str_at(&self, path: &str) -> Option<&str> {
        match self.at(path) {
            Some(Js::String(s)) if !s.is_empty() => Some(s),
            _ => None,
        }
    }

    pub fn set(&mut self, key: &str, value: Js) {
        if let Js::Object(entries) = self {
            match entries.iter_mut().find(|(k, _)| k == key) {
                Some((_, existing)) => *existing = value,
                None => entries.push((key.into(), value)),
            }
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Js::Undefined | Js::Null => false,
            Js::Bool(b) => *b,
            Js::Number(n) => *n != 0.0 && !n.is_nan(),
            Js::String(s) => !s.is_empty(),
            _ => true,
        }
    }

    pub fn is_nullish(&self) -> bool {
        matches!(self, Js::Undefined | Js::Null)
    }

    pub fn is_container(&self) -> bool {
        matches!(self, Js::Object(_) | Js::Array(_))
    }

    pub fn display(&self) -> String {
        match self {
            Js::Undefined => "undefined".into(),
            Js::Null => "null".into(),
            Js::Bool(b) => b.to_string(),
            Js::Number(n) => number(*n),
            Js::String(s) => s.clone(),
            Js::Array(items) => items
                .iter()
                .map(Js::display)
                .collect::<Vec<_>>()
                .join(","),
            Js::Object(_) => "[object Object]".into(),
            Js::Function(_) => "(function)".into(),
        }
    }

    /// The literal to write for this value in a config file.
    pub fn to_source(&self) -> String {
        match self {
            Js::String(s) => quote(s, '\''),
            Js::Array(items) => {
                let items: Vec<String> = items.iter().map(Js::to_source).collect();
                format!("[{}]", items.join(", "))
            }
            Js::Object(entries) if entries.is_empty() => "{}".into(),
            Js::Object(entries) => {
                let entries: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| format!("{}: {}", property_key(k), v.to_source()))
                    .collect();
                format!("{{ {} }}", entries.join(", "))
            }
            other => other.display(),
        }
    }

    /// `util.inspect` with Node's defaults, which is how the CLI prints objects.
    pub fn inspect(&self) -> String {
        inspect(self, 0, 0, &mut 0)
    }

    pub fn to_json(&self) -> Json {
        match self {
            Js::Bool(b) => (*b).into(),
            Js::Number(n) if *n == n.trunc() => (*n as i64).into(),
            Js::Number(n) => (*n).into(),
            Js::String(s) => s.as_str().into(),
            Js::Array(items) => items.iter().map(Js::to_json).collect(),
            Js::Object(entries) => Json::Object(
                entries
                    .iter()
                    .filter(|(_, v)| !matches!(v, Js::Undefined | Js::Function(_)))
                    .map(|(k, v)| (k.clone(), v.to_json()))
                    .collect(),
            ),
            _ => Json::Null,
        }
    }

    pub fn from_json(json: &Json) -> Js {
        match json {
            Json::Null => Js::Null,
            Json::Bool(b) => Js::Bool(*b),
            Json::Number(n) => Js::Number(n.as_f64().unwrap_or(f64::NAN)),
            Json::String(s) => Js::String(s.clone()),
            Json::Array(items) => Js::Array(items.iter().map(Js::from_json).collect()),
            Json::Object(map) => {
                if let Some(Json::String(name)) = map.get("$function") {
                    return Js::Function(name.clone());
                }
                if map.contains_key("$undefined") {
                    return Js::Undefined;
                }
                Js::Object(
                    map.iter()
                        .map(|(k, v)| (k.clone(), Js::from_json(v)))
                        .collect(),
                )
            }
        }
    }
}

pub fn is_identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_alphabetic() || c == '_' || c == '$')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

pub fn property_key(name: &str) -> String {
    if is_identifier(name) {
        name.into()
    } else {
        quote(name, '\'')
    }
}

pub fn quote(text: &str, mark: char) -> String {
    let mut out = String::from(mark);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == mark => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(mark);
    out
}

fn inspect_string(text: &str) -> String {
    let mark = ['\'', '"', '`']
        .into_iter()
        .find(|m| !text.contains(*m))
        .unwrap_or('\'');
    quote(text, mark)
}

fn inspect(value: &Js, depth: usize, indent: usize, deepest: &mut usize) -> String {
    const MAX_DEPTH: usize = 2;
    let (open, close, entries) = match value {
        Js::String(s) if depth == 0 => return s.clone(),
        Js::String(s) => return inspect_string(s),
        Js::Function(name) if name.is_empty() => return "[Function (anonymous)]".into(),
        Js::Function(name) => return format!("[Function: {name}]"),
        Js::Array(items) if items.is_empty() => return "[]".into(),
        Js::Object(entries) if entries.is_empty() => return "{}".into(),
        Js::Array(_) if depth > MAX_DEPTH => return "[Array]".into(),
        Js::Object(_) if depth > MAX_DEPTH => return "[Object]".into(),
        Js::Array(items) => {
            *deepest = depth;
            let entries: Vec<String> = items
                .iter()
                .map(|item| inspect(item, depth + 1, indent + 2, deepest))
                .collect();
            ('[', ']', entries)
        }
        Js::Object(props) => {
            *deepest = depth;
            let entries: Vec<String> = props
                .iter()
                .map(|(key, item)| {
                    let text = inspect(item, depth + 1, indent + 2, deepest);
                    format!("{}: {text}", property_key(key))
                })
                .collect();
            ('{', '}', entries)
        }
        other => return other.display(),
    };

    let fits = {
        let start = entries.len() + indent + 1 + 10;
        let total: usize = entries.iter().map(|e| e.chars().count()).sum();
        total + entries.len() + start <= 80
    };
    if *deepest - depth < 3 && fits && !entries.iter().any(|e| e.contains('\n')) {
        return format!("{open} {} {close}", entries.join(", "));
    }
    let pad = " ".repeat(indent);
    format!(
        "{open}\n{pad}  {}\n{pad}{close}",
        entries.join(&format!(",\n{pad}  "))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn js(value: Json) -> Js {
        Js::from_json(&value)
    }

    #[test]
    fn inspects_like_node() {
        assert_eq!(
            js(json!({"v8Flags": "--expose_gc", "n": 1, "a-b": [true]})).inspect(),
            "{ v8Flags: '--expose_gc', n: 1, 'a-b': [ true ] }"
        );
        assert_eq!(
            js(json!({"a": {"b": {"c": {"d": 1}}}})).inspect(),
            "{ a: { b: { c: [Object] } } }"
        );
        assert_eq!(js(json!({"s": "it's"})).inspect(), "{ s: \"it's\" }");
        assert_eq!(js(json!([])).inspect(), "[]");
    }

    #[test]
    fn long_objects_break_over_lines() {
        let text = js(json!({"a": "x".repeat(40), "b": "y".repeat(40)})).inspect();
        assert!(text.starts_with("{\n  a: 'x"), "{text}");
        assert!(text.ends_with("'\n}"), "{text}");
    }

    #[test]
    fn reads_paths() {
        let config = js(json!({"ios": {"list": [{"x": 5}]}}));
        assert_eq!(config.at("ios.list[0].x"), Some(&Js::Number(5.0)));
        assert_eq!(config.at("ios.nope.x"), None);
    }

    #[test]
    fn writes_source() {
        assert_eq!(
            js(json!({"a": "it's", "b-c": [1.5, false]})).to_source(),
            r"{ a: 'it\'s', 'b-c': [1.5, false] }"
        );
    }
}
