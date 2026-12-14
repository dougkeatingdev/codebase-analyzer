use crate::syntax::{Def, Import, Unit, Usage};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

pub fn extract(path: &str, source: &str) -> anyhow::Result<Unit> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_python::LANGUAGE.into())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow::anyhow!("Python parse failed for {path}"))?;
    let mut unit = Unit {
        errors: tree.root_node().has_error(),
        ..Default::default()
    };
    walk(tree.root_node(), source, &Scope::default(), &mut unit);
    unit.boundaries = crate::py_http::extract(tree.root_node(), source, &unit.definitions);
    // Keep reads of known symbols, without filling the graph with gaps for
    // every variable, builtin and attribute in a Python file.
    let visible: HashSet<_> = unit
        .definitions
        .iter()
        .map(|d| d.name.as_str())
        .chain(unit.imports.iter().map(|i| i.local.as_str()))
        .collect();
    unit.uses.retain(|u| {
        u.kind != "READS"
            || visible.contains(u.target.as_str())
            || u.target
                .rsplit_once('.')
                .is_some_and(|(prefix, _)| visible.contains(prefix))
    });
    Ok(unit)
}

fn text<'a>(n: Node<'_>, src: &'a str) -> &'a str {
    &src[n.byte_range()]
}

fn field<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.child_by_field_name(name)
}

pub(crate) fn imports(n: Node<'_>, src: &str) -> Vec<Import> {
    let from = field(n, "module_name");
    let mut cursor = n.walk();
    n.named_children(&mut cursor)
        .filter(|&i| {
            Some(i) != from
                && matches!(
                    i.kind(),
                    "aliased_import" | "dotted_name" | "wildcard_import"
                )
        })
        .map(|i| {
            let name = text(field(i, "name").unwrap_or(i), src).replace(char::is_whitespace, "");
            Import {
                local: field(i, "alias")
                    .map(|a| text(a, src).to_owned())
                    .unwrap_or_else(|| name.clone()),
                module: from
                    .map(|m| text(m, src).replace(char::is_whitespace, ""))
                    .unwrap_or_else(|| name.clone()),
                imported: if from.is_some() { name } else { "*".into() },
                span: i.into(),
                ..Default::default()
            }
        })
        .collect()
}

fn docs(body: Node<'_>, src: &str) -> String {
    let mut cursor = body.walk();
    let Some(string) = body
        .named_children(&mut cursor)
        .find(|n| !n.is_extra())
        .filter(|n| n.kind() == "expression_statement")
        .and_then(|n| n.named_child(0))
        .filter(|n| n.kind() == "string")
    else {
        return String::new();
    };
    let (Some(start), Some(end)) = (
        string.named_child(0),
        string.named_child(string.named_child_count().saturating_sub(1)),
    ) else {
        return String::new();
    };
    if end.kind() != "string_end" || text(start, src).contains(['f', 'F', 'b', 'B']) {
        return String::new();
    }
    src[start.end_byte()..end.start_byte()].trim().to_owned()
}

#[derive(Clone, Default)]
struct Scope {
    owner: String,
    class: bool,
    testcase: bool,
    locals: HashMap<String, Local>,
}

#[derive(Clone)]
enum Local {
    Opaque,
    Receiver(String),
    Import(usize),
    Instance { class: String, after: usize },
}

fn bind(n: Node<'_>, src: &str, scope: &mut Scope) {
    match n.kind() {
        "identifier" => {
            scope.locals.insert(text(n, src).into(), Local::Opaque);
        }
        "tuple_pattern"
        | "list_pattern"
        | "pattern_list"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "as_pattern_target" => {
            let mut cursor = n.walk();
            for child in n.named_children(&mut cursor) {
                bind(child, src, scope);
            }
        }
        _ => {}
    }
}

