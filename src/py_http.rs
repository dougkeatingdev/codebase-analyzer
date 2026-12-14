//! Resolve Python client calls from imports and simple local bindings.
mod linking;
mod services;
use crate::external::HttpCall;
use crate::link::{Rule, Values};
use std::collections::HashMap;
use tree_sitter::Node;

use crate::syntax::{Boundary, Def};
type Bindings = HashMap<String, Binding>;

#[derive(Clone, Default)]
enum Base {
    #[default]
    Unset,
    Unknown,
    Literal(String),
}

#[derive(Clone, Default)]
struct Binding {
    path: String,
    factory: bool,
    provenance: Vec<String>,
    base: Base,
    constant: Option<String>,
    // Never promote a bare topic or bucket constant to an HTTP URL.
    resource: Option<String>,
}

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

#[derive(Default)]
struct Sites<'a> {
    imports: Option<&'a Values>,
    rules: &'a [Rule],
    defs: &'a [Def],
    evidence: HashMap<usize, Vec<String>>,
    calls: Vec<HttpCall>,
    services: Vec<crate::external::ServiceCall>,
    routes: Vec<Boundary>,
}

pub(crate) fn extract(root: Node<'_>, source: &str, defs: &[Def]) -> Vec<Boundary> {
    linked(root, source, defs, &Values::new(), &[]).1
}

pub(crate) fn linked(
    root: Node<'_>,
    source: &str,
    defs: &[Def],
    imports: &Values,
    rules: &[Rule],
) -> (Values, Vec<Boundary>) {
    let mut sites = Sites {
        imports: Some(imports),
        rules,
        defs,
        ..Default::default()
    };
    let mut names = Bindings::new();
    visit(root, source, &mut names, &mut sites);
    let exports = linking::exports(root, source, &names);
    sites
        .routes
        .extend(crate::external::boundaries(sites.calls, defs));
    sites
        .routes
        .extend(crate::external::services(sites.services, defs));
    for boundary in &mut sites.routes {
        if let Some(outbound) = &mut boundary.outbound
            && let Some(evidence) = sites.evidence.remove(&boundary.span.start)
        {
            outbound.provenance.extend(evidence);
        }
    }
    sites.routes.sort_by_key(|b| b.span.start);
    (exports, sites.routes)
}

fn argument<'a>(
    call: Node<'a>,
    source: &str,
    mut position: Option<usize>,
    keyword: &str,
) -> Option<Node<'a>> {
    let args = call.child_by_field_name("arguments")?;
    for arg in args.named_children(&mut args.walk()) {
        match arg.kind() {
            "comment" => continue,
            "keyword_argument" => {
                if text(arg.child_by_field_name("name")?, source) == keyword {
                    return arg.child_by_field_name("value");
                }
            }
            "dictionary_splat" | "list_splat" => position = None,
            _ if position == Some(0) => return Some(arg),
            _ => position = position.map(|p| p - 1),
        }
    }
    None
}

fn base_url(node: Node<'_>, source: &str, positional: bool, names: &Bindings) -> Base {
    let Some(args) = node.child_by_field_name("arguments") else {
        return Base::Unknown;
    };
    for arg in args.named_children(&mut args.walk()) {
        let value = match arg.kind() {
            "comment" => continue,
            "dictionary_splat" | "list_splat" => return Base::Unknown,
            "keyword_argument"
                if arg
                    .child_by_field_name("name")
                    .is_some_and(|k| text(k, source) == "base_url") =>
            {
                arg.child_by_field_name("value")
            }
            "keyword_argument" => continue,
            _ if positional => Some(arg),
            _ => continue,
        };
        return value
            .and_then(|n| value_of(n, source, names, 0))
            .map_or(Base::Unknown, Base::Literal);
    }
    Base::Unset
}

