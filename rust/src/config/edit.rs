use oxc::allocator::Allocator;
use oxc::ast::ast::*;
use oxc::parser::Parser;
use oxc::span::{GetSpan, Span};

use super::eval::{is_define_config, is_module_exports, source_type};
use super::value::{Js, property_key, quote};

#[derive(Debug, PartialEq)]
pub enum EditError {
    Callback,
    Unsupported(String),
}

fn unsupported<T>(reason: impl Into<String>) -> Result<T, EditError> {
    Err(EditError::Unsupported(reason.into()))
}

fn constant<'a, 'p>(program: &'p Program<'a>, name: &str) -> Option<&'p Expression<'a>> {
    program.body.iter().find_map(|statement| match statement {
        Statement::VariableDeclaration(declaration) => {
            declaration.declarations.iter().find_map(|d| match &d.id {
                BindingPattern::BindingIdentifier(id) if id.name == name => d.init.as_ref(),
                _ => None,
            })
        }
        _ => None,
    })
}

fn unwrap_object<'a, 'p>(
    program: &'p Program<'a>,
    expression: &'p Expression<'a>,
) -> Result<&'p ObjectExpression<'a>, EditError> {
    match expression.get_inner_expression() {
        Expression::ObjectExpression(object) => Ok(object),
        Expression::Identifier(id) => match constant(program, &id.name) {
            Some(init) => unwrap_object(program, init),
            None => unsupported(format!("`{}` is not declared in the config", id.name)),
        },
        Expression::CallExpression(call) if is_define_config(call) => {
            match call.arguments.first().and_then(Argument::as_expression) {
                Some(
                    Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_),
                ) => Err(EditError::Callback),
                Some(argument) => unwrap_object(program, argument),
                None => unsupported("defineConfig is called without a config"),
            }
        }
        _ => unsupported("the value is not an object literal"),
    }
}

fn exported<'a, 'p>(program: &'p Program<'a>) -> Option<&'p Expression<'a>> {
    program.body.iter().find_map(|statement| match statement {
        Statement::ExportDefaultDeclaration(export) => export.declaration.as_expression(),
        Statement::ExpressionStatement(statement) => match &statement.expression {
            Expression::AssignmentExpression(a) if is_module_exports(&a.left) => Some(&a.right),
            _ => None,
        },
        _ => None,
    })
}

fn property<'a, 'p>(
    object: &'p ObjectExpression<'a>,
    key: &str,
) -> Option<&'p ObjectProperty<'a>> {
    object.properties.iter().find_map(|p| match p {
        ObjectPropertyKind::ObjectProperty(p)
            if !p.key.is_computed() && p.key.static_name().is_some_and(|n| n.as_js_str() == *key) =>
        {
            Some(&**p)
        }
        _ => None,
    })
}

fn splice(source: &str, span: Span, text: &str) -> String {
    let (start, end) = (span.start as usize, span.end as usize);
    format!("{}{text}{}", &source[..start], &source[end..])
}

fn line_indent(source: &str, offset: usize) -> &str {
    let line = source[..offset].rfind('\n').map_or(0, |i| i + 1);
    let rest = &source[line..];
    &rest[..rest.len() - rest.trim_start_matches([' ', '\t']).len()]
}

fn literal(value: &Js, previous: Option<&str>) -> String {
    match value {
        Js::String(text) => {
            let mark = previous
                .and_then(|p| p.chars().next())
                .filter(|c| *c == '"')
                .unwrap_or('\'');
            quote(text, mark)
        }
        value => value.to_source(),
    }
}

fn replace<'a>(
    source: &str,
    program: &Program<'a>,
    expression: &Expression<'a>,
    value: &Js,
) -> Result<String, EditError> {
    match expression.get_inner_expression() {
        Expression::Identifier(id) if id.name != "undefined" => match constant(program, &id.name) {
            Some(init) => replace(source, program, init, value),
            None => unsupported(format!("`{}` is not declared in the config", id.name)),
        },
        literal_expression @ (Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::Identifier(_)
        | Expression::UnaryExpression(_)
        | Expression::ArrayExpression(_)
        | Expression::ObjectExpression(_)) => {
            let span = literal_expression.span();
            Ok(splice(
                source,
                span,
                &literal(value, Some(span.source_text(source))),
            ))
        }
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            Ok(splice(source, t.span, &literal(value, None)))
        }
        _ => unsupported("the current value is computed"),
    }
}

