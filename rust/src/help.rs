use include_dir::{Dir, File, include_dir};

use crate::ctx::registry;
use crate::{fsx, ui};

static MAN_PAGES: Dir = include_dir!("$CARGO_MANIFEST_DIR/assets/man_pages");

fn find<'a>(dir: &'a Dir, name: &str) -> Option<&'a File<'a>> {
    dir.files()
        .find(|f| f.path().file_name().is_some_and(|n| n == name))
        .or_else(|| dir.dirs().find_map(|d| find(d, name)))
}

/// Man pages gate their sections with `isMacOS`-style conditions joined by
/// `&&`, `||` and parentheses; nothing else appears inside `<% if %>`.
fn holds(condition: &str) -> bool {
    fn atom(name: &str) -> bool {
        match name {
            "isConsole" => true,
            "isMacOS" => cfg!(target_os = "macos"),
            "isWindows" => cfg!(windows),
            "isLinux" => cfg!(target_os = "linux"),
            _ => false,
        }
    }
    fn any(tokens: &mut std::iter::Peekable<std::vec::IntoIter<String>>) -> bool {
        let mut value = all(tokens);
        while tokens.next_if(|t| t == "||").is_some() {
            value |= all(tokens);
        }
        value
    }
    fn all(tokens: &mut std::iter::Peekable<std::vec::IntoIter<String>>) -> bool {
        let mut value = one(tokens);
        while tokens.next_if(|t| t == "&&").is_some() {
            value &= one(tokens);
        }
        value
    }
    fn one(tokens: &mut std::iter::Peekable<std::vec::IntoIter<String>>) -> bool {
        match tokens.next().as_deref() {
            Some("(") => {
                let value = any(tokens);
                tokens.next();
                value
            }
            Some("!") => !one(tokens),
            Some(name) => atom(name),
            None => false,
        }
    }
    let mut tokens = vec![];
    let mut rest = condition;
    while let Some(first) = rest.chars().next() {
        let word = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
        let len = match first {
            _ if word > 0 => word,
            '&' | '|' if rest[1..].starts_with(first) => 2,
            _ => first.len_utf8(),
        };
        if word > 0 || len == 2 || "()!".contains(first) {
            tokens.push(rest[..len].to_string());
        }
        rest = &rest[len..];
    }
    any(&mut tokens.into_iter().peekable())
}

/// The condition of an `if (…) {` tag.
fn condition_of(tag: &str) -> Option<&str> {
    let start = tag.strip_prefix("if")?.trim_start().strip_prefix('(')?;
    start.strip_suffix('{')?.trim_end().strip_suffix(')')
}

fn expand(template: &str) -> String {
    let mut out = String::new();
    let mut visible = vec![true];
    let mut rest = template;
    while let Some(start) = rest.find("<%") {
        if visible.iter().all(|v| *v) {
            out.push_str(&rest[..start]);
        }
        let Some(len) = rest[start..].find("%>") else {
            break;
        };
        let tag = rest[start + 2..start + len].trim();
        if let Some(condition) = condition_of(tag) {
            visible.push(holds(condition));
        } else if tag == "}" && visible.len() > 1 {
            visible.pop();
        }
        rest = &rest[start + len + 2..];
    }
    if visible.iter().all(|v| *v) {
        out.push_str(rest);
    }
    out
}

fn unescape(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Replaces `[text](target)` with its text.
fn without_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        let link = rest[start + 1..].split_once("](").and_then(|(label, after)| {
            let end = after.find(')')?;
            (!label.is_empty() && !label.contains(']')).then(|| (label, &after[end + 1..]))
        });
        match link {
            Some((label, after)) => {
                out.push_str(&rest[..start]);
                out.push_str(label);
                rest = after;
            }
            None => {
                out.push_str(&rest[..=start]);
                rest = &rest[start + 1..];
            }
        }
    }
    out + rest
}

fn inline(text: &str) -> String {
    let text = without_links(text);
    let (mut out, mut strong, mut last, mut at) = (String::new(), None, 0, 0);
    let plain = |text: &str, strong: bool| match strong && !text.is_empty() {
        true => ui::style("32;1", text),
        false => text.to_string(),
    };
    while let Some(found) = text[at..].find(['`', '*', '_']) {
        let start = at + found;
        let after = &text[start + 1..];
        at = start + 1;
        if text[start..].starts_with('`') {
            let Some(len) = after.find('`') else { continue };
            out.push_str(&plain(&text[last..start], strong.is_some()));
            out.push_str(&ui::yellow(&after[..len]));
            at += len + 1;
        } else {
            let mark = &text[start..=start];
            if !after.starts_with(mark) {
                continue;
            }
            let mark = &text[start..start + 2];
            at += 1;
            let opens = strong.is_none() && text[at..].contains(mark);
            if !opens && strong != Some(mark) {
                continue;
            }
            out.push_str(&plain(&text[last..start], strong.is_some()));
            strong = opens.then_some(mark);
        }
        last = at;
    }
    out.push_str(&plain(&text[last..], strong.is_some()));
    unescape(&out)
}

fn cells(row: &str) -> Vec<String> {
    row.trim()
        .trim_matches('|')
        .split('|')
        .map(|c| inline(c.trim()))
        .collect()
}

/// Whether a line separates the head of a table from its rows.
fn is_divider(line: &str) -> bool {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    line.strip_suffix('|').unwrap_or(line).split('|').all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let dashes = cell.strip_suffix(':').unwrap_or(cell);
        dashes.len() >= 2 && dashes.bytes().all(|b| b == b'-')
    })
}