fn resolve(node: Node<'_>, source: &str, names: &Bindings) -> Option<Binding> {
    match node.kind() {
        "identifier" => names.get(text(node, source)).cloned(),
        "subscript" => names.get(&linking::subscript(node, source)?).cloned(),
        "attribute" => {
            if let Some(field) = names.get(text(node, source)) {
                return Some(field.clone());
            }
            let mut base = resolve(node.child_by_field_name("object")?, source, names)?;
            if base.factory || base.constant.is_some() || base.resource.is_some() {
                return None;
            }
            base.path.push('.');
            base.path
                .push_str(text(node.child_by_field_name("attribute")?, source));
            Some(base)
        }
        "call" => {
            let ctor = resolve(node.child_by_field_name("function")?, source, names)?;
            if ctor.factory {
                return (node.child_by_field_name("arguments")?.named_child_count() == 0)
                    .then_some(Binding {
                        factory: false,
                        ..ctor
                    });
            }
            if let Some(path) = services::aws_client(&ctor.path, node, source) {
                return Some(Binding {
                    path: path.into(),
                    ..Default::default()
                });
            }
            let mut result = instance(&ctor.path)?;
            result.base = match result.path.as_str() {
                "httpx()" => base_url(node, source, false, names),
                "aiohttp()" => base_url(node, source, true, names),
                _ => Base::Unset,
            };
            if matches!(result.base, Base::Literal(_))
                && let Some(arg) = argument(
                    node,
                    source,
                    (result.path == "aiohttp()").then_some(0),
                    "base_url",
                )
            {
                result.provenance = linking::evidence(arg, source, names);
            }
            Some(result)
        }
        "await" => resolve(node.named_child(0)?, source, names),
        _ => None,
    }
}

fn instance(ctor: &str) -> Option<Binding> {
    if ctor.starts_with("rule:") && !ctor.contains("()") {
        return Some(Binding {
            path: format!("{ctor}()"),
            ..Default::default()
        });
    }
    let path = match ctor {
        "requests.Session" | "requests.session" | "requests.sessions.Session" => "requests()",
        "httpx.Client" | "httpx.AsyncClient" => "httpx()",
        "aiohttp.ClientSession" => "aiohttp()",
        "fastapi.FastAPI" | "fastapi.APIRouter" => "fastapi()",
        "flask.Flask" | "flask.Blueprint" => "flask()",
        _ => services::instance(ctor)?,
    };
    Some(Binding {
        path: path.into(),
        ..Default::default()
    })
}

fn imports(node: Node<'_>, source: &str, names: &mut Bindings, sites: &Sites) {
    for import in crate::python::imports(node, source) {
        let local = import.local.split('.').next().unwrap();
        linking::forget(local, names);
        linking::import(
            &import,
            names,
            sites,
            node.parent().is_some_and(|p| p.kind() == "module"),
        );
        let root = import.module.split('.').next().unwrap();
        if !matches!(
            root,
            "requests" | "httpx" | "aiohttp" | "urllib" | "flask" | "fastapi"
        ) && !services::supported(root)
        {
            continue;
        }
        let path = if import.imported != "*" {
            format!("{}.{}", import.module, import.imported)
        } else if import.module == import.local {
            local.to_owned()
        } else {
            import.module
        };
        names.insert(
            local.to_owned(),
            Binding {
                path,
                ..Default::default()
            },
        );
    }
}

fn unbind(target: Node<'_>, source: &str, names: &mut Bindings) {
    match target.kind() {
        "subscript" => {
            if let Some(obj) = target.child_by_field_name("value") {
                unbind(obj, source, names);
            }
        }
        "identifier" | "as_pattern_target" | "attribute" => {
            linking::forget(text(target, source), names);
        }
        "pattern_list" | "tuple_pattern" | "list_pattern" => {
            for child in target.named_children(&mut target.walk()) {
                unbind(child, source, names);
            }
        }
        "typed_parameter"
        | "default_parameter"
        | "typed_default_parameter"
        | "list_splat_pattern"
        | "dictionary_splat_pattern" => {
            if let Some(name) = target.named_child(0) {
                unbind(name, source, names);
            }
        }
        _ => {}
    }
}