fn insert(source: &str, object: &ObjectExpression, path: &[&str], value: &Js) -> String {
    let (start, end) = (object.span.start as usize, object.span.end as usize);
    let quotes_double = source[start..end].contains('"') && !source[start..end].contains('\'');
    let mut text = literal(value, quotes_double.then_some("\""));
    for key in path[1..].iter().rev() {
        text = format!("{{ {}: {text} }}", property_key(key));
    }
    let entry = format!("{}: {text}", property_key(path[0]));

    let Some(last) = object.properties.last() else {
        let base = line_indent(source, start);
        let unit = if base.contains('\t') || source.contains("\n\t") { "\t" } else { "  " };
        let body = format!("{{\n{base}{unit}{entry},\n{base}}}");
        return splice(source, object.span, &body);
    };

    let last = last.span();
    let tail = &source[last.end as usize..end - 1];
    let comma = tail
        .find(',')
        .filter(|i| !tail[..*i].contains('/'))
        .map(|i| last.end as usize + i);
    let at = comma.map_or(last.end as usize, |i| i + 1);

    if source[start..last.start as usize].contains('\n') {
        let indent = line_indent(source, last.start as usize);
        let trailing = if comma.is_some() { "," } else { "" };
        let lead = if comma.is_some() { "" } else { "," };
        // A comment after the last property stays on that property's line.
        let rest_of_line = source[at..end - 1].find('\n').unwrap_or(0);
        let mut out = String::from(&source[..at]);
        out.push_str(lead);
        out.push_str(&source[at..at + rest_of_line]);
        out.push_str(&format!("\n{indent}{entry}{trailing}"));
        out.push_str(&source[at + rest_of_line..]);
        out
    } else {
        let lead = if comma.is_some() { " " } else { ", " };
        format!("{}{lead}{entry}{}", &source[..at], &source[at..])
    }
}

/// Sets `path` in the exported object, touching only the text of that value.
pub fn set_value(source: &str, file: &str, path: &str, value: &Js) -> Result<String, EditError> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type(file)).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return unsupported("the config does not parse");
    }
    let program = &parsed.program;
    let Some(export) = exported(program) else {
        return unsupported("the config has no default export");
    };

    let mut object = unwrap_object(program, export)?;
    let parts: Vec<&str> = path.split('.').collect();
    for (i, part) in parts.iter().enumerate() {
        match property(object, part) {
            None => return Ok(insert(source, object, &parts[i..], value)),
            Some(property) if i + 1 == parts.len() => {
                return replace(source, program, &property.value, value);
            }
            Some(property) => object = unwrap_object(program, &property.value)?,
        }
    }
    unreachable!("a path has at least one part")
}

fn drop_unused_import(source: &str) -> Option<String> {
    let import = regex::Regex::new(
        r#"(?m)^import(?:\s+type)?\s*\{([^}]*)\}\s*from\s*['"]@nativescript/core['"];?[ \t]*\n"#,
    )
    .ok()?;
    let found = import.captures(source)?;
    let whole = found.get(0)?;
    let rest = format!("{}{}", &source[..whole.start()], &source[whole.end()..]);
    let used = |specifier: &&str| {
        let local = specifier.split_whitespace().last().unwrap_or_default();
        regex::Regex::new(&format!(r"\b{}\b", regex::escape(local)))
            .is_ok_and(|name| name.is_match(&rest))
    };
    let names: Vec<&str> = found[1].split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
    let kept: Vec<&str> = names.iter().copied().filter(used).collect();
    if kept.len() == names.len() {
        return None;
    }
    if kept.is_empty() {
        return Some(rest);
    }
    let import = whole.as_str().replace(&found[1], &format!(" {} ", kept.join(", ")));
    Some(format!("{}{import}{}", &source[..whole.start()], &source[whole.end()..]))
}