// Python assigns local scope for the entire function, including statements
// preceding an assignment. Stop at nested lexical scopes.
fn gather(n: Node<'_>, src: &str, scope: &mut Scope, unit: &mut Unit) {
    let binding = match n.kind() {
        "function_definition" | "class_definition" | "lambda" => return,
        "import_statement" | "import_from_statement" => {
            for mut i in imports(n, src) {
                let root = i.local.split('.').next().unwrap().to_owned();
                // Qualify function-local bindings by declaration site so a
                // package alias cannot leak into siblings or module exports.
                let binding = if !scope.locals.contains_key(&root) && i.local != "*" {
                    Local::Import(i.span.start)
                } else {
                    Local::Opaque
                };
                scope.locals.insert(root, binding);
                i.local = format!("<import@{}>.{}", i.span.start, i.local);
                unit.imports.push(i);
            }
            return;
        }
        "assignment" | "augmented_assignment" | "for_statement" => field(n, "left"),
        "named_expression" => field(n, "name"),
        "as_pattern" | "except_clause" => field(n, "alias"),
        _ => None,
    };
    if let Some(b) = binding {
        // Restrict local instance tracking to a single direct assignment.
        // The graph resolver must still verify the constructor is a class.
        if b.kind() == "identifier"
            && n.kind() == "assignment"
            && !scope.locals.contains_key(text(b, src))
            && let Some(call) = field(n, "right").filter(|r| r.kind() == "call")
            && let Some(ctor) = field(call, "function").filter(|f| f.kind() == "identifier")
            && !scope.locals.contains_key(text(ctor, src))
            && n.parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
                .is_some_and(|p| p.kind() == "function_definition")
        {
            scope.locals.insert(
                text(b, src).into(),
                Local::Instance {
                    class: text(ctor, src).into(),
                    after: n.end_byte(),
                },
            );
        } else {
            bind(b, src, scope);
        }
    }
    let mut cursor = n.walk();
    for child in n.named_children(&mut cursor) {
        gather(child, src, scope, unit);
    }
}

fn usage(n: Node<'_>, kind: &str, src: &str, scope: &Scope, unit: &mut Unit) {
    let mut target = if n.kind() == "attribute"
        && let Some(obj) = field(n, "object").filter(|obj| obj.kind() == "call")
        && let Some(attr) = field(n, "attribute")
    {
        match field(obj, "function")
            .filter(|f| f.kind() == "identifier" && !scope.locals.contains_key(text(*f, src)))
        {
            Some(class) => format!("<instance>.{}.{}", text(class, src), text(attr, src)),
            None => format!("<dynamic>.{}", text(attr, src)),
        }
    } else {
        text(n, src).replace(char::is_whitespace, "")
    };
    let root = target.split('.').next().unwrap();
    if let Some(local) = scope.locals.get(root) {
        target = match (local, target.split_once('.')) {
            (Local::Receiver(class), Some((_, member))) => format!("{class}.{member}"),
            (Local::Instance { class, after }, Some((_, member))) if n.start_byte() >= *after => {
                format!("<instance>.{class}.{member}")
            }
            (Local::Import(id), _) if n.start_byte() > *id => format!("<import@{id}>.{target}"),
            _ if kind == "READS" => return,
            _ => format!("<local>.{target}"),
        };
    }
    unit.uses.push(Usage {
        owner: scope.owner.clone(),
        target,
        kind: kind.into(),
        span: n.into(),
    });
}

fn parameters(
    params: Node<'_>,
    src: &str,
    header: &Scope,
    inner: &mut Scope,
    receiver: Option<&str>,
    unit: &mut Unit,
) {
    let mut cursor = params.walk();
    for (index, p) in params
        .named_children(&mut cursor)
        .filter(|p| !p.is_extra())
        .enumerate()
    {
        let name = match p.kind() {
            "typed_parameter" => p.named_child(0),
            "default_parameter" | "typed_default_parameter" => field(p, "name"),
            _ => Some(p),
        };
        if let Some(name) = name {
            bind(name, src, inner);
            if index == 0
                && let Some(class) = receiver
                && matches!(text(name, src), "self" | "cls")
            {
                inner
                    .locals
                    .insert(text(name, src).into(), Local::Receiver(class.into()));
            }
        }
        for expr in ["type", "value"].into_iter().filter_map(|f| field(p, f)) {
            walk(expr, src, header, unit);
        }
    }
}