fn parameters(node: Node<'_>, source: &str, names: &Bindings, local: &mut Bindings) {
    if let Some(params) = node.child_by_field_name("parameters") {
        for param in params.named_children(&mut params.walk()) {
            unbind(param, source, local);
            let Some(annotation) = param
                .child_by_field_name("type")
                .and_then(|t| t.named_child(0))
            else {
                continue;
            };
            if let Some(id) = param.named_child(0).filter(|n| n.kind() == "identifier")
                && let Some(ty) = resolve(annotation, source, names)
                && let Some(client) = instance(&ty.path)
            {
                local.insert(text(id, source).to_owned(), client);
            }
        }
    }
}

// A field is usable across methods only when its sole write is a direct
// assignment in __init__. Count other writes even in branches and loops.
fn count_writes(node: Node<'_>, source: &str, writes: &mut HashMap<String, usize>) {
    if matches!(
        node.kind(),
        "class_definition" | "function_definition" | "lambda"
    ) {
        return;
    }
    if matches!(
        node.kind(),
        "assignment"
            | "augmented_assignment"
            | "for_statement"
            | "for_in_clause"
            | "delete_statement"
    ) && let Some(target) = node
        .child_by_field_name("left")
        .or_else(|| node.named_child(0))
    {
        count_target(target, source, writes);
    }
    for child in node.named_children(&mut node.walk()) {
        count_writes(child, source, writes);
    }
}

fn count_target(target: Node<'_>, source: &str, writes: &mut HashMap<String, usize>) {
    match target.kind() {
        "subscript" => {
            if let Some(obj) = target.child_by_field_name("value") {
                count_target(obj, source, writes);
            }
        }
        "attribute" | "identifier" => *writes.entry(text(target, source).into()).or_default() += 1,
        "pattern_list" | "tuple_pattern" | "list_pattern" | "expression_list" => {
            for child in target.named_children(&mut target.walk()) {
                count_target(child, source, writes);
            }
        }
        _ => {}
    }
}

fn class_fields(body: Node<'_>, source: &str, names: &Bindings) -> Bindings {
    let mut writes = HashMap::new();
    for stmt in body.named_children(&mut body.walk()) {
        let def = stmt.child_by_field_name("definition").unwrap_or(stmt);
        if def.kind() == "function_definition"
            && let Some(block) = def.child_by_field_name("body")
        {
            count_writes(block, source, &mut writes);
        }
    }
    let mut fields = Bindings::new();
    for init in body.named_children(&mut body.walk()).filter(|n| {
        n.kind() == "function_definition"
            && n.child_by_field_name("name")
                .is_some_and(|id| text(id, source) == "__init__")
    }) {
        let Some(block) = init.child_by_field_name("body") else {
            continue;
        };
        let mut local = names.clone();
        parameters(init, source, names, &mut local);
        let mut changes = HashMap::new();
        count_writes(block, source, &mut changes);
        local.retain(|name, _| !linking::changed(name, &changes));
        for stmt in block.named_children(&mut block.walk()) {
            let Some(assignment) = stmt
                .named_child(0)
                .filter(|n| stmt.kind() == "expression_statement" && n.kind() == "assignment")
            else {
                continue;
            };
            let Some(key) = assignment
                .child_by_field_name("left")
                .map(|t| text(t, source))
            else {
                continue;
            };
            if changes.get(key) != Some(&1) {
                continue;
            }
            if let Some(binding) = assignment
                .child_by_field_name("right")
                .and_then(|rhs| binding_for(rhs, source, &local))
            {
                if key.starts_with("self.")
                    && writes.get(key) == Some(&1)
                    && binding.path.ends_with("()")
                {
                    fields.insert(key.into(), binding);
                } else if !key.contains('.') {
                    local.insert(key.into(), binding);
                }
            }
        }
    }
    fields
}

fn visit_function(
    node: Node<'_>,
    source: &str,
    names: &Bindings,
    fields: Option<&Bindings>,
    sites: &mut Sites,
) {
    let mut local = names.clone();
    // An assignment anywhere in the function makes the name local, even
    // at an earlier reference. Do not resolve it against an outer binding.
    if let Some(body) = node.child_by_field_name("body") {
        let mut changes = HashMap::new();
        count_writes(body, source, &mut changes);
        local.retain(|key, _| !linking::changed(key, &changes));
    }
    parameters(node, source, names, &mut local);
    if let Some(fields) = fields
        && node
            .child_by_field_name("parameters")
            .and_then(|p| p.named_child(0))
            .is_some_and(|id| text(id, source) == "self")
        && node
            .child_by_field_name("name")
            .is_some_and(|id| text(id, source) != "__init__")
    {
        local.extend(fields.clone());
    }
    for child in node.named_children(&mut node.walk()) {
        visit(child, source, &mut local, sites);
    }
}

