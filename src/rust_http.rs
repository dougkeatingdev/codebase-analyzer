//! Candidate request sites. A builder expression alone does not prove a send.
use crate::external::{HttpCall, ServiceCall};
use crate::link::{Fact, Rule, Value, Values, safe_url};
use crate::syntax::{Boundary, Category, Def};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Clone)]
enum Binding {
    Path(String),
    Crate(String),
    Client(&'static str),
    Custom(String),
    Imported(Fact),
    Namespace(Values),
    Local(Fact),
    Literal(String),
    Constant(String),
}
type Names = HashMap<String, Binding>;
#[derive(Default)]
struct Calls<'a> {
    http: Vec<HttpCall>,
    services: Vec<ServiceCall>,
    custom: Vec<Boundary>,
    provenance: HashMap<usize, Vec<String>>,
    defs: &'a [Def],
    rules: &'a [Rule],
    imports: Option<&'a Values>,
    exports: Values,
}

// Only a zero-argument invocation turns a proven factory into a client.
fn fact(node: Node<'_>, src: &str, names: &Names) -> Option<Fact> {
    match node.kind() {
        "reference_expression" => fact(node.child_by_field_name("value")?, src, names),
        "identifier" => match names.get(&src[node.byte_range()])? {
            Binding::Imported(f) | Binding::Local(f) => Some(f.clone()),
            _ => None,
        },
        "scoped_identifier" => {
            let (name, member) = src[node.byte_range()].split_once("::")?;
            let Binding::Namespace(values) = names.get(name)? else {
                return None;
            };
            values.get(&member.replace("::", ".")).cloned()
        }
        "call_expression" => {
            let mut f = fact(node.child_by_field_name("function")?, src, names)?;
            let Value::Client {
                client, factory, ..
            } = &mut f.value
            else {
                return None;
            };
            if !*factory
                || client != "reqwest"
                || !empty_args(node.child_by_field_name("arguments")?)
            {
                return None;
            }
            *factory = false;
            Some(f)
        }
        _ => None,
    }
}
fn empty_args(node: Node<'_>) -> bool {
    node.named_children(&mut node.walk()).all(|n| n.is_extra())
}
// A rule is evidence only when an explicit use declaration introduced the type.
fn imported_path(node: Node<'_>, src: &str, names: &Names) -> Option<String> {
    let root = src[node.byte_range()]
        .trim_start_matches("::")
        .split("::")
        .next()?;
    if !matches!(names.get(root), Some(Binding::Path(_))) {
        return None;
    }
    path(node, src, names)
}
fn configured(ty: Node<'_>, src: &str, names: &Names, rules: &[Rule]) -> Option<Binding> {
    let mut ty = ty;
    while ty.kind() == "reference_type" {
        ty = ty.child_by_field_name("type")?;
    }
    let name = imported_path(nominal(ty)?, src, names)?;
    rules
        .iter()
        .any(|r| name == format!("{}::{}", r.module, r.class))
        .then_some(Binding::Custom(name))
}
fn custom_receiver(node: Node<'_>, src: &str, names: &Names, rules: &[Rule]) -> Option<String> {
    match node.kind() {
        "identifier" | "field_expression" => match names.get(&src[node.byte_range()])? {
            Binding::Custom(name) => Some(name.clone()),
            _ => None,
        },
        "call_expression" => {
            let f = node.child_by_field_name("function")?;
            let name = imported_path(f, src, names)?;
            let ty = name.strip_suffix("::new")?;
            rules
                .iter()
                .any(|r| ty == format!("{}::{}", r.module, r.class))
                .then(|| ty.to_owned())
        }
        _ => None,
    }
}

pub(crate) const CRATES: &[&str] = &[
    "reqwest",
    "ureq",
    "rusqlite",
    "sqlx",
    "aws_sdk_s3",
    "aws_sdk_sqs",
    "aws_sdk_dynamodb",
];

fn initial() -> Names {
    CRATES
        .iter()
        .map(|&s| (s.into(), Binding::Crate(s.into())))
        .collect()
}