/// The indentation and text of a list item.
fn bullet(line: &str) -> Option<(usize, &str)> {
    let item = line.trim_start();
    let text = item.strip_prefix(['*', '-'])?;
    text.starts_with(char::is_whitespace).then(|| (line.len() - item.len(), text.trim_start()))
}

pub fn render_markdown(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::from("\n");
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if line.starts_with('#') {
            let codes = if line.starts_with("# ") { "34;1" } else { "32;1" };
            out.push_str(&ui::style(codes, &unescape(&line.replace('`', ""))));
            out.push_str("\n\n");
            i += 1;
        } else if lines.get(i + 1).is_some_and(|l| l.contains('|') && is_divider(l)) {
            let head = cells(line);
            let mut rows = vec![];
            i += 2;
            while i < lines.len() && lines[i].contains('|') {
                rows.push(cells(lines[i]));
                i += 1;
            }
            let head: Vec<&str> = head.iter().map(String::as_str).collect();
            out.push_str(&ui::render_table(&head, &rows, "32;1"));
            out.push_str("\n\n");
        } else if bullet(line).is_some() {
            while i < lines.len() && !lines[i].trim().is_empty() {
                match bullet(lines[i]) {
                    Some((indent, text)) => {
                        let depth = indent / 4 + 1;
                        out.push_str(&format!("{}* {}\n", "    ".repeat(depth), inline(text)));
                    }
                    None => out.push_str(&format!("      {}\n", inline(lines[i].trim()))),
                }
                i += 1;
            }
            out.push('\n');
        } else {
            while i < lines.len() && !lines[i].trim().is_empty() && !lines[i].starts_with('#') {
                out.push_str(&inline(lines[i]));
                out.push('\n');
                i += 1;
            }
            out.push('\n');
        }
    }
    out
}

/// Joins the lines of each `<span>` and drops the tags and line breaks around it.
fn without_spans(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<span") {
        let Some((body, after)) = rest[start..]
            .split_once('>')
            .and_then(|(_, body)| body.split_once("</span>"))
        else {
            break;
        };
        let before = &rest[..start];
        let before = before.strip_suffix('\n').map_or(before, |b| b.strip_suffix('\r').unwrap_or(b));
        out.push_str(before);
        out.push_str(&body.replace(['\r', '\n'], ""));
        rest = after;
        while let Some(next) = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n')) {
            rest = next;
        }
    }
    out + rest
}

fn with_line_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tag = &rest[start + 1..];
        let after = tag
            .strip_prefix('/')
            .unwrap_or(tag)
            .trim_start()
            .strip_prefix("br")
            .map(str::trim_start)
            .and_then(|end| end.strip_prefix('/').unwrap_or(end).strip_prefix('>'));
        out.push(if after.is_some() { '\n' } else { '<' });
        rest = after.unwrap_or(tag);
    }
    out + rest
}

pub fn page(command: &str) -> Option<String> {
    let name = match command {
        "" => "start".to_string(),
        name => match name.find("|*") {
            Some(i) => name[..i].to_string(),
            None => name.replace('|', "-"),
        },
    };
    let name = format!("{name}.md");
    let text = match find(&MAN_PAGES, &name) {
        Some(file) => file.contents_utf8()?.to_string(),
        None => {
            let pages = registry().docs.iter().flat_map(|dir| fsx::files(dir));
            let page = pages.into_iter().find(|page| page.ends_with(&name))?;
            std::fs::read_to_string(page).ok()?
        }
    };
    Some(with_line_breaks(&without_spans(&expand(&text))))
}

pub fn print(command: &str) -> bool {
    match page(command) {
        Some(text) => {
            ui::raw(&render_markdown(&text));
            true
        }
        None => false,
    }
}

pub fn suggest(command: Option<&str>) {
    let command = command
        .map(|c| format!("{} ", crate::registry::display_name(c)))
        .unwrap_or_default();
    ui::raw(&format!(
        "{}\n\n",
        ui::style("32;1", &format!("Run ns {command}--help for more information."))
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions() {
        assert!(holds("isConsole"));
        assert!(!holds("isHtml"));
        assert!(holds("(isConsole && (isWindows || isLinux || isMacOS)) || isHtml"));
        assert!(!holds("isConsole && isJekyll"));
    }

    #[test]
    fn markers_disappear_around_code() {
        assert_eq!(inline("__a `v1` b__ c"), "a v1 b c");
        assert_eq!(inline("`__x__` **b** 2 ** 3 [t](u)"), "__x__ b 2 ** 3 t");
    }

    #[test]
    fn expands_nested_sections() {
        assert_eq!(
            expand("a<% if(isHtml) { %>b<% if(isConsole) { %>c<% } %><% } %>d"),
            "ad"
        );
        assert_eq!(expand("a<% if(isConsole) { %>b<%}%>c"), "abc");
    }

    #[test]
    fn every_page_renders_without_template_leftovers() {
        fn walk(dir: &Dir) {
            for file in dir.files() {
                let name = file.path().file_stem().unwrap().to_str().unwrap();
                let rendered = render_markdown(&page(name).unwrap());
                assert!(!rendered.contains("<%"), "{name}");
                assert!(!rendered.contains("position:"), "{name}");
            }
            dir.dirs().for_each(walk);
        }
        walk(&MAN_PAGES);
    }
}
