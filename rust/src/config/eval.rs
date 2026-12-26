use std::collections::HashMap;

use oxc::allocator::Allocator;
use oxc::ast::ast::*;
use oxc::parser::Parser;
use oxc::span::SourceType;
use oxc::str::JSStr;
use oxc::syntax::operator::{BinaryOperator, LogicalOperator, UnaryOperator};

use super::value::Js;

/// The config needs a JavaScript engine: it calls, mutates or imports
/// something that has no value until it runs.
#[derive(Debug)]
pub struct Dynamic(pub String);

type Eval<T = Js> = Result<T, Dynamic>;

fn dynamic<T>(reason: impl Into<String>) -> Eval<T> {
    Err(Dynamic(reason.into()))
}

pub fn source_type(file: &str) -> SourceType {
    match file.rsplit('.').next() {
        Some("ts" | "mts" | "cts") => SourceType::ts(),
        _ => SourceType::unambiguous(),
    }
}

struct Evaluator<'a, 'p> {
    constants: HashMap<&'a str, &'p Expression<'a>>,
    locals: Vec<HashMap<String, Js>>,
    depth: usize,
}

pub fn evaluate(source: &str, file: &str, env: &Js) -> Eval {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type(file)).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return dynamic("it does not parse");
    }

    let mut constants = HashMap::new();
    let mut exported = None;
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(import) if import.specifiers.is_none() => {
                return dynamic("it has a side-effect import");
            }
            Statement::ImportDeclaration(_)
            | Statement::TSTypeAliasDeclaration(_)
            | Statement::TSInterfaceDeclaration(_)
            | Statement::EmptyStatement(_)
            | Statement::FunctionDeclaration(_) => {}
            Statement::VariableDeclaration(declaration) if declaration.kind.is_const() => {
                for declarator in &declaration.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                        (&declarator.id, &declarator.init)
                    {
                        constants.insert(id.name.as_str(), init);
                    }
                }
            }
            Statement::ExportDefaultDeclaration(export) => {
                exported = export.declaration.as_expression();
            }
            Statement::ExpressionStatement(statement) => match &statement.expression {
                Expression::AssignmentExpression(assignment)
                    if is_module_exports(&assignment.left) =>
                {
                    exported = Some(&assignment.right);
                }
                _ => return dynamic("it runs statements"),
            },
            _ => return dynamic("it runs statements"),
        }
    }

    let Some(exported) = exported else {
        return dynamic("its export is not an expression");
    };

    let mut evaluator = Evaluator {
        constants,
        locals: vec![],
        depth: 0,
    };
    evaluator.config(exported, env)
}

pub(super) fn is_module_exports(target: &AssignmentTarget) -> bool {
    matches!(target, AssignmentTarget::StaticMemberExpression(member)
        if member.property.name == "exports"
            && matches!(&member.object, Expression::Identifier(id) if id.name == "module"))
}

pub(super) fn is_define_config(call: &CallExpression) -> bool {
    match &call.callee {
        Expression::Identifier(id) => id.name == "defineConfig",
        Expression::StaticMemberExpression(member) => member.property.name == "defineConfig",
        _ => false,
    }
}

