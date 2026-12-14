use crate::syntax::{Def, Import, Unit, Usage};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Language, Node, Parser};

fn language(path: &str) -> Language {
    if path.ends_with(".tsx") || path.ends_with(".jsx") {
        tree_sitter_typescript::LANGUAGE_TSX.into()
    } else if path.ends_with(".ts") || path.ends_with(".mts") || path.ends_with(".cts") {
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
    } else {
        tree_sitter_javascript::LANGUAGE.into()
    }
}
fn text<'a>(n: Node<'_>, src: &'a str) -> &'a str {
    &src[n.start_byte()..n.end_byte()]
}
fn child<'a>(n: Node<'a>, field: &str) -> Option<Node<'a>> {
    n.child_by_field_name(field)
}
fn named(n: Node<'_>) -> Vec<Node<'_>> {
    (0..n.named_child_count())
        .filter_map(|i| n.named_child(i))
        .collect()
}
fn ident(n: Option<Node<'_>>, src: &str) -> String {
    n.map(|x| text(x, src).to_string()).unwrap_or_default()
}
fn comment_docs(n: Node<'_>, src: &str) -> String {
    let mut prev = n.prev_sibling();
    let mut out = Vec::new();
    while let Some(p) = prev {
        if p.kind() == "comment" {
            out.push(
                text(p, src)
                    .trim()
                    .trim_start_matches("/**")
                    .trim_end_matches("*/")
                    .trim()
                    .to_string(),
            );
            prev = p.prev_sibling();
        } else {
            break;
        }
    }
    out.reverse();
    out.join("\n")
}
#[allow(clippy::too_many_arguments)]
fn def(
    name: String,
    kind: &str,
    n: Node<'_>,
    name_node: Option<Node<'_>>,
    src: &str,
    exported: bool,
    default: bool,
    docs: String,
) -> Def {
    fn find_body(n: Node<'_>) -> Option<Node<'_>> {
        if let Some(body) = child(n, "body") {
            return Some(body);
        }
        if matches!(n.kind(), "statement_block" | "class_body") {
            return Some(n);
        }
        for c in named(n) {
            if let Some(found) = find_body(c) {
                return Some(found);
            }
        }
        None
    }
    let signature = find_body(n)
        .map(|body| src[n.start_byte()..body.start_byte()].trim().to_string())
        .unwrap_or_else(|| text(n, src).trim().to_string());
    Def {
        name,
        kind: kind.into(),
        signature,
        span: n.into(),
        name_span: name_node.unwrap_or(n).into(),
        exported,
        default_export: default,
        test: false,
        docs,
    }
}
fn unwrap_export(mut n: Node<'_>) -> (Node<'_>, bool, bool) {
    let mut ex = false;
    let mut default = false;
    if n.kind() == "export_statement" {
        ex = true;
        default = n
            .child_by_field_name("value")
            .is_some_and(|x| x.kind() == "function_expression")
            || (0..n.child_count())
                .filter_map(|i| n.child(i))
                .any(|x| x.kind() == "default");
        if let Some(d) = n.child_by_field_name("declaration") {
            n = d;
        }
    }
    (n, ex, default)
}
fn walk_defs(n: Node<'_>, src: &str, out: &mut Vec<Def>, owner: &str, inherited_export: bool) {
    let (node, exp, default) = unwrap_export(n);
    let exported = inherited_export || exp;
    match node.kind() {
        // Callback declarations belong to the callback's lexical scope.
        "arrow_function" | "function_expression" => {}
        "function_declaration" | "generator_function_declaration" => {
            let id = child(node, "name");
            let nm = ident(id, src);
            if !nm.is_empty() {
                let q = if owner.is_empty() {
                    nm.clone()
                } else {
                    format!("{owner}.{nm}")
                };
                out.push(def(
                    q,
                    "function",
                    node,
                    id,
                    src,
                    exported,
                    default,
                    comment_docs(n, src),
                ));
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            let id = child(node, "name");
            let nm = ident(id, src);
            if !nm.is_empty() {
                let q = if owner.is_empty() {
                    nm.clone()
                } else {
                    format!("{owner}.{nm}")
                };
                out.push(def(
                    q.clone(),
                    "class",
                    node,
                    id,
                    src,
                    exported,
                    default,
                    comment_docs(n, src),
                ));
                if let Some(body) = child(node, "body") {
                    for c in named(body) {
                        walk_defs(c, src, out, &q, exported);
                    }
                }
            }
        }
        "interface_declaration"
        | "type_alias_declaration"
        | "enum_declaration"
        | "internal_module"
        | "ambient_declaration" => {
            let id = child(node, "name");
            let nm = ident(id, src);
            if !nm.is_empty() {
                let kind = match node.kind() {
                    "interface_declaration" => "interface",
                    "type_alias_declaration" => "type",
                    "enum_declaration" => "enum",
                    _ => "namespace",
                };
                let q = if owner.is_empty() {
                    nm.clone()
                } else {
                    format!("{owner}.{nm}")
                };
                out.push(def(
                    q.clone(),
                    kind,
                    node,
                    id,
                    src,
                    exported,
                    default,
                    comment_docs(n, src),
                ));
                if let Some(body) = child(node, "body") {
                    for c in named(body) {
                        walk_defs(c, src, out, &q, exported);
                    }
                }
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            for d in named(node) {
                if d.kind() == "variable_declarator" {
                    let id = child(d, "name");
                    let nm = ident(id, src);
                    let init = child(d, "value");
                    if !nm.is_empty() {
                        let q = if owner.is_empty() {
                            nm.clone()
                        } else {
                            format!("{owner}.{nm}")
                        };
                        let is_arrow = init.is_some_and(|x| {
                            matches!(x.kind(), "arrow_function" | "function_expression")
                        });
                        if is_arrow {
                            out.push(def(
                                q,
                                "function",
                                d,
                                id,
                                src,
                                exported,
                                default,
                                comment_docs(n, src),
                            ));
                        } else if owner.is_empty() {
                            out.push(def(
                                q,
                                "variable",
                                d,
                                id,
                                src,
                                exported,
                                default,
                                comment_docs(n, src),
                            ));
                        }
                    }
                }
            }
        }
        "method_definition"
        | "abstract_method_signature"
        | "public_field_definition"
        | "method_signature" => {
            let id = child(node, "name").or_else(|| node.named_child(0));
            let nm = ident(id, src);
            if !nm.is_empty() {
                let q = if owner.is_empty() {
                    nm.clone()
                } else {
                    format!("{owner}.{nm}")
                };
                let k = if node.kind().contains("field") {
                    "field"
                } else {
                    "method"
                };
                out.push(def(
                    q,
                    k,
                    node,
                    id,
                    src,
                    exported,
                    default,
                    comment_docs(n, src),
                ));
            }
        }
        _ => {
            for c in named(node) {
                walk_defs(c, src, out, owner, exported);
            }
        }
    }
}

fn add_import(n: Node<'_>, src: &str, out: &mut Vec<Import>) {
    let s = text(n, src);
    let module = n
        .child_by_field_name("source")
        .map(|x| text(x, src).trim_matches(['\'', '"', '`']).to_string())
        .unwrap_or_default();
    if n.kind() == "import_statement" {
        if let Some(clause) = named(n).into_iter().find(|x| x.kind() == "import_clause") {
            if clause.kind() == "import_clause" {
                for c in named(clause) {
                    match c.kind() {
                        "identifier" => out.push(Import {
                            module: module.clone(),
                            imported: "default".into(),
                            local: text(c, src).into(),
                            span: n.into(),
                            ..Default::default()
                        }),
                        "namespace_import" => {
                            let local = ident(c.named_child(0), src);
                            out.push(Import {
                                module: module.clone(),
                                imported: "*".into(),
                                local,
                                span: n.into(),
                                ..Default::default()
                            })
                        }
                        "named_imports" => {
                            for spec in named(c) {
                                if spec.kind() == "import_specifier" {
                                    let orig = ident(child(spec, "name"), src);
                                    let local = child(spec, "alias")
                                        .map(|x| text(x, src).to_string())
                                        .unwrap_or(orig.clone());
                                    out.push(Import {
                                        module: module.clone(),
                                        imported: orig,
                                        local,
                                        span: spec.into(),
                                        ..Default::default()
                                    })
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        } else if !module.is_empty() {
            out.push(Import {
                module,
                span: n.into(),
                ..Default::default()
            });
        }
    } else {
        let star = s.trim_start().starts_with("export *");
        for spec in named(n) {
            if spec.kind() == "export_clause" {
                for x in named(spec) {
                    if x.kind() == "export_specifier" {
                        let orig = ident(child(x, "name"), src);
                        let alias = child(x, "alias")
                            .map(|z| text(z, src).to_string())
                            .unwrap_or(orig.clone());
                        out.push(Import {
                            module: module.clone(),
                            imported: orig,
                            local: alias,
                            reexport: true,
                            span: x.into(),
                        });
                    }
                }
            }
        }
        if star {
            out.push(Import {
                module,
                imported: "*".into(),
                local: "*".into(),
                reexport: true,
                span: n.into(),
            });
        }
    }
}

fn gather_locals(n: Node<'_>, src: &str, locals: &mut HashSet<String>) {
    let binding = match n.kind() {
        "required_parameter" | "optional_parameter" | "rest_pattern" => {
            child(n, "pattern").or_else(|| n.named_child(0))
        }
        "variable_declarator" => child(n, "name"),
        "arrow_function" => child(n, "parameter"),
        "identifier" if n.parent().is_some_and(|p| p.kind() == "formal_parameters") => Some(n),
        _ => None,
    };
    if let Some(p) = binding {
        locals.insert(text(p, src).to_string());
    }
    for c in named(n) {
        if matches!(
            c.kind(),
            "arrow_function" | "function_expression" | "function_declaration"
        ) {
            if c.kind() == "function_declaration"
                && let Some(name) = child(c, "name")
            {
                locals.insert(text(name, src).into());
            }
            continue;
        }
        gather_locals(c, src, locals);
    }
}

// Only descend through explicit suite callbacks. Arbitrary callbacks and hooks
// can contain similar calls without declaring tests in this suite.
fn collect_tests(
    statement: Node<'_>,
    src: &str,
    suite: &str,
    defs: &mut Vec<Def>,
    registrations: &mut HashMap<usize, usize>,
) {
    let call = match statement.kind() {
        "expression_statement" => statement.named_child(0),
        "call_expression" => Some(statement),
        _ => None,
    };
    let Some(call) = call.filter(|c| c.kind() == "call_expression") else {
        return;
    };
    let Some(callee) = child(call, "function") else {
        return;
    };
    let group = match text(callee, src) {
        "describe" | "describe.only" | "describe.skip" => true,
        "it" | "it.only" | "it.skip" | "test" | "test.only" | "test.skip" => false,
        _ => return,
    };
    let Some(args) = child(call, "arguments") else {
        return;
    };
    let mut args = named(args).into_iter().filter(|n| !n.is_extra());
    let (Some(label), Some(callback)) = (args.next(), args.next()) else {
        return;
    };
    if !matches!(callback.kind(), "arrow_function" | "function_expression") {
        return;
    }
    let literal = match label.kind() {
        "string" => true,
        "template_string" => !named(label)
            .iter()
            .any(|n| n.kind() == "template_substitution"),
        _ => false,
    };
    if !literal || label.has_error() {
        return;
    }
    let raw = text(label, src);
    let Some(name) = raw
        .get(1..raw.len().saturating_sub(1))
        .filter(|name| !name.is_empty())
    else {
        return;
    };
    let qualified = if suite.is_empty() {
        name.to_owned()
    } else {
        format!("{suite}.{name}")
    };
    registrations.insert(call.start_byte(), callback.start_byte());
    if group {
        if let Some(body) = child(callback, "body") {
            if body.kind() == "statement_block" {
                for statement in named(body) {
                    collect_tests(statement, src, &qualified, defs, registrations);
                }
            } else {
                collect_tests(body, src, &qualified, defs, registrations);
            }
        }
    } else {
        let mut test = def(
            qualified,
            "test",
            call,
            Some(label),
            src,
            false,
            false,
            String::new(),
        );
        test.test = true;
        defs.push(test);
    }
}

struct Names<'a> {
    registrations: HashMap<usize, usize>,
    owners: HashMap<usize, &'a str>,
    visible: HashSet<&'a str>,
}

#[allow(clippy::collapsible_if)]
fn walk_uses(
    n: Node<'_>,
    src: &str,
    names: &Names<'_>,
    owner: &str,
    inherited: &HashSet<String>,
    uses: &mut Vec<Usage>,
) {
    let kind = n.kind();
    // The callback owns its body. Registration and any extra arguments
    // (e.g. a computed timeout) run in the enclosing scope.
    if kind == "call_expression" && names.registrations.contains_key(&n.start_byte()) {
        if let Some(args) = child(n, "arguments") {
            walk_uses(args, src, names, owner, inherited, uses);
        }
        return;
    }
    let next_owner = names.owners.get(&n.start_byte()).copied().unwrap_or(owner);
    let mut scope;
    let locals = if matches!(
        kind,
        "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "method_signature"
    ) {
        scope = inherited.clone();
        gather_locals(n, src, &mut scope);
        &scope
    } else {
        inherited
    };
    if matches!(kind, "call_expression" | "new_expression") {
        if let Some(f) = child(n, "function").or_else(|| child(n, "constructor")) {
            let mut target = text(f, src).to_string();
            let root = target.split('.').next().unwrap_or(&target);
            if locals.contains(root) {
                target = format!("<local>.{target}");
            }
            uses.push(Usage {
                owner: next_owner.into(),
                target,
                kind: "CALLS".into(),
                span: f.into(),
            });
        }
    }
    if kind == "assignment_expression" {
        if let Some(left) = child(n, "left") {
            let target = text(left, src);
            let root = target.split('.').next().unwrap_or(target);
            if !locals.contains(root) && names.visible.contains(root) {
                uses.push(Usage {
                    owner: next_owner.into(),
                    target: target.into(),
                    kind: "WRITES".into(),
                    span: left.into(),
                });
            }
        }
    }
    if matches!(
        kind,
        "class_heritage" | "extends_clause" | "implements_clause"
    ) {
        for x in named(n) {
            if matches!(
                x.kind(),
                "identifier" | "type_identifier" | "member_expression" | "generic_type"
            ) {
                uses.push(Usage {
                    owner: next_owner.into(),
                    target: text(x, src).into(),
                    kind: if kind == "implements_clause" {
                        "IMPLEMENTS"
                    } else {
                        "REFERENCES"
                    }
                    .into(),
                    span: x.into(),
                });
            }
        }
    }
    if kind == "identifier" {
        let parent = n.parent();
        let declaration = parent.is_some_and(|p| {
            matches!(
                p.kind(),
                "function_declaration"
                    | "class_declaration"
                    | "formal_parameters"
                    | "required_parameter"
                    | "optional_parameter"
                    | "import_clause"
                    | "import_specifier"
                    | "property_signature"
                    | "interface_declaration"
                    | "type_alias_declaration"
                    | "namespace_import"
                    | "export_specifier"
            ) || (p.kind() == "variable_declarator" && child(p, "name") == Some(n))
                || (p.kind() == "assignment_expression" && child(p, "left") == Some(n))
        });
        let property = parent.is_some_and(|p| {
            p.kind() == "member_expression"
                && child(p, "property").is_some_and(|x| x.id() == n.id())
        });
        let callfn = parent.is_some_and(|p| {
            p.kind() == "call_expression" && child(p, "function").is_some_and(|x| x.id() == n.id())
        });
        if !declaration && !property && !callfn {
            let name = text(n, src);
            let is_top = !locals.contains(name) && names.visible.contains(name);
            if is_top {
                uses.push(Usage {
                    owner: next_owner.into(),
                    target: name.into(),
                    kind: "READS".into(),
                    span: n.into(),
                });
            }
        }
    }
    for c in named(n) {
        walk_uses(c, src, names, next_owner, locals, uses);
    }
}

#[allow(clippy::collapsible_if)]
pub fn extract(path: &str, source: &str) -> Result<Unit> {
    let mut parser = Parser::new();
    parser
        .set_language(&language(path))
        .context("loading TypeScript grammar")?;
    let tree = parser.parse(source, None).context("parsing source")?;
    let root = tree.root_node();
    let mut unit = Unit {
        errors: root.has_error(),
        ..Default::default()
    };
    for n in named(root) {
        if matches!(n.kind(), "import_statement" | "export_statement") {
            add_import(n, source, &mut unit.imports);
        }
        walk_defs(n, source, &mut unit.definitions, "", false);
    }
    let mut registrations = HashMap::new();
    for statement in named(root) {
        collect_tests(
            statement,
            source,
            "",
            &mut unit.definitions,
            &mut registrations,
        );
    }
    let names = Names {
        visible: unit
            .definitions
            .iter()
            .filter(|d| !d.test)
            .map(|d| d.name.as_str())
            .chain(
                unit.imports
                    .iter()
                    .filter(|im| !im.reexport)
                    .map(|im| im.local.as_str()),
            )
            .collect(),
        owners: unit
            .definitions
            .iter()
            .map(|d| {
                let start = if d.test {
                    registrations[&d.span.start]
                } else {
                    d.span.start
                };
                (start, d.name.as_str())
            })
            .collect(),
        registrations,
    };
    walk_uses(root, source, &names, "", &HashSet::new(), &mut unit.uses);
    unit.boundaries = crate::boundary::extract(root, source, &unit.definitions);
    Ok(unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_tests_own_only_callback_calls() {
        let src = r#"describe.only("cart", () => {
            const helper = () => prepare();
            beforeEach(() => setup());
            describe('add', function suite() {
                it.only('works', /* case */ async () => { const item = make(); helper(); }, timeout());
            });
            describe.skip('remove', () => test.skip(`works`, function check() { drop(); }));
        });
        test('works', () => standalone());"#;
        for path in ["cases.js", "cases.ts", "cases.tsx"] {
            let unit = extract(path, src).unwrap();
            assert!(!unit.errors);
            let defs = &unit.definitions;
            assert!(defs.iter().all(|d| d.test && !d.exported));
            assert_eq!(
                defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
                ["cart.add.works", "cart.remove.works", "works"]
            );
            assert_eq!(
                &src[defs[0].name_span.start..defs[0].name_span.end],
                "'works'"
            );
            assert_eq!(
                &src[defs[1].span.start..defs[1].span.end],
                "test.skip(`works`, function check() { drop(); })"
            );
            let calls = unit
                .uses
                .iter()
                .filter(|u| u.kind == "CALLS")
                .map(|u| (u.owner.as_str(), u.target.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(
                calls,
                [
                    ("", "prepare"),
                    ("", "beforeEach"),
                    ("", "setup"),
                    ("cart.add.works", "make"),
                    ("cart.add.works", "<local>.helper"),
                    ("", "timeout"),
                    ("cart.remove.works", "drop"),
                    ("works", "standalone"),
                ]
            );
        }
    }

    #[test]
    fn ignores_dynamic_labels_and_unrelated_callbacks() {
        let unit = extract(
            "cases.js",
            r#"
            describe(dynamic, () => it("unknown", () => run()));
            test(`case ${value}`, () => run());
            test('missing');
            it('factory', buildCallback());
            other.test('unrelated', () => run());
            beforeEach(() => it('hook', () => run()));
            describe('empty', () => { function local() {} });
        "#,
        )
        .unwrap();
        assert!(!unit.errors);
        assert!(unit.definitions.is_empty());
        assert!(unit.uses.iter().all(|u| u.owner.is_empty()));
    }
    #[test]
    fn extracts_imports_defs_and_calls() {
        let u=extract("a.ts", "import D, {foo as bar} from 'pkg'; export const run = (x:number) => bar(x); class Cart { checkout(){ run(1); } }").unwrap();
        assert!(u.definitions.iter().any(|d| d.name == "run" && d.exported));
        assert!(u.definitions.iter().any(|d| d.name == "Cart.checkout"));
        assert!(
            u.imports
                .iter()
                .any(|i| i.imported == "foo" && i.local == "bar")
        );
        assert!(
            u.uses
                .iter()
                .any(|x| x.target == "bar" && x.kind == "CALLS")
        );
    }

    #[test]
    fn reexports_tests_namespaces_and_shadowing() {
        let u = extract("x.ts", "export {old as renamed} from 'pkg'; export * from './other'; namespace N { export function f() {} } function top() {} function local(top: number) { top(); } test('works', () => top());").unwrap();
        assert!(u.imports.iter().any(|i| i.reexport
            && i.module == "pkg"
            && i.imported == "old"
            && i.local == "renamed"));
        assert!(u.imports.iter().any(|i| i.reexport && i.imported == "*"));
        assert!(u.definitions.iter().any(|d| d.name == "N.f"));
        assert!(u.definitions.iter().any(|d| d.name == "works" && d.test));
        assert!(u.uses.iter().any(|x| x.target == "<local>.top"));
        assert!(
            u.uses
                .iter()
                .any(|x| x.owner == "works" && x.target == "top")
        );
    }

    #[test]
    fn arrow_signatures_preserve_multiline_header_without_body() {
        let u = extract("a.ts", "export const calculate = (\n  amount: number,\n  tax: number,\n): number => amount + tax;").unwrap();
        let d = u
            .definitions
            .iter()
            .find(|d| d.name == "calculate")
            .unwrap();
        assert!(d.signature.contains("amount: number"));
        assert!(d.signature.contains("tax: number"));
        assert!(!d.signature.contains("amount + tax"));
    }
}