fn visit(node: Node<'_>, source: &str, names: &mut Bindings, sites: &mut Sites) {
    match node.kind() {
        "module" => {
            // A function may run after later module assignments. Do not
            // capture a configuration value with competing definitions.
            let mut writes = HashMap::new();
            linking::module_writes(node, source, &mut writes);
            for stmt in node.named_children(&mut node.walk()) {
                if matches!(
                    stmt.kind(),
                    "function_definition" | "class_definition" | "decorated_definition"
                ) {
                    let mut globals = names.clone();
                    globals.retain(|key, _| !linking::unstable(key, &writes));
                    visit(stmt, source, &mut globals, sites);
                    let def = stmt.child_by_field_name("definition").unwrap_or(stmt);
                    if let Some(id) = def.child_by_field_name("name") {
                        unbind(id, source, names);
                        linking::class_config(stmt, source, &globals, names);
                        if let Some(factory) = linking::factory(stmt, source, &globals) {
                            names.insert(text(id, source).into(), factory);
                        }
                    }
                } else {
                    visit(stmt, source, names, sites);
                }
            }
            return;
        }
        "import_statement" | "import_from_statement" => return imports(node, source, names, sites),
        "list_comprehension"
        | "set_comprehension"
        | "dictionary_comprehension"
        | "generator_expression" => {
            // Python evaluates the clauses before the body, despite their source order.
            let mut local = names.clone();
            let body = node.child_by_field_name("body");
            for child in node.named_children(&mut node.walk()) {
                if Some(child) != body {
                    visit(child, source, &mut local, sites);
                }
            }
            if let Some(body) = body {
                visit(body, source, &mut local, sites);
            }
            return;
        }
        "function_definition" | "class_definition" | "lambda" => {
            if let Some(name) = node.child_by_field_name("name") {
                unbind(name, source, names);
            }
            if node.kind() == "class_definition" {
                let Some(body) = node.child_by_field_name("body") else {
                    return;
                };
                let mut outer = names.clone();
                outer.retain(|key, _| !key.starts_with("self."));
                let fields = class_fields(body, source, &outer);
                let mut class = outer.clone();
                for stmt in body.named_children(&mut body.walk()) {
                    let def = stmt.child_by_field_name("definition").unwrap_or(stmt);
                    if def.kind() == "function_definition" {
                        if def != stmt {
                            for decorator in stmt
                                .named_children(&mut stmt.walk())
                                .filter(|n| n.kind() == "decorator")
                            {
                                visit(decorator, source, &mut class, sites);
                            }
                        }
                        visit_function(def, source, &outer, Some(&fields), sites);
                    } else {
                        visit(stmt, source, &mut class, sites);
                    }
                }
            } else {
                visit_function(node, source, names, None, sites);
            }
            return;
        }
        "call" => {
            if let Some(binding) = node
                .child_by_field_name("function")
                .and_then(|f| resolve(f, source, names))
            {
                if let Some(call) = detect(node, source, &binding, names) {
                    let mut evidence = binding.provenance.clone();
                    if call.url.is_some()
                        && let Some(dest) =
                            node.descendant_for_byte_range(call.site.start, call.site.end)
                        && dest != node
                    {
                        evidence.extend(linking::evidence(dest, source, names));
                    }
                    if !evidence.is_empty() {
                        sites.evidence.insert(call.site.start, evidence);
                    }
                    sites.calls.push(call);
                } else if let Some(call) = services::detect(node, source, &binding.path, names) {
                    sites.services.push(call);
                } else if binding.path.starts_with("rule:") {
                    linking::custom(node, source, &binding, names, sites);
                } else if node.parent().is_some_and(|p| p.kind() == "decorator") {
                    route(node, source, &binding.path, &mut sites.routes);
                }
            }
        }
        "delete_statement" => {
            for target in node.named_children(&mut node.walk()) {
                unbind(target, source, names);
            }
            return;
        }
        "if_statement" | "while_statement" | "try_statement" | "match_statement"
        | "for_statement" => {
            let mut writes = HashMap::new();
            count_writes(node, source, &mut writes);
            let mut local = names.clone();
            for child in node.named_children(&mut node.walk()) {
                if matches!(
                    child.kind(),
                    "else_clause" | "elif_clause" | "except_clause" | "finally_clause"
                ) {
                    local = names.clone();
                    local.retain(|key, _| !linking::changed(key, &writes));
                }
                if node.child_by_field_name("left") == Some(child) {
                    unbind(child, source, &mut local);
                }
                visit(child, source, &mut local, sites);
            }
            names.retain(|key, _| !linking::changed(key, &writes));
            return;
        }
        "for_in_clause" => {
            if let Some(target) = node.child_by_field_name("left") {
                unbind(target, source, names);
            }
        }
        _ => {}
    }
    for child in node.named_children(&mut node.walk()) {
        visit(child, source, names, sites);
    }
    // Evaluate the RHS before replacing an existing binding.
    let (target, value) = match node.kind() {
        "assignment" | "augmented_assignment" => (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ),
        "as_pattern" => (node.child_by_field_name("alias"), node.named_child(0)),
        "named_expression" => (
            node.child_by_field_name("name"),
            node.child_by_field_name("value"),
        ),
        _ => return,
    };
    if let Some(target) = target {
        let path = value
            .filter(|_| node.kind() != "augmented_assignment")
            .and_then(|v| {
                binding_for(v, source, names).or_else(|| {
                    let name = text(target, source);
                    if !matches!(
                        name.rsplit('_').next()?,
                        "TOPIC" | "BUCKET" | "CHANNEL" | "TABLE" | "QUEUE"
                    ) && ![
                        "_TOPIC_NAME",
                        "_BUCKET_NAME",
                        "_QUEUE_NAME",
                        "_TABLE_NAME",
                        "ROUTING_KEY",
                    ]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
                    {
                        return None;
                    }
                    let resource = literal(v, source).filter(|s| s.len() <= 255)?;
                    Some(Binding {
                        resource: Some(resource),
                        ..Default::default()
                    })
                })
            });
        unbind(target, source, names);
        if let Some(dict) = value.filter(|v| {
            v.kind() == "dictionary" && target.kind() == "identifier" && node.kind() == "assignment"
        }) {
            linking::dict_config(text(target, source), dict, source, names);
        }
        if let Some(path) = path
            && (matches!(target.kind(), "identifier" | "as_pattern_target")
                || (target.kind() == "attribute" && text(target, source).starts_with("self.")))
        {
            names.insert(text(target, source).to_owned(), path);
        }
    }
}

