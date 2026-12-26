use regex::Regex;

use crate::native::Job;

pub const MARKER: &str =
    "nativescript-cli: cleartext HTTP to the Vite dev server (debug HMR runs only)";
const TOOLS: &str = r#"xmlns:tools="http://schemas.android.com/tools""#;
const ATTRIBUTE: &str = "android:usesCleartextTraffic";

pub fn needed(job: &Job) -> bool {
    job.project.bundler() == "vite" && job.hmr && !job.release
}

pub fn present(manifest: Option<&str>) -> bool {
    manifest.is_some_and(|m| m.contains(MARKER))
}

pub fn manifest() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!-- {MARKER} -->\n<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" {TOOLS}>\n\t<application {ATTRIBUTE}=\"true\" tools:replace=\"{ATTRIBUTE}\" />\n</manifest>\n"
    )
}

/// The first match of `pattern` outside comments.
fn find(source: &str, pattern: &str) -> Option<std::ops::Range<usize>> {
    let comments: Vec<_> = Regex::new(r"(?s)<!--.*?-->")
        .unwrap()
        .find_iter(source)
        .map(|m| m.range())
        .collect();
    Regex::new(pattern)
        .unwrap()
        .find_iter(source)
        .map(|m| m.range())
        .find(|found| !comments.iter().any(|c| c.contains(&found.start)))
}

fn with_attributes(tag: &str) -> String {
    let value = Regex::new(r#"android:usesCleartextTraffic\s*=\s*(?:"[^"]*"|'[^']*')"#).unwrap();
    let wanted = format!("{ATTRIBUTE}=\"true\"");
    let mut tag = if value.is_match(tag) {
        value.replace(tag, wanted.as_str()).into_owned()
    } else {
        tag.replacen("<application", &format!("<application {wanted}"), 1)
    };
    let replace = Regex::new(r#"(?s)tools:replace\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap();
    match replace.captures(&tag) {
        None => tag.replacen(
            "<application",
            &format!("<application tools:replace=\"{ATTRIBUTE}\""),
            1,
        ),
        Some(found) => {
            let names = found.get(1).or(found.get(2)).unwrap();
            if !names.as_str().split(',').any(|n| n.trim() == ATTRIBUTE) {
                let all = format!("{},{ATTRIBUTE}", names.as_str().trim_end());
                tag.replace_range(names.range(), &all);
            }
            tag
        }
    }
}

/// Lets debug builds of a manifest talk to the dev server over plain HTTP.
pub fn allow(manifest: &str) -> String {
    let mut result = manifest.to_string();
    let Some(root) = find(&result, r"<manifest\b[^>]*>") else {
        return result;
    };
    if !result[root.clone()].contains("xmlns:tools=") {
        let tag = result[root.clone()].replacen("<manifest", &format!("<manifest {TOOLS}"), 1);
        result.replace_range(root, &tag);
    }
    if let Some(application) = find(&result, r"<application\b[^>]*?/?>") {
        let tag = with_attributes(&result[application.clone()]);
        result.replace_range(application, &tag);
    } else {
        let application =
            format!("\t<application {ATTRIBUTE}=\"true\" tools:replace=\"{ATTRIBUTE}\" />");
        let root = find(&result, r"<manifest\b[^>]*>").expect("found above");
        if result[root.clone()].ends_with("/>") {
            let open = result[root.clone()].trim_end_matches("/>").trim_end().to_string();
            result.replace_range(root, &format!("{open}>\n{application}\n</manifest>"));
        } else if let Some(end) = find(&result, "</manifest>") {
            result.replace_range(end, &format!("{application}\n</manifest>"));
        } else {
            return manifest.into();
        }
    }
    let root = find(&result, r"<manifest\b").expect("found above");
    result.replace_range(root, &format!("<!-- {MARKER} -->\n<manifest"));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_attributes_are_kept() {
        let out = allow(
            r#"<!-- <manifest> --><manifest package="a"><application tools:replace="android:label" android:label="x"></application></manifest>"#,
        );
        assert!(out.contains(r#"tools:replace="android:label,android:usesCleartextTraffic""#));
        assert!(out.contains(r#"android:usesCleartextTraffic="true""#));
        assert!(out.starts_with("<!-- <manifest> --><!-- nativescript-cli"));
        assert!(present(Some(&out)));
    }

    #[test]
    fn a_missing_application_is_added() {
        assert!(allow("<manifest />").contains("<application android:uses"));
        assert!(allow("<manifest></manifest>").ends_with("/>\n</manifest>"));
        assert_eq!(allow("nothing"), "nothing");
    }
}
