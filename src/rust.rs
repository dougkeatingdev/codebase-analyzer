use crate::syntax::{Def, Import, Span, Unit, Usage};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

pub fn extract(path: &str, source: &str) -> anyhow::Result<Unit> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow::anyhow!("Rust parse failed for {path}"))?;
    let mut unit = Unit {
        errors: tree.root_node().has_error(),
        ..Unit::default()
    };
    walk(tree.root_node(), source, "", &mut unit, &mut parser, 0);
    if !unit.errors
        && crate::rust_http::CRATES
            .iter()
            .any(|&lib| source.contains(lib))
    {
        let (http, services) = crate::rust_http::extract(tree.root_node(), source);
        unit.boundaries = crate::external::boundaries(http, &unit.definitions);
        unit.boundaries
            .extend(crate::external::services(services, &unit.definitions));
        unit.boundaries.sort_by_key(|item| item.span.start);
    }
    if !unit.errors && unit.uses.iter().any(|u| u.target.starts_with("self.")) {
        resolve_field_calls(tree.root_node(), source, &mut unit);
    }
    Ok(unit)
}

// Only file-level impls have an unambiguous scope here. The extractor currently
// gives nested impls the same owner name as their file-level counterparts.
fn resolve_field_calls(root: Node<'_>, source: &str, unit: &mut Unit) {
    let mut counts = HashMap::new();
    for d in &unit.definitions {
        *counts.entry(d.name.as_str()).or_insert(0usize) += 1;
    }
    let unique = |name: &str| counts.get(name) == Some(&1);
    let mut structs = HashSet::new();
    let mut fields = HashMap::new();
    let mut methods = HashSet::new();
    let mut cursor = root.walk();
    for item in root.named_children(&mut cursor) {
        if field(item, "type_parameters").is_some() {
            continue;
        }
        match item.kind() {
            "struct_item" => {
                let Some(name) = field(item, "name")
                    .map(|n| txt(n, source))
                    .filter(|n| unique(n))
                else {
                    continue;
                };
                structs.insert(name);
                if let Some(body) = field(item, "body") {
                    let mut c = body.walk();
                    for f in body.named_children(&mut c) {
                        if f.kind() == "field_declaration"
                            && let Some(member) = field(f, "name")
                        {
                            let ty = field(f, "type")
                                .filter(|t| t.kind() == "type_identifier")
                                .map(|t| txt(t, source));
                            fields
                                .entry((name, txt(member, source)))
                                .and_modify(|t| *t = None)
                                .or_insert(ty);
                        }
                    }
                }
            }
            "impl_item" if field(item, "trait").is_none() => {
                let Some(ty) = field(item, "type").filter(|t| t.kind() == "type_identifier") else {
                    continue;
                };
                let Some(body) = field(item, "body") else {
                    continue;
                };
                let mut c = body.walk();
                for f in body.named_children(&mut c) {
                    if f.kind() == "function_item"
                        && let Some(name) = field(f, "name")
                        && let Some(params) = field(f, "parameters")
                        && params
                            .named_child(0)
                            .is_some_and(|p| p.kind() == "self_parameter")
                    {
                        methods.insert(qualify(txt(ty, source), txt(name, source)));
                    }
                }
            }
            _ => {}
        }
    }
    for call in &mut unit.uses {
        if call.kind != "CALLS" || !methods.contains(&call.owner) || !unique(&call.owner) {
            continue;
        }
        let Some((owner, _)) = call.owner.split_once('.') else {
            continue;
        };
        if !structs.contains(owner) || !call.target.starts_with("self.") {
            continue;
        }
        // Normalized paths like self::inner::render also contain dots.
        if let Some(fun) = root.named_descendant_for_byte_range(call.span.start, call.span.end)
            && fun.kind() == "field_expression"
            && let Some(receiver) = field(fun, "value")
            && receiver.kind() == "field_expression"
            && field(receiver, "value").is_some_and(|v| v.kind() == "self")
            && let Some(member) = field(receiver, "field")
            && let Some(method) = field(fun, "field")
            && let Some(Some(ty)) = fields.get(&(owner, txt(member, source)))
            && structs.contains(ty)
        {
            let target = qualify(ty, txt(method, source));
            if methods.contains(&target) && unique(&target) {
                call.target = target;
            }
        }
    }
}

fn txt<'a>(n: Node<'_>, s: &'a str) -> &'a str {
    &s[n.start_byte()..n.end_byte()]
}
fn span(n: Node<'_>) -> Span {
    n.into()
}
fn field<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.child_by_field_name(name)
}