fn declaration(n: Node<'_>, src: &str, outer: &Scope, unit: &mut Unit) {
    let def = field(n, "definition").unwrap_or(n);
    let (Some(id), Some(body)) = (field(def, "name"), field(def, "body")) else {
        return;
    };
    let raw = text(id, src);
    let name = if outer.owner.is_empty() {
        raw.into()
    } else {
        format!("{}.{raw}", outer.owner)
    };
    let class = def.kind() == "class_definition";
    let bases = field(def, "superclasses");
    let testcase = bases.is_some_and(|b| {
        let mut cursor = b.walk();
        b.named_children(&mut cursor).any(|base| {
            matches!(
                text(base, src).rsplit('.').next(),
                Some("TestCase" | "IsolatedAsyncioTestCase")
            )
        })
    });
    let test = !class
        && ((outer.owner.is_empty() || (outer.class && outer.owner.starts_with("Test")))
            && raw.starts_with("test_")
            || outer.testcase && raw.starts_with("test"));
    unit.definitions.push(Def {
        name: name.clone(),
        kind: if class {
            "class"
        } else if outer.class {
            "method"
        } else {
            "function"
        }
        .into(),
        signature: src[def.start_byte()..body.start_byte()].trim().into(),
        span: n.into(),
        name_span: id.into(),
        exported: outer.owner.is_empty() && !raw.starts_with('_'),
        test,
        docs: docs(body, src),
        ..Default::default()
    });
    // Headers are evaluated in the enclosing namespace, even when a
    // parameter or a local shadows the same name in the body.
    let header = Scope {
        owner: name.clone(),
        ..outer.clone()
    };
    let mut inner = Scope {
        owner: name,
        class,
        testcase,
        locals: outer.locals.clone(),
    };
    let mut receiver = outer.class.then_some(outer.owner.as_str());
    if n.kind() == "decorated_definition" {
        let mut cursor = n.walk();
        for decorator in n
            .named_children(&mut cursor)
            .filter(|d| d.kind() == "decorator")
        {
            if let Some(expr) = decorator.named_child(0) {
                if text(expr, src) == "staticmethod" {
                    receiver = None;
                }
                if matches!(expr.kind(), "identifier" | "attribute") {
                    usage(expr, "CALLS", src, &header, unit);
                } else {
                    walk(expr, src, &header, unit);
                }
            }
        }
    }
    if let Some(bases) = bases {
        let mut cursor = bases.walk();
        for base in bases.named_children(&mut cursor) {
            if matches!(base.kind(), "identifier" | "attribute") {
                usage(base, "IMPLEMENTS", src, &header, unit);
            } else {
                walk(base, src, &header, unit);
            }
        }
    }
    if let Some(params) = field(def, "parameters") {
        parameters(params, src, &header, &mut inner, receiver, unit);
    }
    if let Some(ret) = field(def, "return_type") {
        walk(ret, src, &header, unit);
    }
    if !class {
        gather(body, src, &mut inner, unit);
    }
    walk(body, src, &inner, unit);
}