fn binding_for(node: Node<'_>, source: &str, names: &Bindings) -> Option<Binding> {
    resolve(node, source, names).or_else(|| {
        let constant = value_of(node, source, names, 0)?;
        // Keep only URL-like configuration and known verbs. In particular,
        // never substitute a bare token as a concatenated path component.
        if !constant.starts_with('/')
            && !absolute(&constant)
            && !matches!(
                constant.to_ascii_uppercase().as_str(),
                "GET"
                    | "PUT"
                    | "PATCH"
                    | "POST"
                    | "DELETE"
                    | "HEAD"
                    | "OPTIONS"
                    | "TRACE"
                    | "CONNECT"
            )
        {
            return None;
        }
        Some(Binding {
            provenance: linking::evidence(node, source, names),
            constant: Some(constant),
            ..Default::default()
        })
    })
}

fn absolute(value: &str) -> bool {
    value.starts_with("https://") || value.starts_with("http://")
}

fn value_of(node: Node<'_>, source: &str, names: &Bindings, depth: usize) -> Option<String> {
    if depth >= 12 || node.has_error() {
        return None;
    }
    let nested = |child| value_of(child, source, names, depth + 1);
    match node.kind() {
        "identifier" | "attribute" | "subscript" => resolve(node, source, names)?.constant,
        "parenthesized_expression" => nested(node.named_child(0)?),
        "binary_operator" if text(node.child_by_field_name("operator")?, source) == "+" => {
            let mut left = nested(node.child_by_field_name("left")?)?;
            let right = node.child_by_field_name("right")?;
            let suffix = nested(right)?;
            if right.kind() == "identifier" && !suffix.starts_with('/') {
                return None;
            }
            if left.len() + suffix.len() > 4096 {
                return None;
            }
            left.push_str(&suffix);
            Some(left)
        }
        "string" => string_value(node, source, Some(names)),
        _ => None,
    }
}