fn walk(n: Node<'_>, source: &str, owner: &str, u: &mut Unit, parser: &mut Parser, depth: usize) {
    let mut current_owner = owner.to_string();
    match n.kind() {
        "function_item" | "function_signature_item" => {
            if let Some(nn) = field(n, "name") {
                let name = qualify(owner, txt(nn, source));
                let kind = if n.kind() == "function_signature_item" {
                    "method_signature"
                } else if owner.is_empty() {
                    "function"
                } else {
                    "method"
                };
                let end = field(n, "body").map_or(n.end_byte(), |body| body.start_byte());
                let signature = source[n.start_byte()..end].trim().to_owned();
                u.definitions.push(Def {
                    name: name.clone(),
                    kind: kind.into(),
                    signature,
                    span: span(n),
                    name_span: span(nn),
                    exported: has_pub(n, source),
                    default_export: false,
                    test: n.kind() == "function_item" && has_test_attr(n, source),
                    docs: preceding_docs(n, source),
                });
                current_owner = name;
            }
        }
        "struct_item" | "enum_item" | "union_item" | "type_item" | "trait_item" | "mod_item"
        | "const_item" | "static_item" | "macro_definition" => {
            if let Some(nn) = field(n, "name") {
                let raw = txt(nn, source);
                let name = qualify(owner, raw);
                let kind = match n.kind() {
                    "struct_item" => "struct",
                    "enum_item" => "enum",
                    "union_item" => "union",
                    "type_item" => "type",
                    "trait_item" => "trait",
                    "mod_item" => "module",
                    "const_item" => "constant",
                    "static_item" => "static",
                    _ => "macro",
                };
                u.definitions.push(Def {
                    name: name.clone(),
                    kind: kind.into(),
                    signature: n
                        .child_by_field_name("type")
                        .map(|x| txt(x, source).to_string())
                        .unwrap_or_default(),
                    span: span(n),
                    name_span: span(nn),
                    exported: has_pub(n, source),
                    default_export: false,
                    test: false,
                    docs: preceding_docs(n, source),
                });
                if n.kind() == "mod_item" && field(n, "body").is_none() {
                    u.imports.push(Import {
                        module: qualify_module(owner, raw),
                        imported: "*".into(),
                        local: raw.into(),
                        reexport: false,
                        span: span(n),
                    });
                }
                current_owner = name;
            }
        }
        "use_declaration" => parse_use(n, source, u),
        "macro_invocation" => {
            assertion_calls(n, source, owner, u, parser, depth);
            return;
        }
        "call_expression" => {
            if let Some(fun) = field(n, "function") {
                u.uses.push(Usage {
                    owner: owner.into(),
                    target: expr_name(fun, source),
                    kind: "CALLS".into(),
                    span: span(fun),
                });
            }
        }
        "impl_item" => {
            let target = field(n, "type")
                .map(|x| expr_name(x, source))
                .unwrap_or_default();
            if !target.is_empty() {
                if let Some(protocol) = field(n, "trait") {
                    u.uses.push(Usage {
                        owner: target.clone(),
                        target: expr_name(protocol, source),
                        kind: "IMPLEMENTS".into(),
                        span: span(protocol),
                    });
                }
                current_owner = target;
            }
        }
        _ => {}
    }
    let mut c = n.walk();
    for child in n.children(&mut c) {
        walk(child, source, &current_owner, u, parser, depth);
    }
}

fn assertion_calls(
    n: Node<'_>,
    source: &str,
    owner: &str,
    u: &mut Unit,
    parser: &mut Parser,
    depth: usize,
) {
    // Bound repeated parsing of deeply nested token trees.
    if depth >= 16 || n.has_error() {
        return;
    }
    let Some(path) = field(n, "macro") else {
        return;
    };
    let path = txt(path, source).trim_start_matches("::");
    let name = path
        .strip_prefix("std::")
        .or_else(|| path.strip_prefix("core::"))
        .unwrap_or(path);
    let prefix = match name {
        "assert" | "assert_eq" | "assert_ne" | "debug_assert" | "debug_assert_eq"
        | "debug_assert_ne" => "fn f(){f(",
        "matches" => "fn f(){match ",
        _ => return,
    };
    let mut cursor = n.walk();
    let Some(args) = n
        .named_children(&mut cursor)
        .find(|x| x.kind() == "token_tree")
    else {
        return;
    };
    let start = args.start_byte() + 1;
    let body = &source[start..args.end_byte() - 1];
    // Parse expression syntax only. Replacing the separator with one byte
    // keeps guards aligned and prevents tuple patterns from becoming calls.
    let fragment = if name == "matches" {
        let mut cursor = args.walk();
        let Some(comma) = args.children(&mut cursor).find(|x| x.kind() == ",") else {
            return;
        };
        let i = comma.start_byte() - start;
        format!(
            "{prefix}{}{{{}\n=> ()}}}}",
            &body[..i],
            body[i + 1..].trim_end().trim_end_matches(',')
        )
    } else {
        format!("{prefix}{body});}}")
    };
    let Some(tree) = parser.parse(&fragment, None) else {
        return;
    };
    if tree.root_node().has_error() {
        return;
    }
    let Some(block) = tree
        .root_node()
        .named_child(0)
        .and_then(|f| field(f, "body"))
    else {
        return;
    };
    let mut parsed = Unit::default();
    walk(block, &fragment, owner, &mut parsed, parser, depth + 1);
    for mut usage in parsed.uses {
        if usage.kind != "CALLS" || usage.span.start < prefix.len() {
            continue;
        }
        usage.span.start = start + (usage.span.start - prefix.len());
        usage.span.end = start + (usage.span.end - prefix.len());
        usage.span.line += args.start_position().row;
        usage.span.end_line += args.start_position().row;
        u.uses.push(usage);
    }
}