fn walk(n: Node<'_>, src: &str, scope: &Scope, unit: &mut Unit) {
    let mut cursor = n.walk();
    match n.kind() {
        "decorated_definition" | "function_definition" | "class_definition" => {
            return declaration(n, src, scope, unit);
        }
        "import_statement" | "import_from_statement" => {
            if scope.owner.is_empty() {
                unit.imports.extend(imports(n, src));
            }
            return;
        }
        "future_import_statement" | "global_statement" | "nonlocal_statement" => return,
        "call" => {
            if let Some(fun) = field(n, "function") {
                usage(fun, "CALLS", src, scope, unit);
                if !matches!(fun.kind(), "identifier" | "attribute") {
                    walk(fun, src, scope, unit);
                } else if let Some(obj) = field(fun, "object")
                    && !matches!(obj.kind(), "identifier" | "attribute")
                {
                    walk(obj, src, scope, unit);
                }
            }
            if let Some(args) = field(n, "arguments") {
                walk(args, src, scope, unit);
            }
            return;
        }
        "lambda" => {
            let mut inner = scope.clone();
            if let Some(params) = field(n, "parameters") {
                parameters(params, src, scope, &mut inner, None, unit);
            }
            if let Some(body) = field(n, "body") {
                walk(body, src, &inner, unit);
            }
            return;
        }
        "list_comprehension"
        | "set_comprehension"
        | "dictionary_comprehension"
        | "generator_expression" => {
            let mut inner = scope.clone();
            for child in n.named_children(&mut cursor) {
                if child.kind() == "for_in_clause" {
                    if let Some(rhs) = field(child, "right") {
                        walk(rhs, src, &inner, unit);
                    }
                    if let Some(lhs) = field(child, "left") {
                        bind(lhs, src, &mut inner);
                    }
                } else if child.kind() == "if_clause" {
                    walk(child, src, &inner, unit);
                }
            }
            if let Some(body) = field(n, "body") {
                walk(body, src, &inner, unit);
            }
            return;
        }
        "assignment" | "augmented_assignment" | "named_expression" | "keyword_argument" => {
            let mut constant = None;
            if scope.owner.is_empty()
                && n.kind() == "assignment"
                && let Some(id) = field(n, "left").filter(|i| i.kind() == "identifier")
            {
                let name = text(id, src);
                if name.chars().any(char::is_uppercase) && !name.chars().any(char::is_lowercase) {
                    unit.definitions.push(Def {
                        name: name.into(),
                        kind: "constant".into(),
                        signature: field(n, "type").map(|t| text(t, src)).unwrap_or("").into(),
                        span: n.into(),
                        name_span: id.into(),
                        exported: !name.starts_with('_'),
                        ..Default::default()
                    });
                    constant = Some(Scope {
                        owner: name.into(),
                        ..scope.clone()
                    });
                }
            }
            for expr in ["type", "right", "value"]
                .into_iter()
                .filter_map(|f| field(n, f))
            {
                walk(expr, src, constant.as_ref().unwrap_or(scope), unit);
            }
            return;
        }
        "identifier" | "attribute" => {
            usage(n, "READS", src, scope, unit);
            if let Some(obj) = field(n, "object")
                && !matches!(obj.kind(), "identifier" | "attribute")
            {
                walk(obj, src, scope, unit);
            }
            return;
        }
        _ => {}
    }
    for child in n.named_children(&mut cursor) {
        walk(child, src, scope, unit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_forms_and_scopes() {
        let src = r#"import pkg.x, pkg.y as y
from ..api import (send as push, receive)
from . import helpers
from .public import *
def outer(push, *args, **kwargs):
    def inner():
        push()
        args()
        kwargs()
        receive()
    inner()
    receive = other
    import pkg.x as y
    y.run()
    return [push() for push in items]
def caller():
    push()
    y.run()
    pkg.x.run()
"#;
        let u = extract("pkg/tests.py", src).unwrap();
        assert!(!u.errors);
        let local = format!("<import@{}>.y", src.find("pkg.x as y").unwrap());
        let local_call = format!("{local}.run");
        assert_eq!(
            u.imports
                .iter()
                .map(|i| (i.module.as_str(), i.imported.as_str(), i.local.as_str()))
                .collect::<Vec<_>>(),
            [
                ("pkg.x", "*", "pkg.x"),
                ("pkg.y", "*", "y"),
                ("..api", "send", "push"),
                ("..api", "receive", "receive"),
                (".", "helpers", "helpers"),
                (".public", "*", "*"),
                ("pkg.x", "*", local.as_str())
            ]
        );
        assert_eq!(
            u.uses
                .iter()
                .filter(|u| u.kind == "CALLS")
                .map(|u| (u.owner.as_str(), u.target.as_str()))
                .collect::<Vec<_>>(),
            [
                ("outer.inner", "<local>.push"),
                ("outer.inner", "<local>.args"),
                ("outer.inner", "<local>.kwargs"),
                ("outer.inner", "<local>.receive"),
                ("outer", "inner"),
                ("outer", local_call.as_str()),
                ("outer", "<local>.push"),
                ("caller", "push"),
                ("caller", "y.run"),
                ("caller", "pkg.x.run")
            ]
        );
    }

    #[test]
    fn decorated_async_class_and_tests() {
        let src = r#"LIMIT: int = make_limit()
class Suite(unittest.TestCase):
    """Ünicode docs."""
    @mark(flag())
    async def testRun(self, value: int = value()):
        """Check it."""
        await self.helper(LIMIT)
    @classmethod
    def helper(cls, size):
        cls.finish()
def test_feature(): pass
class TestWidget:
    def test_load(self): pass
"#;
        let u = extract("test_app.py", src).unwrap();
        assert!(!u.errors);
        let method = &u.definitions[2];
        assert_eq!(method.name, "Suite.testRun");
        assert_eq!(method.kind, "method");
        assert_eq!(
            method.signature,
            "async def testRun(self, value: int = value()):"
        );
        assert_eq!(method.docs, "Check it.");
        assert_eq!(u.definitions[1].docs, "Ünicode docs.");
        assert_eq!(
            &src[method.name_span.start..method.name_span.end],
            "testRun"
        );
        assert_eq!(method.span.line, 4);
        assert_eq!(method.span.end_line, 7);
        assert_eq!(
            u.definitions
                .iter()
                .filter(|d| d.test)
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["Suite.testRun", "test_feature", "TestWidget.test_load"]
        );
        assert_eq!(
            u.uses
                .iter()
                .map(|u| (
                    u.owner.as_str(),
                    u.kind.as_str(),
                    u.target.as_str(),
                    &src[u.span.start..u.span.end]
                ))
                .collect::<Vec<_>>(),
            [
                ("LIMIT", "CALLS", "make_limit", "make_limit"),
                (
                    "Suite",
                    "IMPLEMENTS",
                    "unittest.TestCase",
                    "unittest.TestCase"
                ),
                ("Suite.testRun", "CALLS", "mark", "mark"),
                ("Suite.testRun", "CALLS", "flag", "flag"),
                ("Suite.testRun", "CALLS", "value", "value"),
                ("Suite.testRun", "CALLS", "Suite.helper", "self.helper"),
                ("Suite.testRun", "READS", "LIMIT", "LIMIT"),
                ("Suite.helper", "CALLS", "classmethod", "classmethod"),
                ("Suite.helper", "CALLS", "Suite.finish", "cls.finish")
            ]
        );
    }

    #[test]
    fn malformed_file_keeps_outline() {
        let u = extract("broken.py", "def good(): pass\ndef broken(\n").unwrap();
        assert!(u.errors);
        assert!(u.definitions.iter().any(|d| d.name == "good"));
    }
}