fn path(node: Node<'_>, src: &str, names: &Names) -> Option<String> {
    if !matches!(
        node.kind(),
        "identifier" | "scoped_identifier" | "type_identifier" | "scoped_type_identifier"
    ) {
        return None;
    }
    let raw = src[node.byte_range()].trim_start_matches("::");
    let (root, rest) = raw.split_once("::").unwrap_or((raw, ""));
    let (Binding::Path(base) | Binding::Crate(base)) = names.get(root)? else {
        return None;
    };
    Some(if rest.is_empty() {
        base.clone()
    } else {
        format!("{base}::{rest}")
    })
}

fn literal(node: Node<'_>, src: &str, names: &Names) -> Option<String> {
    if let Some(Fact {
        value: Value::Text(text),
        ..
    }) = fact(node, src, names)
    {
        return Some(text);
    }
    match node.kind() {
        "string_literal" | "raw_string_literal" => node
            .named_child(0)
            .filter(|n| n.kind() == "string_content" && node.named_child_count() == 1)
            .map(|n| src[n.byte_range()].to_owned()),
        "identifier" => match names.get(&src[node.byte_range()])? {
            Binding::Literal(v) | Binding::Constant(v) => Some(v.clone()),
            _ => None,
        },
        "reference_expression" => literal(node.child_by_field_name("value")?, src, names),
        _ => None,
    }
}