fn literal(node: Node<'_>, source: &str) -> Option<String> {
    string_value(node, source, None)
}

fn string_value(node: Node<'_>, source: &str, names: Option<&Bindings>) -> Option<String> {
    if node.kind() != "string" || node.has_error() {
        return None;
    }
    let mut result = String::new();
    for child in node.named_children(&mut node.walk()) {
        match child.kind() {
            "string_start" if !text(child, source).to_ascii_lowercase().contains('b') => {}
            "string_end" => {}
            "string_content" if child.named_child_count() == 0 => {
                result.push_str(text(child, source))
            }
            "interpolation" => {
                // Only an unformatted leading origin can be resolved. Keep
                // all other interpolation values out of the indexed path.
                let origin = names.and_then(|scope| {
                    let expr = child.child_by_field_name("expression")?;
                    if !result.is_empty()
                        || !matches!(expr.kind(), "identifier" | "attribute")
                        || child.named_child_count() != 1
                    {
                        return None;
                    }
                    scope
                        .get(text(expr, source))?
                        .constant
                        .as_deref()
                        .filter(|v| absolute(v) && !v.contains(['?', '#', '{', '}']))
                });
                result.push_str(origin.unwrap_or("{}"));
            }
            _ => return None,
        }
    }
    (result.len() <= 4096).then_some(result)
}

fn route(node: Node<'_>, source: &str, receiver: &str, out: &mut Vec<Boundary>) {
    let Some((framework, action)) = receiver.rsplit_once('.') else {
        return;
    };
    if !matches!(framework, "fastapi()" | "flask()") {
        return;
    }
    let Some(def) = node.parent().and_then(|p| p.parent()) else {
        return;
    };
    if def.parent().is_none_or(|p| p.kind() != "module") {
        return;
    }
    let Some(id) = def
        .child_by_field_name("definition")
        .filter(|n| n.kind() == "function_definition")
        .and_then(|n| n.child_by_field_name("name"))
    else {
        return;
    };
    let Some(args) = node.child_by_field_name("arguments") else {
        return;
    };
    let mut path = None;
    let mut methods = None;
    for arg in args.named_children(&mut args.walk()) {
        match arg.kind() {
            "keyword_argument" => match arg.child_by_field_name("name").map(|k| text(k, source)) {
                Some("path" | "rule") => path = arg.child_by_field_name("value"),
                Some("methods") => methods = arg.child_by_field_name("value"),
                _ => {}
            },
            "dictionary_splat" | "list_splat" => return,
            "comment" => {}
            _ if path.is_none() => path = Some(arg),
            _ => {}
        }
    }
    let Some(site) = path else { return };
    let Some(path) = literal(site, source)
        .filter(|s| s.starts_with('/') && !s.contains(['?', '#', '{', '}', '<', '>']))
    else {
        return;
    };
    let verbs = match (action, methods) {
        ("route" | "api_route", Some(list)) if matches!(list.kind(), "list" | "tuple" | "set") => {
            list.named_children(&mut list.walk())
                .filter_map(|arg| literal(arg, source))
                .collect()
        }
        ("route" | "api_route", None) => vec!["GET".into()],
        (_, None) => vec![action.into()],
        _ => return,
    };
    for method in verbs {
        let method = method.to_ascii_uppercase();
        if matches!(
            method.as_str(),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" | "TRACE"
        ) {
            out.push(Boundary {
                owner: text(id, source).into(),
                kind: "HANDLES".into(),
                contract: format!("{method} {path}"),
                span: site.into(),
                outbound: None,
            });
        }
    }
}