/// Passes the exported object to `defineConfig`. `None` when it already is, or cannot be.
pub fn define_config(source: &str, file: &str) -> Option<String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type(file)).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return None;
    }
    let export = exported(&parsed.program)?;
    let span = export.span();
    if span.source_text(source).contains("defineConfig(") {
        return None;
    }
    let object = unwrap_object(&parsed.program, export).ok()?;
    let call = format!("defineConfig({})", object.span.source_text(source));
    let wrapped = splice(source, span, &call);
    if file.ends_with(".js") {
        return Some(format!("const {{ defineConfig }} = require('nativescript');\n{wrapped}"));
    }
    let wrapped = drop_unused_import(&wrapped).unwrap_or(wrapped);
    Some(format!("import {{ defineConfig }} from 'nativescript';\n{wrapped}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(source: &str, path: &str, value: Js) -> String {
        set_value(source, "nativescript.config.ts", path, &value).unwrap()
    }

    fn text(value: &str) -> Js {
        Js::String(value.into())
    }

    const CONFIG: &str = "import { NativeScriptConfig } from '@nativescript/core';

export default {
  id: 'org.a', // the id
  appPath: 'src',
  android: {
    markingMode: 'none',
  },
} as NativeScriptConfig;
";

    #[test]
    fn replaces_only_the_value() {
        assert_eq!(set(CONFIG, "id", text("org.b")), CONFIG.replace("org.a", "org.b"));
        assert_eq!(
            set(CONFIG, "android.markingMode", Js::Bool(true)),
            CONFIG.replace("'none'", "true")
        );
    }

    #[test]
    fn inserts_with_the_surrounding_style() {
        assert_eq!(
            set(CONFIG, "android.codeCache", Js::Bool(true)),
            CONFIG.replace("'none',\n", "'none',\n    codeCache: true,\n")
        );
        assert_eq!(
            set(CONFIG, "ios.id", text("x")),
            CONFIG.replace("  },\n}", "  },\n  ios: { id: 'x' },\n}")
        );
        assert_eq!(set("export default { a: 1 }", "b", Js::Null), "export default { a: 1, b: null }");
        assert_eq!(set("export default {}", "b", Js::Bool(true)), "export default {\n  b: true,\n}");
    }

    #[test]
    fn keeps_trailing_comments_in_place() {
        assert_eq!(
            set("export default {\n\ta: 1 // one\n}", "b", Js::Number(2.0)),
            "export default {\n\ta: 1, // one\n\tb: 2\n}"
        );
    }

    #[test]
    fn follows_constants_and_shorthand() {
        assert_eq!(
            set("const id = \"a\";\nexport default defineConfig({ id });", "id", text("b")),
            "const id = \"b\";\nexport default defineConfig({ id });"
        );
        assert_eq!(
            set("const c = { id: 'a' };\nexport default c;", "id", text("b")),
            "const c = { id: 'b' };\nexport default c;"
        );
    }

    #[test]
    fn refuses_what_it_cannot_edit() {
        let edit = |source| set_value(source, "c.ts", "id", &Js::Null);
        assert_eq!(
            edit("export default defineConfig(() => ({ id: 'a' }))"),
            Err(EditError::Callback)
        );
        assert!(edit("export default { id: make() }").is_err());
        assert!(edit("export const x = 1").is_err());
    }

    #[test]
    fn wraps_plain_configs() {
        assert_eq!(
            define_config(CONFIG, "nativescript.config.ts").unwrap(),
            "import { defineConfig } from 'nativescript';

export default defineConfig({
  id: 'org.a', // the id
  appPath: 'src',
  android: {
    markingMode: 'none',
  },
});
"
        );
        assert_eq!(
            define_config("module.exports = { id: 'a' };", "c.js").unwrap(),
            "const { defineConfig } = require('nativescript');\nmodule.exports = defineConfig({ id: 'a' });"
        );
        assert_eq!(define_config("export default defineConfig({})", "c.ts"), None);
        let used = "import { A, B } from '@nativescript/core';\nexport default { a: A } as B;\n";
        assert_eq!(
            define_config(used, "c.ts").unwrap(),
            "import { defineConfig } from 'nativescript';\nimport { A } from '@nativescript/core';\nexport default defineConfig({ a: A });\n"
        );
    }
}