fn qualify(owner: &str, name: &str) -> String {
    if owner.is_empty() {
        name.into()
    } else {
        format!("{owner}.{name}")
    }
}
fn qualify_module(owner: &str, name: &str) -> String {
    if owner.is_empty() {
        format!("crate::{name}")
    } else {
        format!("{owner}::{name}")
    }
}
fn has_pub(n: Node<'_>, s: &str) -> bool {
    let mut w = n.walk();
    n.children(&mut w)
        .any(|c| c.kind() == "visibility_modifier" && txt(c, s).starts_with("pub"))
}
fn has_test_attr(n: Node<'_>, s: &str) -> bool {
    let mut sibling = n.prev_sibling();
    while let Some(a) = sibling {
        if a.kind() == "attribute_item"
            && let Some(path) = a.named_child(0).and_then(|attr| attr.named_child(0))
            && txt(field(path, "name").unwrap_or(path), s) == "test"
        {
            return true;
        }
        if !matches!(
            a.kind(),
            "attribute_item" | "line_comment" | "block_comment"
        ) {
            break;
        }
        sibling = a.prev_sibling();
    }
    false
}
fn preceding_docs(n: Node<'_>, s: &str) -> String {
    let mut lines = Vec::new();
    let mut prev = n.prev_named_sibling();
    while let Some(p) = prev {
        let raw = txt(p, s);
        match p.kind() {
            "attribute_item" => {}
            "line_comment" if raw.starts_with("///") && !raw.starts_with("////") => {
                lines.push(raw[3..].trim());
            }
            _ => break,
        }
        prev = p.prev_named_sibling();
    }
    // Weight the prose at the start of the docs. Examples can contain
    // unrelated API names, long listings and repeated import paths.
    let mut docs = String::new();
    for line in lines
        .into_iter()
        .rev()
        .take_while(|line| !line.starts_with("```"))
    {
        if docs.len() + line.len() + 1 > 2048 {
            break;
        }
        if !docs.is_empty() {
            docs.push('\n');
        }
        docs.push_str(line);
    }
    docs.trim_end().to_owned()
}
fn expr_name(n: Node<'_>, s: &str) -> String {
    match n.kind() {
        "identifier" | "self" => txt(n, s).into(),
        "scoped_identifier" => txt(n, s).replace("::", "."),
        "field_expression" => {
            let base = field(n, "value")
                .map(|x| expr_name(x, s))
                .unwrap_or_default();
            let f = field(n, "field").map(|x| txt(x, s)).unwrap_or("");
            if base.is_empty() {
                f.into()
            } else {
                format!("{base}.{f}")
            }
        }
        "generic_function" => field(n, "function")
            .map(|x| expr_name(x, s))
            .unwrap_or_else(|| txt(n, s).into()),
        _ => txt(n, s).trim().replace("::", "."),
    }
}

fn parse_use(n: Node<'_>, s: &str, u: &mut Unit) {
    let mut leaves = Vec::new();
    if let Some(arg) = field(n, "argument") {
        flatten_use(arg, s, &mut leaves);
    }
    for (module, imported, local) in leaves {
        // Parent names for an inline module are already visible through
        // lexical lookup. A file-level wildcard here would incorrectly
        // import the parent *file* into all functions in this file.
        if module == "super"
            && imported == "*"
            && n.parent().is_some_and(|p| p.kind() == "declaration_list")
        {
            continue;
        }
        u.imports.push(Import {
            module,
            imported,
            local,
            reexport: has_pub(n, s),
            span: span(n),
        });
    }
}
pub(crate) fn flatten_use(n: Node<'_>, s: &str, out: &mut Vec<(String, String, String)>) {
    match n.kind() {
        "use_as_clause" => {
            if let Some(path) = n.named_child(0) {
                let full = txt(path, s).replace("::", ".");
                let (m, i) = full.rsplit_once('.').unwrap_or(("", full.as_str()));
                let local = n.named_child(1).map(|x| txt(x, s)).unwrap_or(i);
                out.push((m.replace('.', "::"), i.into(), local.into()));
            }
        }
        "scoped_use_list" => {
            let path = n
                .named_child(0)
                .map(|x| txt(x, s).to_string())
                .unwrap_or_default();
            if let Some(list) = n.named_child(1) {
                let mut c = list.walk();
                for item in list.named_children(&mut c) {
                    flatten_prefixed_use(item, s, &path, out);
                }
            }
        }
        "use_list" => {
            let mut c = n.walk();
            for x in n.named_children(&mut c) {
                flatten_use(x, s, out);
            }
        }
        "use_wildcard" => out.push((
            n.named_child(0).map(|x| txt(x, s)).unwrap_or("").into(),
            "*".into(),
            "*".into(),
        )),
        _ => {
            let path = txt(n, s);
            let (m, i) = path.rsplit_once("::").unwrap_or(("", path));
            out.push((m.into(), i.into(), i.into()));
        }
    }
}