impl<'a, 'p> Evaluator<'a, 'p> {
    fn config(&mut self, expression: &'p Expression<'a>, env: &Js) -> Eval {
        match expression.get_inner_expression() {
            Expression::CallExpression(call) if is_define_config(call) => {
                match call.arguments.first().and_then(Argument::as_expression) {
                    Some(argument) => self.config(argument, env),
                    None => dynamic("defineConfig is called without a config"),
                }
            }
            Expression::Identifier(id) if self.constants.contains_key(id.name.as_str()) => {
                let target = self.constants[id.name.as_str()];
                self.nested(|this| this.config(target, env))
            }
            Expression::ArrowFunctionExpression(arrow) => {
                if arrow.r#async {
                    return dynamic("its callback is async");
                }
                let locals = bind(&arrow.params, env)?;
                self.locals.push(locals);
                let value = match &arrow.body {
                    ArrowFunctionBody::FunctionBody(body) => self.body(body),
                    body => match body.as_expression() {
                        Some(expression) => self.expression(expression),
                        None => dynamic("its callback has an unsupported body"),
                    },
                };
                self.locals.pop();
                value
            }
            Expression::FunctionExpression(function) if !function.r#async && !function.generator => {
                let Some(body) = &function.body else {
                    return dynamic("its callback has no body");
                };
                let locals = bind(&function.params, env)?;
                self.locals.push(locals);
                let value = self.body(body);
                self.locals.pop();
                value
            }
            other => self.expression(other),
        }
    }

    fn nested(&mut self, action: impl FnOnce(&mut Self) -> Eval) -> Eval {
        if self.depth > 64 {
            return dynamic("it refers to itself");
        }
        self.depth += 1;
        let value = action(self);
        self.depth -= 1;
        value
    }

    fn body(&mut self, body: &'p FunctionBody<'a>) -> Eval {
        for statement in &body.statements {
            match statement {
                Statement::VariableDeclaration(declaration) if declaration.kind.is_const() => {
                    for declarator in &declaration.declarations {
                        let (BindingPattern::BindingIdentifier(id), Some(init)) =
                            (&declarator.id, &declarator.init)
                        else {
                            return dynamic("its callback destructures a value");
                        };
                        let value = self.expression(init)?;
                        self.locals
                            .last_mut()
                            .unwrap()
                            .insert(id.name.to_string(), value);
                    }
                }
                Statement::ReturnStatement(statement) => {
                    return match &statement.argument {
                        Some(argument) => self.expression(argument),
                        None => Ok(Js::Undefined),
                    };
                }
                _ => return dynamic("its callback runs statements"),
            }
        }
        Ok(Js::Undefined)
    }

    fn string(&self, text: JSStr) -> Eval<String> {
        match text.as_str() {
            Some(text) => Ok(text.to_string()),
            None => dynamic("it has a string that is not valid Unicode"),
        }
    }

    fn key(&mut self, key: &'p PropertyKey<'a>) -> Eval<String> {
        if let Some(computed) = key.as_expression() {
            return Ok(self.expression(computed)?.display());
        }
        match key.static_name() {
            Some(name) => self.string(name.as_js_str()),
            None => dynamic("it has an unsupported key"),
        }
    }

    fn expression(&mut self, expression: &'p Expression<'a>) -> Eval {
        Ok(match expression.get_inner_expression() {
            Expression::StringLiteral(s) => Js::String(self.string(s.value)?),
            Expression::NumericLiteral(n) => Js::Number(n.value),
            Expression::BooleanLiteral(b) => Js::Bool(b.value),
            Expression::NullLiteral(_) => Js::Null,
            Expression::ArrowFunctionExpression(_) => Js::Function(String::new()),
            Expression::FunctionExpression(f) => Js::Function(
                f.id.as_ref()
                    .map(|id| id.name.to_string())
                    .unwrap_or_default(),
            ),
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if name == "undefined" {
                    return Ok(Js::Undefined);
                }
                if let Some(value) = self.locals.iter().rev().find_map(|l| l.get(name)) {
                    return Ok(value.clone());
                }
                match self.constants.get(name).copied() {
                    Some(init) => self.nested(|this| this.expression(init))?,
                    None => return dynamic(format!("`{name}` has no static value")),
                }
            }
            Expression::TemplateLiteral(template) => {
                let mut text = String::new();
                for (i, quasi) in template.quasis.iter().enumerate() {
                    match quasi.value.cooked {
                        Some(cooked) => text.push_str(&self.string(cooked)?),
                        None => return dynamic("it has an invalid template"),
                    }
                    if let Some(expression) = template.expressions.get(i) {
                        let value = self.expression(expression)?;
                        if value.is_container() || matches!(value, Js::Function(_)) {
                            return dynamic("it converts an object to a string");
                        }
                        text.push_str(&value.display());
                    }
                }
                Js::String(text)
            }
            Expression::ArrayExpression(array) => {
                let mut items = vec![];
                for element in &array.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(spread) => {
                            match self.expression(&spread.argument)? {
                                Js::Array(spread) => items.extend(spread),
                                _ => return dynamic("it spreads something that is not an array"),
                            }
                        }
                        ArrayExpressionElement::Elision(_) => items.push(Js::Undefined),
                        element => match element.as_expression() {
                            Some(element) => items.push(self.expression(element)?),
                            None => return dynamic("it has an unsupported array element"),
                        },
                    }
                }
                Js::Array(items)
            }
            Expression::ObjectExpression(object) => {
                let mut result = Js::Object(vec![]);
                for property in &object.properties {
                    match property {
                        ObjectPropertyKind::ObjectProperty(property) => {
                            let key = self.key(&property.key)?;
                            let value = match self.expression(&property.value)? {
                                Js::Function(name) if name.is_empty() => Js::Function(key.clone()),
                                value => value,
                            };
                            result.set(&key, value);
                        }
                        ObjectPropertyKind::MethodProperty(method) => {
                            if method.kind != ObjectMethodKind::Method {
                                return dynamic("it has accessors");
                            }
                            let key = self.key(&method.key)?;
                            result.set(&key, Js::Function(key.clone()));
                        }
                        ObjectPropertyKind::SpreadProperty(spread) => {
                            match self.expression(&spread.argument)? {
                                Js::Object(entries) => {
                                    for (key, value) in entries {
                                        result.set(&key, value);
                                    }
                                }
                                value if !value.truthy() => {}
                                _ => return dynamic("it spreads something that is not an object"),
                            }
                        }
                    }
                }
                result
            }
            Expression::ConditionalExpression(conditional) => {
                if self.expression(&conditional.test)?.truthy() {
                    self.expression(&conditional.consequent)?
                } else {
                    self.expression(&conditional.alternate)?
                }
            }
            Expression::LogicalExpression(logical) => {
                let left = self.expression(&logical.left)?;
                let take_right = match logical.operator {
                    LogicalOperator::And => left.truthy(),
                    LogicalOperator::Or => !left.truthy(),
                    LogicalOperator::Coalesce => left.is_nullish(),
                };
                if take_right {
                    self.expression(&logical.right)?
                } else {
                    left
                }
            }
            Expression::UnaryExpression(unary) => {
                let value = self.expression(&unary.argument)?;
                match (unary.operator, value) {
                    (UnaryOperator::LogicalNot, value) => Js::Bool(!value.truthy()),
                    (UnaryOperator::UnaryNegation, Js::Number(n)) => Js::Number(-n),
                    (UnaryOperator::UnaryPlus, Js::Number(n)) => Js::Number(n),
                    _ => return dynamic("it uses an unsupported operator"),
                }
            }
            Expression::BinaryExpression(binary) => {
                let left = self.expression(&binary.left)?;
                let right = self.expression(&binary.right)?;
                if left.is_container() || right.is_container() {
                    return dynamic("it compares objects");
                }
                match (binary.operator, &left, &right) {
                    (BinaryOperator::StrictEquality, ..) => Js::Bool(left == right),
                    (BinaryOperator::StrictInequality, ..) => Js::Bool(left != right),
                    (BinaryOperator::Addition, Js::Number(a), Js::Number(b)) => Js::Number(a + b),
                    (BinaryOperator::Addition, Js::String(_), _)
                    | (BinaryOperator::Addition, _, Js::String(_)) => {
                        Js::String(left.display() + &right.display())
                    }
                    _ => return dynamic("it uses an unsupported operator"),
                }
            }
            Expression::StaticMemberExpression(member) => {
                if let Expression::StaticMemberExpression(inner) = &member.object
                    && inner.property.name == "env"
                    && matches!(&inner.object, Expression::Identifier(id) if id.name == "process")
                {
                    return Ok(std::env::var(member.property.name.as_str())
                        .map_or(Js::Undefined, Js::String));
                }
                let object = self.expression(&member.object)?;
                self.member(object, &member.property.name, member.optional)?
            }
            Expression::ComputedMemberExpression(member) => {
                let object = self.expression(&member.object)?;
                let key = self.expression(&member.expression)?.display();
                self.member(object, &key, member.optional)?
            }
            Expression::CallExpression(call) if is_define_config(call) => {
                match call.arguments.first().and_then(Argument::as_expression) {
                    Some(argument) => self.expression(argument)?,
                    None => return dynamic("defineConfig is called without a config"),
                }
            }
            _ => return dynamic("it uses syntax that has to run"),
        })
    }

    fn member(&self, object: Js, key: &str, optional: bool) -> Eval {
        match &object {
            Js::Object(_) => Ok(object.get(key).cloned().unwrap_or(Js::Undefined)),
            Js::Array(_) if key.parse::<usize>().is_ok() => {
                Ok(object.get(key).cloned().unwrap_or(Js::Undefined))
            }
            value if value.is_nullish() && optional => Ok(Js::Undefined),
            _ => dynamic(format!("it reads `{key}` of a value that is not an object")),
        }
    }
}

