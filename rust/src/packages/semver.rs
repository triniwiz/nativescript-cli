use nodejs_semver::{Range, Version};
use regex::Regex;

pub fn parse(version: &str) -> Option<Version> {
    Version::parse(version.trim().trim_start_matches(['v', '='])).ok()
}

pub fn valid(version: &str) -> bool {
    parse(version).is_some()
}

/// The first `major[.minor[.patch]]` in the text, padded with zeroes.
pub fn coerce(text: &str) -> Option<Version> {
    let pattern = Regex::new(r"(?:^|\D)(\d{1,16})(?:\.(\d{1,16}))?(?:\.(\d{1,16}))?(?:$|\D)").unwrap();
    let parts = pattern.captures(text)?;
    let part = |i| parts.get(i).map_or("0", |m| m.as_str());
    parse(&format!("{}.{}.{}", part(1), part(2), part(3)))
}

pub fn range(text: &str) -> Option<Range> {
    Range::parse(if text.trim().is_empty() { "*" } else { text }).ok()
}

pub fn satisfies(version: &str, wanted: &str) -> bool {
    matches!((parse(version), range(wanted)), (Some(v), Some(r)) if r.satisfies(&v))
}

pub fn max_satisfying(versions: &[String], wanted: &str) -> Option<String> {
    let wanted = range(wanted)?;
    versions
        .iter()
        .filter_map(|v| parse(v))
        .filter(|v| wanted.satisfies(v))
        .max()
        .map(|v| v.to_string())
}

pub fn gte(a: &str, b: &str) -> bool {
    matches!((parse(a), parse(b)), (Some(a), Some(b)) if a >= b)
}

pub fn lt(a: &str, b: &str) -> bool {
    matches!((parse(a), parse(b)), (Some(a), Some(b)) if a < b)
}

/// Compares after coercion, so `9.1.0-alpha.1` counts as `9.1.0`.
pub fn coerced_gte(a: &str, b: &str) -> bool {
    matches!((coerce(a), coerce(b)), (Some(a), Some(b)) if a >= b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerces_like_node_semver() {
        for (text, expected) in [
            ("~8.8.1", "8.8.1"),
            ("^9", "9.0.0"),
            ("file:tns-ios-6.2.tgz", "6.2.0"),
            ("9.0.0-alpha.3", "9.0.0"),
        ] {
            assert_eq!(coerce(text).unwrap().to_string(), expected, "{text}");
        }
        assert_eq!(coerce("next"), None);
    }

    #[test]
    fn picks_the_highest_match() {
        let versions: Vec<String> = ["9.1.0", "9.2.0", "9.2.10", "9.2.9", "10.0.0", "9.2.11-rc.1"]
            .map(Into::into)
            .into();
        assert_eq!(max_satisfying(&versions, "~9.2.0").unwrap(), "9.2.10");
        assert_eq!(max_satisfying(&versions, "~8.0.0"), None);
    }
}