fn flatten_prefixed_use(
    n: Node<'_>,
    s: &str,
    prefix: &str,
    out: &mut Vec<(String, String, String)>,
) {
    match n.kind() {
        "use_as_clause" | "use_wildcard" | "scoped_identifier" | "identifier" => {
            let start = out.len();
            flatten_use(n, s, out);
            for (module, _, _) in &mut out[start..] {
                *module = if module.is_empty() {
                    prefix.to_owned()
                } else {
                    format!("{prefix}::{module}")
                };
            }
        }
        "scoped_use_list" => {
            let path = n
                .named_child(0)
                .map(|x| format!("{prefix}::{}", txt(x, s)))
                .unwrap_or_else(|| prefix.into());
            if let Some(list) = n.named_child(1) {
                let mut c = list.walk();
                for item in list.named_children(&mut c) {
                    flatten_prefixed_use(item, s, &path, out);
                }
            }
        }
        _ => flatten_use(n, s, out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recognizes_only_test_attribute_paths() {
        let source = r#"#[cfg(test)] mod tests {
            #[cfg(test)] fn helper() {}
            #[contest] #[doc = "test"] fn other() {}
            #[tokio::test(flavor = "current_thread")] /* doc */ async fn check() {}
            #[test] fn plain() {}
        }"#;
        let u = extract("x.rs", source).unwrap();
        assert_eq!(
            u.definitions
                .iter()
                .filter(|d| d.test)
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["tests.check", "tests.plain"]
        );
    }

    #[test]
    fn assertion_calls_preserve_original_spans() {
        let source = r#"mod tests {
    fn check() {
        std::assert_eq!(
            "λ fake()", /* bogus() */ outer(inner()),
            "{}", note()
        );
        debug_assert!(matches!(
            fetch(), Some(x) if valid(x)
        ));
        assert_ne!(custom!(hidden()), real());
        user::assert!(hidden());
    }
}"#;
        let u = extract("x.rs", source).unwrap();
        let calls = u
            .uses
            .iter()
            .map(|usage| {
                assert_eq!(usage.owner, "tests.check");
                let s = usage.span;
                assert_eq!(&source[s.start..s.end], usage.target);
                assert_eq!(s.line, s.end_line);
                (usage.target.as_str(), s.line)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            calls,
            [
                ("outer", 4),
                ("inner", 4),
                ("note", 5),
                ("fetch", 8),
                ("valid", 8),
                ("real", 10)
            ]
        );
    }

    #[test]
    fn assertion_recursion_is_bounded() {
        let source = format!(
            "fn check() {{ {}deep(){}; assert!(ok()); }}",
            "assert!(".repeat(32),
            ")".repeat(32)
        );
        let u = extract("x.rs", &source).unwrap();
        assert_eq!(u.uses.len(), 1);
        assert_eq!(u.uses[0].target, "ok");
    }
    #[test]
    fn extracts_rust_definitions_calls_and_imports() {
        let u=extract("x.rs", "use crate::pricing::{net as calc, Tax};\n#[test]\nfn test_cart() { let x = Foo::new(); calc(x); }\nstruct Cart;\nimpl Cart { pub fn checkout(&self) { helper(); } }\ntrait Paid {}\nmod inner;").unwrap();
        assert!(
            u.definitions
                .iter()
                .any(|d| d.name == "test_cart" && d.test)
        );
        assert!(u.definitions.iter().any(|d| d.name == "Cart.checkout"));
        assert!(u.definitions.iter().any(|d| d.name == "Paid"));
        assert!(u.uses.iter().any(|x| x.target == "Foo.new"));
        assert!(
            u.imports
                .iter()
                .any(|i| i.module == "crate::pricing" && i.imported == "net" && i.local == "calc")
        );
        assert!(u.imports.iter().any(|i| i.module == "crate::inner"));
    }
}