fn bind(params: &FormalParameters, env: &Js) -> Eval<HashMap<String, Js>> {
    let mut locals = HashMap::new();
    if params.rest.is_some() || params.items.len() > 1 {
        return dynamic("its callback takes unexpected parameters");
    }
    let Some(param) = params.items.first() else {
        return Ok(locals);
    };
    if param.initializer.is_some() {
        return dynamic("its callback has default parameters");
    }
    match &param.pattern {
        BindingPattern::BindingIdentifier(id) => {
            locals.insert(id.name.to_string(), env.clone());
        }
        BindingPattern::ObjectPattern(pattern) if pattern.rest.is_none() => {
            for property in &pattern.properties {
                let key = property
                    .key
                    .static_name()
                    .and_then(|n| n.as_js_str().as_str().map(str::to_string));
                let (Some(key), BindingPattern::BindingIdentifier(id)) = (key, &property.value)
                else {
                    return dynamic("its callback destructures deeply");
                };
                let value = env.get(&key).cloned().unwrap_or(Js::Undefined);
                locals.insert(id.name.to_string(), value);
            }
        }
        _ => return dynamic("its callback destructures deeply"),
    }
    Ok(locals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(source: &str) -> Eval {
        let env = Js::from_json(&json!({
            "command": "build", "platform": "ios", "release": true, "env": {"x": "1"}
        }));
        evaluate(source, "nativescript.config.ts", &env)
    }

    fn json_of(source: &str) -> Js {
        eval(source).unwrap()
    }

    #[test]
    fn plain_and_typed_objects() {
        let expected = Js::from_json(&json!({"id": "a.b", "n": -1, "l": [1, "x"]}));
        for source in [
            "export default { id: 'a.b', n: -1, l: [1, `x`] } as NativeScriptConfig;",
            "import { defineConfig } from 'nativescript'; export default defineConfig({ id: 'a.b', n: -1, l: [1, 'x'] });",
            "const id = 'a.b'; const c: C = { id, n: -1, l: [1, 'x'] }; export default c satisfies C;",
            "module.exports = { id: 'a.b', n: -1, l: [1, 'x'] };",
        ] {
            assert_eq!(json_of(source), expected, "{source}");
        }
    }

    #[test]
    fn callbacks_see_the_invocation() {
        let config = json_of(
            "export default defineConfig(({ platform, release }) => {
                const suffix = release ? '' : '.dev';
                return { id: `org.app${suffix}`, main: platform === 'ios' ? 'a' : 'b' };
            });",
        );
        assert_eq!(config.str_at("id"), Some("org.app"));
        assert_eq!(config.str_at("main"), Some("a"));
        let config = json_of("export default defineConfig((e) => ({ id: e.env.x + '2' }))");
        assert_eq!(config.str_at("id"), Some("12"));
    }

    #[test]
    fn spreads_and_functions() {
        let config = json_of(
            "const base = { a: 1, b: 2 }; export default { ...base, b: 3, pick: (d) => d }",
        );
        assert_eq!(config.at("a"), Some(&Js::Number(1.0)));
        assert_eq!(config.at("b"), Some(&Js::Number(3.0)));
        assert_eq!(config.at("pick"), Some(&Js::Function("pick".into())));
    }

    #[test]
    fn anything_that_must_run_is_dynamic() {
        for source in [
            "import x from './x'; export default { id: x }",
            "export default { id: make() }",
            "const c = { id: 'a' }; c.id = 'b'; export default c",
            "let id = 'a'; export default { id }",
            "import './side-effect'; export default { id: 'a' }",
            "export default defineConfig(async () => ({}))",
            "const a = a; export default { a }",
            "export default {",
        ] {
            assert!(eval(source).is_err(), "{source}");
        }
    }
}