fn detect(node: Node<'_>, source: &str, binding: &Binding, names: &Bindings) -> Option<HttpCall> {
    let (receiver, action) = binding.path.rsplit_once('.')?;
    let client = match receiver {
        "requests" | "requests()" => "requests",
        "httpx" | "httpx()" => "httpx",
        "aiohttp()" => "aiohttp",
        "aiohttp" if action == "request" => "aiohttp",
        "urllib.request" if action == "urlopen" => "urllib.request",
        _ => return None,
    };
    let args = node.child_by_field_name("arguments")?;
    let argument = |index, keyword: &str| argument(node, source, Some(index), keyword);
    let explicit_method = action == "request" || (client == "httpx" && action == "stream");
    let index = usize::from(explicit_method);
    let dest = argument(index, "url").or_else(|| {
        if client == "aiohttp" {
            argument(index, "str_or_url")
        } else {
            None
        }
    });
    let url = dest
        .and_then(|d| value_of(d, source, names, 0))
        .and_then(|url| {
            if url.contains("://") || url.starts_with("//") {
                return Some(url);
            }
            match &binding.base {
                Base::Unset => Some(url),
                Base::Unknown => None,
                Base::Literal(base)
                    if base.contains(['?', '#'])
                        || url.split('/').any(|s| matches!(s, ".." | ".")) =>
                {
                    None
                }
                Base::Literal(base) if client == "aiohttp" && url.starts_with('/') => {
                    let (scheme, rest) = base.split_once("://")?;
                    Some(format!("{scheme}://{}{url}", rest.split('/').next()?))
                }
                Base::Literal(base) => Some(format!(
                    "{}/{}",
                    base.trim_end_matches('/'),
                    url.trim_start_matches('/')
                )),
            }
        });
    let method = match action {
        "get" | "head" | "post" | "put" | "patch" | "delete" | "options" => {
            Some(action.to_ascii_uppercase())
        }
        _ if explicit_method => argument(0, "method")
            .and_then(|m| value_of(m, source, names, 0))
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-'))
            .map(|s| s.to_ascii_uppercase()),
        "urlopen" if client == "urllib.request" => match argument(1, "data") {
            Some(data) if data.kind() == "string" => Some("POST".into()),
            data if url.is_some()
                && data.is_none_or(|d| d.kind() == "none")
                && !args
                    .named_children(&mut args.walk())
                    .any(|a| matches!(a.kind(), "dictionary_splat" | "list_splat")) =>
            {
                Some("GET".into())
            }
            _ => None,
        },
        _ => return None,
    };
    Some(HttpCall {
        client,
        method,
        url,
        site: dest.unwrap_or(node).into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Vec<HttpCall> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        assert!(!tree.root_node().has_error());
        let mut sites = Sites::default();
        visit(tree.root_node(), source, &mut Bindings::new(), &mut sites);
        sites.calls
    }

    #[test]
    fn imported_calls_and_dynamic_arguments() {
        let source = r#"import requests as r
from httpx import request as send
r.get(url=f"https://example.org/{user.secret}/items")
send(method="patch", url=destination)
r.request(verb, "/orders")
r.post(**params)
"#;
        let calls = parse(source);
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].client, "requests");
        assert_eq!(
            calls[0].url.as_deref(),
            Some("https://example.org/{}/items")
        );
        assert_eq!(calls[1].client, "httpx");
        assert_eq!(calls[1].method.as_deref(), Some("PATCH"));
        assert_eq!(calls[1].url, None);
        assert_eq!(
            &source[calls[1].site.start..calls[1].site.end],
            "destination"
        );
        assert_eq!(calls[2].method, None);
        assert_eq!(calls[2].url.as_deref(), Some("/orders"));
        assert_eq!(
            &source[calls[3].site.start..calls[3].site.end],
            "r.post(**params)"
        );
    }

    #[test]
    fn clients_and_context_managers() {
        let calls = parse(
            r#"from aiohttp import ClientSession as Session
import requests, httpx
async def fetch():
    async with Session() as session:
        await session.get("/a")
    client = httpx.AsyncClient()
    await client.post("/b")
    requests.Session().delete("/c")
"#,
        );
        assert_eq!(
            calls.iter().map(|c| c.client).collect::<Vec<_>>(),
            ["aiohttp", "httpx", "requests"]
        );
    }

    #[test]
    fn imported_urlopen() {
        let calls = parse(
            r#"import urllib.request
from urllib.request import urlopen as open_url
urllib.request.urlopen("https://example.org")
open_url("/path", data=b"hello")
open_url(req)
"#,
        );
        assert_eq!(
            calls
                .iter()
                .map(|c| c.method.as_deref())
                .collect::<Vec<_>>(),
            [Some("GET"), Some("POST"), None]
        );
    }

    #[test]
    fn ignores_unproven_and_shadowed_receivers() {
        let calls = parse(
            r#"requests.get("/missing")
import requests
[requests.get("/dict") for requests in mappings]
def handler(requests: dict):
    requests.get("/local")
    cache.post("/unrelated")
requests.get("/real")
requests = cache
requests.get("/cache")
from somewhere import httpx
httpx.post("/other")
"#,
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].url.as_deref(), Some("/real"));
    }

    #[test]
    fn configuration_and_templates_preserve_call_sites() {
        let source = r#"import httpx
ORIGIN = "https://api.example"
BASE = ORIGIN + "/v2"
VERB = "patch"
TOKEN = "privatevalue"
def fetch():
    path = "/items"
    client = httpx.Client(base_url=BASE)
    client.request(VERB, path)
    httpx.get(f"{ORIGIN}/orders/{TOKEN}")
    httpx.get(ORIGIN + "/" + TOKEN)
    httpx.get(f"{ORIGIN!r}/other")
"#;
        let calls = parse(source);
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].method.as_deref(), Some("PATCH"));
        assert_eq!(
            calls[0].url.as_deref(),
            Some("https://api.example/v2/items")
        );
        assert_eq!(&source[calls[0].site.start..calls[0].site.end], "path");
        assert_eq!(
            calls[1].url.as_deref(),
            Some("https://api.example/orders/{}")
        );
        assert_eq!(calls[2].url, None);
        assert_eq!(calls[3].url.as_deref(), Some("{}/other"));
    }

    #[test]
    fn local_and_conditional_configuration_stays_dynamic() {
        let calls = parse(
            r#"import requests, os
ROOT = "https://api.example"
def f(ROOT):
    requests.get(ROOT)
def g():
    ROOT = os.getenv("ROOT")
    requests.get(ROOT)
if condition:
    ROOT = "https://other.example"
requests.get(ROOT)
"#,
        );
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|call| call.url.is_none()));
    }

    #[test]
    fn injected_clients_are_scoped_and_proven_by_imports() {
        let calls = parse(
            r#"import httpx as h
from aiohttp import ClientSession as Session
from requests import Session as Sync
from other import Client
class Service:
    def fetch(self):
        self.client.get("/orders")
        self.api.post("/events")
    def __init__(self, provided: h.AsyncClient):
        self.client = provided
        self.api = h.Client(base_url="https://api.example")
class Other:
    def fetch(self):
        self.client.get("/ignore")
def f(a: Session, b: Sync, bad: Client):
    a.get("/a")
    b.get("/b")
    bad.get("/ignore")
    b = cache
    b.get("/ignore")
"#,
        );
        assert_eq!(
            calls.iter().map(|c| c.client).collect::<Vec<_>>(),
            ["httpx", "httpx", "aiohttp", "requests"]
        );
        assert_eq!(calls[1].url.as_deref(), Some("https://api.example/events"));
    }

    #[test]
    fn competing_field_writes_break_constructor_evidence() {
        let calls = parse(
            r#"import httpx
class Service:
    def __init__(self, provided: httpx.Client):
        self.client = provided
    def fetch(self):
        self.client.get("/ignore")
    def reset(self, cache):
        if cache:
            self.client = cache
"#,
        );
        assert!(calls.is_empty());
    }
}