// Erase lifetimes only. A generic wrapper around a client is not the client.
fn nominal(ty: Node<'_>) -> Option<Node<'_>> {
    if ty.kind() != "generic_type" {
        return Some(ty);
    }
    let args = ty.child_by_field_name("type_arguments")?;
    if !args
        .named_children(&mut args.walk())
        .all(|n| n.kind() == "lifetime" || n.is_extra())
    {
        return None;
    }
    ty.child_by_field_name("type")
}

fn typed(mut ty: Node<'_>, src: &str, names: &Names) -> Option<&'static str> {
    while ty.kind() == "reference_type" {
        ty = ty.child_by_field_name("type")?;
    }
    match path(nominal(ty)?, src, names)?.as_str() {
        "reqwest::Client" | "reqwest::blocking::Client" => Some("reqwest"),
        "rusqlite::Connection"
        | "rusqlite::Transaction"
        | "rusqlite::Statement"
        | "rusqlite::CachedStatement" => Some("rusqlite"),
        "aws_sdk_s3::Client" => Some("aws_sdk_s3"),
        "aws_sdk_sqs::Client" => Some("aws_sdk_sqs"),
        "aws_sdk_dynamodb::Client" => Some("aws_sdk_dynamodb"),
        _ => None,
    }
}

fn client(node: Node<'_>, src: &str, names: &Names) -> Option<&'static str> {
    if let Some(Fact {
        value:
            Value::Client {
                client,
                factory: false,
                ..
            },
        ..
    }) = fact(node, src, names)
        && client == "reqwest"
    {
        return Some("reqwest");
    }
    match node.kind() {
        "identifier" | "field_expression" => match names.get(&src[node.byte_range()])? {
            Binding::Client(c) => Some(c),
            _ => None,
        },
        "try_expression" => client(node.named_child(0)?, src, names),
        "call_expression" => {
            let f = node.child_by_field_name("function")?;
            if f.kind() == "field_expression" {
                let method = &src[f.child_by_field_name("field")?.byte_range()];
                let receiver = client(f.child_by_field_name("value")?, src, names)?;
                return match (receiver, method) {
                    (
                        "rusqlite",
                        "unwrap"
                        | "expect"
                        | "prepare"
                        | "prepare_cached"
                        | "transaction"
                        | "transaction_with_behavior"
                        | "unchecked_transaction",
                    )
                    | ("sqlx", "bind") => Some(receiver),
                    _ => None,
                };
            }
            match path(f, src, names)?.as_str() {
                "reqwest::Client::new" | "reqwest::blocking::Client::new" => Some("reqwest"),
                "aws_sdk_s3::Client::new" => Some("aws_sdk_s3"),
                "aws_sdk_sqs::Client::new" => Some("aws_sdk_sqs"),
                "aws_sdk_dynamodb::Client::new" => Some("aws_sdk_dynamodb"),
                "rusqlite::Connection::open"
                | "rusqlite::Connection::open_in_memory"
                | "rusqlite::Connection::open_with_flags" => Some("rusqlite"),
                "sqlx::query" | "sqlx::query_as" | "sqlx::query_scalar" => Some("sqlx"),
                _ => None,
            }
        }
        _ => None,
    }
}

// Follow only the fluent chain rooted at this exact operation.
fn resource(mut node: Node<'_>, key: &str, src: &str, names: &Names) -> Option<String> {
    let mut found = None;
    while let Some(field) = node.parent().filter(|p| p.kind() == "field_expression") {
        let call = field.parent().filter(|p| p.kind() == "call_expression")?;
        let method = &src[field.child_by_field_name("field")?.byte_range()];
        if matches!(
            (key, method),
            ("Bucket", "bucket")
                | ("QueueName", "queue_name")
                | ("QueueUrl", "queue_url")
                | ("TableName", "table_name")
        ) {
            if found.is_some() {
                return None;
            }
            let args = call.child_by_field_name("arguments")?;
            let raw = literal(
                args.named_children(&mut args.walk())
                    .find(|a| !a.is_extra())?,
                src,
                names,
            )?;
            found = Some(raw);
        }
        node = call;
    }
    found
}

fn sqlx_verb(mut node: Node<'_>, src: &str, names: &Names) -> Option<String> {
    while node.kind() == "call_expression" {
        let f = node.child_by_field_name("function")?;
        if f.kind() == "field_expression"
            && &src[f.child_by_field_name("field")?.byte_range()] == "bind"
        {
            node = f.child_by_field_name("value")?;
        } else {
            return match path(f, src, names)?.as_str() {
                "sqlx::query" | "sqlx::query_as" | "sqlx::query_scalar" => {
                    crate::external::sql_verb(node, src)
                }
                _ => None,
            };
        }
    }
    None
}

fn detect(node: Node<'_>, src: &str, names: &Names, out: &mut Calls) -> Option<()> {
    let f = node.child_by_field_name("function")?;
    let mut provenance = Vec::new();
    if f.kind() == "field_expression" {
        let receiver = f.child_by_field_name("value")?;
        if let Some(name) = custom_receiver(receiver, src, names, out.rules) {
            let method = &src[f.child_by_field_name("field")?.byte_range()];
            for rule in out
                .rules
                .iter()
                .filter(|r| r.method == method && name == format!("{}::{}", r.module, r.class))
            {
                let args = node.child_by_field_name("arguments")?;
                let dest = rule.target_argument.and_then(|index| {
                    args.named_children(&mut args.walk())
                        .filter(|n| !n.is_extra())
                        .nth(index)
                });
                let target = dest.and_then(|d| literal(d, src, names));
                if let Some(mut boundary) = rule.boundary(out.defs, node.into(), target) {
                    if let Some(fact) = dest.and_then(|d| fact(d, src, names))
                        && let Some(o) = &mut boundary.outbound
                    {
                        o.provenance.extend(fact.provenance);
                    }
                    out.custom.push(boundary);
                }
            }
            return Some(());
        }
        if let Some(c) = fact(receiver, src, names) {
            provenance = c.provenance;
        }
    }
    let full;
    let (lib, method) = if f.kind() == "field_expression" {
        (
            client(f.child_by_field_name("value")?, src, names)?,
            &src[f.child_by_field_name("field")?.byte_range()],
        )
    } else {
        full = path(f, src, names)?;
        match full.as_str() {
            "reqwest::get" | "reqwest::blocking::get" => ("reqwest", "get"),
            _ if full.starts_with("rusqlite::Connection::") => {
                let op = full.strip_prefix("rusqlite::Connection::")?;
                if !matches!(op, "open" | "open_in_memory" | "open_with_flags") {
                    return None;
                }
                ("rusqlite", op)
            }
            _ => ("ureq", full.strip_prefix("ureq::")?),
        }
    };
    let (category, target) = match (lib, method) {
        ("reqwest" | "ureq", "get" | "head" | "post" | "put" | "patch" | "delete" | "options") => {
            let args = node.child_by_field_name("arguments")?;
            let dest = args
                .named_children(&mut args.walk())
                .find(|a| !a.is_extra())?;
            if let Some(url) = fact(dest, src, names) {
                provenance.extend(url.provenance);
            }
            if !provenance.is_empty() {
                out.provenance.insert(dest.start_byte(), provenance);
            }
            out.http.push(HttpCall {
                client: lib,
                method: Some(method.to_ascii_uppercase()),
                url: literal(dest, src, names),
                site: dest.into(),
            });
            return Some(());
        }
        (
            "rusqlite",
            "open" | "open_in_memory" | "open_with_flags" | "query_row" | "execute"
            | "execute_batch" | "prepare" | "prepare_cached" | "query" | "query_map"
            | "query_and_then" | "exists" | "insert",
        )
        | ("sqlx", "execute" | "fetch" | "fetch_one" | "fetch_all" | "fetch_optional") => {
            (Category::Database, None)
        }
        ("aws_sdk_s3", "list_buckets") => (Category::Cloud, None),
        _ => {
            let (category, key) =
                crate::external::aws_operation(lib.strip_prefix("aws_sdk_")?, method)?;
            (category, resource(node, key, src, names))
        }
    };
    out.services.push(ServiceCall {
        sql_verb: match lib {
            "rusqlite"
                if matches!(
                    method,
                    "query_row" | "execute" | "execute_batch" | "prepare" | "prepare_cached"
                ) =>
            {
                crate::external::sql_verb(node, src)
            }
            "sqlx" => sqlx_verb(f.child_by_field_name("value")?, src, names),
            _ => None,
        },
        client: lib,
        category,
        operation: method.into(),
        resource: target,
        site: f.into(),
    });
    Some(())
}

fn shadow(n: Node<'_>, src: &str, names: &mut Names) {
    if matches!(n.kind(), "identifier" | "shorthand_field_identifier") {
        names.remove(&src[n.byte_range()]);
    } else {
        for c in n.named_children(&mut n.walk()) {
            shadow(c, src, names);
        }
    }
}

// Items are visible throughout their block, including before their declaration.
fn items(n: Node<'_>, src: &str, names: &mut Names, out: &mut Calls) {
    let mut seen = HashSet::new();
    let mut bind = |name: String, value: Option<Binding>| {
        names.remove(&name);
        if seen.insert(name.clone())
            && let Some(v) = value
        {
            names.insert(name, v);
        }
    };
    for item in n.named_children(&mut n.walk()) {
        if item.kind() == "use_declaration"
            && let Some(arg) = item.child_by_field_name("argument")
        {
            let mut leaves = Vec::new();
            crate::rust::flatten_use(arg, src, &mut leaves);
            for (module, member, name) in leaves {
                let qualified = if module.is_empty() {
                    member
                } else {
                    format!("{module}::{member}")
                };
                let known = CRATES.contains(&qualified.split("::").next().unwrap_or(""));
                let custom = out.rules.iter().any(|r| {
                    qualified == format!("{}::{}", r.module, r.class) || qualified == r.module
                });
                let imported =
                    out.imports
                        .filter(|_| n.kind() == "source_file")
                        .and_then(|values| {
                            if let Some(f) = values.get(&name) {
                                return Some(Binding::Imported(f.clone()));
                            }
                            let prefix = format!("{name}.");
                            let members = values
                                .iter()
                                .filter_map(|(k, v)| {
                                    Some((k.strip_prefix(&prefix)?.to_owned(), v.clone()))
                                })
                                .collect::<Values>();
                            (!members.is_empty()).then_some(Binding::Namespace(members))
                        });
                bind(
                    name,
                    imported.or_else(|| (known || custom).then_some(Binding::Path(qualified))),
                );
            }
        } else if matches!(
            item.kind(),
            "mod_item"
                | "struct_item"
                | "function_item"
                | "enum_item"
                | "type_item"
                | "const_item"
                | "static_item"
        ) && let Some(id) = item.child_by_field_name("name")
        {
            let value = if item.kind() == "const_item" {
                item.child_by_field_name("value")
                    .and_then(|v| literal(v, src, &Names::new()))
                    .map(Binding::Constant)
            } else {
                None
            };
            bind(src[id.byte_range()].into(), value);
        }
    }
}

fn impl_fields(n: Node<'_>, src: &str, names: &mut Names, rules: &[Rule]) -> Option<()> {
    let ty = nominal(n.child_by_field_name("type")?)?;
    if ty.kind() != "type_identifier" {
        return None;
    }
    let scope = n.parent()?;
    let mut structs = scope
        .named_children(&mut scope.walk())
        .filter(|s| {
            s.kind() == "struct_item"
                && s.child_by_field_name("name")
                    .is_some_and(|id| src[id.byte_range()] == src[ty.byte_range()])
        })
        .collect::<Vec<_>>();
    if structs.len() != 1 {
        return None;
    }
    let body = structs.pop()?.child_by_field_name("body")?;
    let mut seen = HashSet::new();
    for field in body.named_children(&mut body.walk()) {
        if let Some(id) = field.child_by_field_name("name") {
            let key = format!("self.{}", &src[id.byte_range()]);
            if !seen.insert(key.clone()) {
                names.remove(&key);
            } else if let Some(c) = field.child_by_field_name("type").and_then(|t| {
                typed(t, src, names)
                    .map(Binding::Client)
                    .or_else(|| configured(t, src, names, rules))
            }) {
                names.insert(key, c);
            }
        }
    }
    Some(())
}

fn visit(n: Node<'_>, src: &str, names: &mut Names, out: &mut Calls) {
    match n.kind() {
        "source_file" | "block" | "declaration_list" => {
            let mut local = names.clone();
            items(n, src, &mut local, out);
            if n.kind() == "source_file" && out.imports.is_some() {
                exports(n, src, &mut local, out);
            }
            for item in n.named_children(&mut n.walk()) {
                visit(item, src, &mut local, out);
            }
            return;
        }
        "mod_item" | "impl_item" => {
            let mut local = if n.kind() == "mod_item" {
                initial()
            } else {
                names.clone()
            };
            if n.kind() == "impl_item" {
                impl_fields(n, src, &mut local, out.rules);
            }
            if let Some(body) = n.child_by_field_name("body") {
                visit(body, src, &mut local, out);
            }
            return;
        }
        "function_item" | "closure_expression" => {
            let mut local = names.clone();
            if let Some(types) = n.child_by_field_name("type_parameters") {
                for param in types.named_children(&mut types.walk()) {
                    if let Some(id) = param.child_by_field_name("name") {
                        local.remove(&src[id.byte_range()]);
                    }
                }
            }
            if let Some(params) = n.child_by_field_name("parameters") {
                if n.kind() == "function_item" {
                    let has_self = params
                        .named_child(0)
                        .is_some_and(|p| p.kind() == "self_parameter");
                    local.retain(|k, v| {
                        matches!(
                            v,
                            Binding::Path(_)
                                | Binding::Crate(_)
                                | Binding::Constant(_)
                                | Binding::Imported(_)
                                | Binding::Namespace(_)
                        ) || (has_self && k.starts_with("self."))
                    });
                }
                for p in params.named_children(&mut params.walk()) {
                    let id = p.child_by_field_name("pattern").unwrap_or(p);
                    shadow(id, src, &mut local);
                    if id.kind() == "identifier"
                        && let Some(c) = p.child_by_field_name("type").and_then(|t| {
                            typed(t, src, &local)
                                .map(Binding::Client)
                                .or_else(|| configured(t, src, &local, out.rules))
                        })
                    {
                        local.insert(src[id.byte_range()].into(), c);
                    }
                }
            }
            if let Some(body) = n.child_by_field_name("body") {
                visit(body, src, &mut local, out);
            }
            return;
        }
        "match_arm" | "for_expression" | "if_expression" | "while_expression" => {
            let mut local = names.clone();
            for child in n.named_children(&mut n.walk()) {
                if Some(child) == n.child_by_field_name("pattern") {
                    shadow(child, src, &mut local);
                } else if Some(child) == n.child_by_field_name("alternative")
                    || Some(child) == n.child_by_field_name("value") && n.kind() == "for_expression"
                {
                    visit(child, src, names, out);
                } else {
                    visit(child, src, &mut local, out);
                }
            }
            return;
        }
        "let_condition" => {
            if let Some(value) = n.child_by_field_name("value") {
                visit(value, src, names, out);
            }
            if let Some(id) = n.child_by_field_name("pattern") {
                shadow(id, src, names);
            }
            return;
        }
        "let_declaration" => {
            let value = n.child_by_field_name("value");
            if let Some(v) = value {
                visit(v, src, names, out);
            }
            if let Some(id) = n.child_by_field_name("pattern") {
                let binding = value.and_then(|v| {
                    fact(v, src, names)
                        .map(Binding::Local)
                        .or_else(|| custom_receiver(v, src, names, out.rules).map(Binding::Custom))
                        .or_else(|| client(v, src, names).map(Binding::Client))
                        .or_else(|| literal(v, src, names).map(Binding::Literal))
                });
                shadow(id, src, names);
                // Statements often require a mutable receiver. A later
                // assignment erases the binding, even for typed clients.
                if id.kind() == "identifier"
                    && let Some(b) = binding
                    && (matches!(
                        b,
                        Binding::Client(_)
                            | Binding::Custom(_)
                            | Binding::Local(Fact {
                                value: Value::Client { .. },
                                ..
                            })
                    ) || !n
                        .named_children(&mut n.walk())
                        .any(|c| c.kind() == "mutable_specifier"))
                {
                    names.insert(src[id.byte_range()].into(), b);
                }
            }
            return;
        }
        "assignment_expression" => {
            if let Some(lhs) = n.child_by_field_name("left") {
                names.remove(&src[lhs.byte_range()]);
            }
        }
        "call_expression" => {
            detect(n, src, names, out);
        }
        _ => {}
    }
    for child in n.named_children(&mut n.walk()) {
        visit(child, src, names, out);
    }
}

pub(crate) fn extract(root: Node<'_>, src: &str) -> (Vec<HttpCall>, Vec<ServiceCall>) {
    let mut out = Calls::default();
    visit(root, src, &mut initial(), &mut out);
    (out.http, out.services)
}

fn factory(item: Node<'_>, src: &str, names: &Names) -> Option<Fact> {
    if !empty_args(item.child_by_field_name("parameters")?)
        || typed(item.child_by_field_name("return_type")?, src, names)? != "reqwest"
        || item.child_by_field_name("type_parameters").is_some()
        || item
            .named_children(&mut item.walk())
            .any(|n| n.kind() == "function_modifiers")
    {
        return None;
    }
    let body = item.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut children = body.named_children(&mut cursor).filter(|n| !n.is_extra());
    let mut expr = children.next()?;
    if children.next().is_some() {
        return None;
    }
    if expr.kind() == "expression_statement" {
        expr = expr
            .named_child(0)
            .filter(|n| n.kind() == "return_expression")?;
    }
    if expr.kind() == "return_expression" {
        expr = expr.named_child(0)?;
    }
    if expr.kind() != "call_expression"
        || !empty_args(expr.child_by_field_name("arguments")?)
        || client(expr, src, names)? != "reqwest"
    {
        return None;
    }
    Some(Fact {
        value: Value::Client {
            client: "reqwest".into(),
            base: None,
            factory: true,
        },
        provenance: fact(expr, src, names)
            .map(|f| f.provenance)
            .unwrap_or_default(),
    })
}

fn exports(root: Node<'_>, src: &str, names: &mut Names, out: &mut Calls) {
    let mut counts = HashMap::new();
    for item in root.named_children(&mut root.walk()) {
        if let Some(id) = item.child_by_field_name("name") {
            *counts.entry(&src[id.byte_range()]).or_insert(0) += 1;
        }
    }
    for item in root.named_children(&mut root.walk()) {
        let Some(id) = item.child_by_field_name("name") else {
            continue;
        };
        let name = &src[id.byte_range()];
        if counts[name] != 1 {
            continue;
        }
        let value = match item.kind() {
            "const_item" => item.child_by_field_name("value").and_then(|v| {
                let text = safe_url(&literal(v, src, names)?)?;
                Some(Fact {
                    value: Value::Text(text),
                    provenance: fact(v, src, names)
                        .map(|f| f.provenance)
                        .unwrap_or_default(),
                })
            }),
            "function_item" => factory(item, src, names),
            _ => None,
        };
        if let Some(value) = value {
            if item
                .named_children(&mut item.walk())
                .any(|n| n.kind() == "visibility_modifier")
            {
                out.exports.insert(name.into(), value.clone());
            }
            names.insert(name.into(), Binding::Imported(value));
        }
    }
}

pub(crate) fn linked(
    root: Node<'_>,
    source: &str,
    defs: &[Def],
    imports: &Values,
    rules: &[Rule],
) -> (Values, Vec<Boundary>) {
    if root.has_error() {
        return Default::default();
    }
    let mut out = Calls {
        defs,
        rules,
        imports: Some(imports),
        ..Default::default()
    };
    visit(root, source, &mut initial(), &mut out);
    let mut result = crate::external::boundaries(out.http, defs);
    for boundary in &mut result {
        if let Some(o) = &mut boundary.outbound
            && let Some(p) = out.provenance.remove(&boundary.span.start)
        {
            o.provenance = p;
        }
    }
    result.extend(crate::external::services(out.services, defs));
    result.extend(out.custom);
    result.sort_by_key(|b| b.span.start);
    (out.exports, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust;

    fn analyze(src: &str, imports: &Values, rules: &[Rule]) -> (Values, Vec<Boundary>) {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(src, None).unwrap();
        assert!(!tree.root_node().has_error());
        linked(tree.root_node(), src, &[], imports, rules)
    }

    #[test]
    fn imported_constants_and_factories_preserve_sources() {
        let (mut values, _) = analyze(
            r#"
            use reqwest::Client as Http;
            pub const BASE:&str="https://user:secret@EXAMPLE.test/api?token=secret";
            const LOCAL:&str="/private";
            pub const TOKEN:&str="secret";
            pub fn build()->Http { Http::new() }
            pub fn uncertain()->Http { if flag { Http::new() } else { other() } }
        "#,
            &Values::new(),
            &[],
        );
        assert_eq!(values.len(), 2);
        assert_eq!(
            values["BASE"].value,
            Value::Text("https://example.test/api".into())
        );
        for (name, f) in &mut values {
            f.provenance.push(format!("config.rs#{name}"));
        }
        let imports = Values::from([
            ("cfg.BASE".into(), values["BASE"].clone()),
            ("make".into(), values["build"].clone()),
        ]);
        let (exports, calls) = analyze(
            r#"
            use crate::config as cfg;
            use crate::config::build as make;
            pub const ALIAS:&str=cfg::BASE;
            fn run(){
                let http=make();
                let url=ALIAS;
                http.get(url);
                make().post(cfg::BASE);
                let make=unknown;
                make().get(ALIAS);
            }
        "#,
            &imports,
            &[],
        );
        assert_eq!(exports["ALIAS"], values["BASE"]);
        assert_eq!(calls.len(), 2);
        for call in calls {
            let o = call.outbound.unwrap();
            assert_eq!(o.target.as_deref(), Some("https://example.test/api"));
            assert_eq!(o.provenance, ["config.rs#build", "config.rs#BASE"]);
        }
    }

    #[test]
    fn rules_require_imported_type_and_exact_method() {
        let rule = Rule {
            module: "vendor::queue".into(),
            class: "Publisher".into(),
            method: "publish".into(),
            category: Category::Queue,
            target_argument: Some(1),
            client: Some("acme".into()),
            http_method: None,
        };
        let (_, calls) = analyze(
            r#"
            use vendor::queue::Publisher as Bus;
            use other::Publisher;
            struct Api { publisher: Bus }
            impl Api { fn run(&self) { self.publisher.publish("secret","jobs"); } }
            fn send(bus:&Bus, fake:&Publisher){
                bus.publish("secret",dynamic());
                Bus::new().publish("secret","alerts");
                let queue=Bus::new();
                queue.publish("secret","events");
                queue.other("secret","ignore");
                fake.publish("secret","ignore");
                let bus=unknown();
                bus.publish("secret","ignore");
            }
        "#,
            &Values::new(),
            &[rule],
        );
        assert_eq!(
            calls
                .iter()
                .map(|b| b.outbound.as_ref().unwrap().target.as_deref())
                .collect::<Vec<_>>(),
            [Some("jobs"), None, Some("alerts"), Some("events")]
        );
        assert!(!format!("{calls:?}").contains("secret"));
    }

    #[test]
    fn typed_clients_and_constants_are_lexical() {
        let src = r#"
use reqwest::Client as Http;
struct Api { http: Http }
struct Cache { http: Local }
impl Api { fn run(&self) { self.http.get(URL); } }
impl Cache { fn run(&self) { self.http.get(URL); } }
const URL: &str = "https://example.test/api";
fn run(http: &Http) {
    if let Some(http)=cache() { http.get(URL); }
    for http in caches { http.get(URL); }
    match cache() { Some(http)=>http.get(URL), _=>() };
    let dest = URL;
    http.post(dest);
    { let dest=load(); ureq::get(dest); }
    ureq::get(dest);
    let http=cache(); http.get(URL);
    let mut changing="https://ignore"; ureq::get(changing);
}
mod child { fn run(http:&Http) { http.post(URL); } }
fn generic<Http>(http:&Http) { http.post(URL); }
"#;
        let u = rust::extract("main.rs", src).unwrap();
        assert!(!u.errors);
        assert_eq!(
            u.boundaries
                .iter()
                .map(|b| b.contract.as_str())
                .collect::<Vec<_>>(),
            [
                "GET https://example.test/api",
                "POST https://example.test/api",
                "",
                "GET https://example.test/api",
                ""
            ]
        );
    }

    #[test]
    fn sqlite_transactions_and_prepared_statements_keep_provenance() {
        let src = r#"
use rusqlite::{Connection,Transaction};
struct Reader<'a>{db:&'a Connection}
impl Reader<'_>{
    fn load(&self){
        let mut stmt=self.db.prepare("SECRET")?;
        stmt.query_map([], f)?;
        stmt=other;
        stmt.query_map([],f);
    }
}
fn persist(tx:&Transaction<'_>){
    tx.execute("SECRET", [])?;
    let mut insert=tx.prepare_cached("SECRET")?;
    insert.execute([])?;
}
fn ignore(db:Other<'_>) { db.prepare("SECRET"); }
"#;
        let unit = rust::extract("store.rs", src).unwrap();
        assert!(!unit.errors);
        let ops = unit
            .boundaries
            .iter()
            .map(|b| b.outbound.as_ref().unwrap().operation.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ops,
            [
                "prepare",
                "query_map",
                "execute",
                "prepare_cached",
                "execute"
            ]
        );
    }

    #[test]
    fn services_require_provenance_and_omit_sensitive_arguments() {
        let src = r#"
use aws_sdk_s3::Client as S3;
use rusqlite::Connection as Db;
fn run(s3: &S3, queue: aws_sdk_sqs::Client, fake: Other) {
    let db=Db::open("secret.db")?;
    db.execute("secret SQL", []);
    sqlx::query("secret SQL").bind("secret").fetch_one(pool);
    s3.put_object().bucket("public").key("secret").send();
    queue.send_message().queue_url("https://sqs.example/123456789012/orders?token=secret").message_body("secret").send();
    aws_sdk_dynamodb::Client::new(config).get_item().table_name("users").key("secret",value).send();
    fake.execute("secret"); fake.put_object();
    let queue=fake; queue.send_message();
}
"#;
        let u = rust::extract("main.rs", src).unwrap();
        assert!(!u.errors);
        let calls = u
            .boundaries
            .iter()
            .map(|b| b.outbound.as_ref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            calls
                .iter()
                .map(|c| (c.operation.as_deref().unwrap(), c.target.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("open", None),
                ("execute", None),
                ("fetch_one", None),
                ("put_object", Some("public")),
                ("send_message", Some("orders")),
                ("get_item", Some("users"))
            ]
        );
        assert!(!format!("{calls:?}").contains("secret"));
    }
    #[test]
    fn clients_and_builders_require_provenance() {
        let src = r##"use reqwest::{blocking::Client as Http, get as download};
fn run() {
    let client=Http::new();
    client.post("https://example.test/order").send();
    download(url);
    ureq::get(r#"https://example.test/"#).call();
    reqwest::blocking::get("https://example.test/status");
    reqwest::Client::new().delete("https://example.test/remove");
    let client = cache();
    client.get("/ignore");
}
fn unrelated(download: fn()) { download(); other.get("/ignore"); }
"##;
        let u = rust::extract("main.rs", src).unwrap();
        assert!(!u.errors);
        assert_eq!(
            u.boundaries
                .iter()
                .map(|b| b.contract.as_str())
                .collect::<Vec<_>>(),
            [
                "POST https://example.test/order",
                "",
                "GET https://example.test/",
                "GET https://example.test/status",
                "DELETE https://example.test/remove"
            ]
        );
        assert!(u.boundaries.iter().all(|b| b.owner == "run"));
    }
}
