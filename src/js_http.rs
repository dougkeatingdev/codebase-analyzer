//! Identify HTTP clients through lexical bindings, without evaluating JavaScript.
mod linked;
mod services;
use crate::external::{HttpCall, ServiceCall};
use crate::link::Values;
pub(crate) use linked::linked;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(n.named_child(0), Node::next_named_sibling)
        .filter(|c| c.kind() != "comment")
}

fn ancestors(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(Some(n), Node::parent)
}

fn function(n: Node<'_>) -> bool {
    matches!(
        n.kind(),
        "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "arrow_function"
            | "method_definition"
    )
}

fn scope(n: Node<'_>, var: bool) -> usize {
    ancestors(n)
        .skip(1)
        .find(|p| {
            function(*p)
                || p.kind() == "program"
                || (!var
                    && matches!(
                        p.kind(),
                        "statement_block"
                            | "for_statement"
                            | "for_in_statement"
                            | "catch_clause"
                            | "switch_body"
                    ))
        })
        .map_or(0, |p| p.id())
}

fn literal(n: Node<'_>, src: &str) -> Option<String> {
    if n.has_error() || !matches!(n.kind(), "string" | "template_string") {
        return None;
    }
    let mut value = String::new();
    for part in children(n) {
        match part.kind() {
            "string_fragment" => value.push_str(&src[part.byte_range()]),
            "template_substitution" => value.push_str("{}"),
            _ => return None,
        }
    }
    Some(value)
}

#[derive(Clone, Copy)]
enum Binding<'a> {
    Local,
    Parameter(Node<'a>),
    Import(&'a str, &'a str),
    Value(Node<'a>, &'a str),
}

struct Client<'a> {
    name: &'static str,
    member: &'a str,
    base: Option<Node<'a>>,
    linked_base: Option<String>,
}

impl<'a> Client<'a> {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            member: "",
            base: None,
            linked_base: None,
        }
    }

    fn select(mut self, member: &'a str) -> Option<Self> {
        if !member.is_empty() && member != "default" {
            if !self.member.is_empty() {
                return None;
            }
            self.member = member;
        }
        Some(self)
    }
}

struct Context<'a> {
    src: &'a str,
    imports: &'a Values,
    trace: std::cell::RefCell<Vec<String>>,
    imported_types: HashMap<(usize, &'a str), (&'a str, &'a str)>,
    bindings: HashMap<(usize, &'a str), Binding<'a>>,
    axios_types: HashMap<(usize, &'a str), bool>,
    fields: HashMap<(usize, &'a str), Option<Node<'a>>>,
    mutated: HashSet<usize>,
    writes: Vec<Node<'a>>,
    reassigned: HashMap<(usize, &'a str, &'a str), usize>,
    calls: Vec<Node<'a>>,
}

impl<'a> Context<'a> {
    fn text(&self, n: Node<'a>) -> &'a str {
        &self.src[n.byte_range()]
    }

    fn bind(&mut self, scope: usize, pattern: Node<'a>, value: Binding<'a>) {
        let field = |name| pattern.child_by_field_name(name);
        match pattern.kind() {
            "identifier" | "type_identifier" | "shorthand_property_identifier_pattern" => {
                self.bindings.insert((scope, self.text(pattern)), value);
            }
            "object_pattern" => {
                for item in children(pattern) {
                    let key = item.child_by_field_name("key").unwrap_or(item);
                    let binding = match value {
                        Binding::Value(v, "") => Binding::Value(v, self.text(key)),
                        _ => Binding::Local,
                    };
                    self.bind(
                        scope,
                        item.child_by_field_name("value").unwrap_or(item),
                        binding,
                    );
                }
            }
            "required_parameter" | "optional_parameter" => {
                if let Some(id) = field("pattern") {
                    let annotation = field("type").and_then(|t| t.named_child(0));
                    self.bind(
                        scope,
                        id,
                        annotation.map_or(Binding::Local, Binding::Parameter),
                    );
                    if children(pattern)
                        .any(|p| matches!(p.kind(), "accessibility_modifier" | "override_modifier"))
                        || (0..pattern.child_count())
                            .any(|i| pattern.child(i).is_some_and(|c| c.kind() == "readonly"))
                    {
                        self.record_field(id, Some(id));
                    }
                }
            }
            "formal_parameters" | "rest_pattern" | "array_pattern" => {
                for item in children(pattern) {
                    self.bind(scope, item, Binding::Local);
                }
            }
            _ => {
                if let Some(p) = field("pattern").or_else(|| field("left")) {
                    self.bind(scope, p, Binding::Local);
                }
            }
        }
    }

    // A nested ordinary function has its own this. Arrows inherit their receiver.
    fn receiver(n: Node<'a>) -> Option<(usize, Node<'a>)> {
        let owner = ancestors(n).find(|p| {
            (function(*p) && p.kind() != "arrow_function")
                || matches!(p.kind(), "public_field_definition" | "field_definition")
        })?;
        let body = owner.parent()?;
        (body.kind() == "class_body"
            && !(0..owner.child_count())
                .any(|i| owner.child(i).is_some_and(|c| c.kind() == "static")))
        .then_some((body.id(), owner))
    }

    fn record_field(&mut self, id: Node<'a>, value: Option<Node<'a>>) {
        if let Some((class, _)) = Self::receiver(id) {
            self.fields
                .entry((class, self.text(id)))
                .and_modify(|v| *v = None)
                .or_insert(value);
        }
    }

    fn gather(&mut self, n: Node<'a>) {
        let field = |name| n.child_by_field_name(name);
        if (function(n) || n.kind() == "catch_clause")
            && let Some(p) = field("parameters").or_else(|| field("parameter"))
        {
            self.bind(n.id(), p, Binding::Local);
        }
        match n.kind() {
            "import_statement" => {
                let type_only = n.child(1).is_some_and(|t| t.kind() == "type");
                let Some(module) = field("source") else {
                    return;
                };
                let module = self.text(module).trim_matches(['\'', '"']);
                let scope = scope(n, false);
                for part in children(n)
                    .filter(|p| p.kind() == "import_clause")
                    .flat_map(children)
                {
                    match part.kind() {
                        "identifier" if !type_only => {
                            self.bind(scope, part, Binding::Import(module, ""))
                        }
                        "namespace_import" if !type_only => {
                            if let Some(id) = part.named_child(0) {
                                self.bind(scope, id, Binding::Import(module, ""));
                            }
                        }
                        "named_imports" => {
                            for spec in children(part) {
                                if let Some(name) = spec.child_by_field_name("name") {
                                    let alias = spec.child_by_field_name("alias").unwrap_or(name);
                                    self.imported_types.insert(
                                        (scope, self.text(alias)),
                                        (module, self.text(name)),
                                    );
                                    if module == "axios" && self.text(name) == "AxiosInstance" {
                                        self.axios_types.insert((scope, self.text(alias)), true);
                                        continue;
                                    }
                                    if type_only
                                        || spec.child(0).is_some_and(|t| t.kind() == "type")
                                    {
                                        continue;
                                    }
                                    self.bind(
                                        scope,
                                        alias,
                                        Binding::Import(module, self.text(name)),
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "interface_declaration" | "type_alias_declaration" | "type_parameter" => {
                if let Some(name) = field("name") {
                    let owner = if n.kind() == "type_parameter" {
                        n.parent().and_then(|p| p.parent()).map_or(0, |p| p.id())
                    } else {
                        scope(n, false)
                    };
                    self.axios_types.insert((owner, self.text(name)), false);
                }
            }
            "public_field_definition" | "field_definition" => {
                if let (Some(id), Some(value)) =
                    (field("name").or_else(|| field("property")), field("value"))
                {
                    self.record_field(id, Some(value));
                }
            }
            "variable_declarator" => {
                if let Some(id) = field("name") {
                    let var = n
                        .parent()
                        .is_some_and(|p| p.kind() == "variable_declaration");
                    self.bind(
                        scope(n, var),
                        id,
                        field("value").map_or(Binding::Local, |v| Binding::Value(v, "")),
                    );
                }
            }
            "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "function_expression"
            | "generator_function" => {
                if let Some(id) = field("name") {
                    let local = matches!(n.kind(), "function_expression" | "generator_function");
                    self.bind(
                        if local { n.id() } else { scope(n, false) },
                        id,
                        Binding::Local,
                    );
                }
            }
            "for_in_statement" => {
                if let Some(left) = field("left") {
                    self.bind(n.id(), left, Binding::Local);
                }
            }
            "assignment_expression" | "augmented_assignment_expression" => {
                if let Some(left) = field("left") {
                    self.writes.push(left);
                    if left
                        .child_by_field_name("object")
                        .is_some_and(|o| o.kind() == "this")
                        && let Some(id) = left.child_by_field_name("property")
                    {
                        let init = n.kind() == "assignment_expression"
                            && Self::receiver(id).is_some_and(|(_, m)| {
                                m.child_by_field_name("name")
                                    .is_some_and(|name| self.text(name) == "constructor")
                                    && n.parent().and_then(|p| p.parent())
                                        == m.child_by_field_name("body")
                            });
                        self.record_field(id, field("right").filter(|_| init));
                    }
                }
            }
            "update_expression" | "unary_expression"
                if n.kind() == "update_expression" || self.text(n).starts_with("delete") =>
            {
                if let Some(arg) = field("argument") {
                    self.writes.push(arg);
                }
            }
            "call_expression" => self.calls.push(n),
            _ => {}
        }
        for c in children(n) {
            self.gather(c);
        }
    }

    fn lookup(&self, id: Node<'a>) -> Option<(usize, &'a str)> {
        let name = self.text(id);
        ancestors(id)
            .map(|p| (p.id(), name))
            .find(|key| self.bindings.contains_key(key))
    }

    fn changed(&self, id: Node<'a>, member: &str) -> bool {
        if self.reassigned.is_empty() {
            return false;
        }
        let (scope, name) = self.lookup(id).unwrap_or((0, self.text(id)));
        self.reassigned
            .get(&(scope, name, member))
            .is_some_and(|&pos| pos <= id.start_byte())
    }

    fn module(name: &str) -> Option<Client<'a>> {
        Some(Client::new(match name {
            "node:http" | "http" => "http",
            "node:https" | "https" => "https",
            "axios" => "axios",
            "undici" => "undici",
            "node-fetch" => "node-fetch",
            _ => return None,
        }))
    }

    fn resolve(&self, n: Node<'a>, depth: usize) -> Option<Client<'a>> {
        // Bound work for long chains of aliases and nested member expressions.
        if depth > 8 {
            return None;
        }
        if let Some(client) = self.imported_client(n) {
            return Some(client);
        }
        let field = |name| n.child_by_field_name(name);
        match n.kind() {
            "identifier" if self.changed(n, "") => None,
            "identifier" => match self.lookup(n).map(|key| self.bindings[&key]) {
                Some(Binding::Parameter(ty))
                    if ty.kind() == "type_identifier"
                        && ancestors(ty)
                            .find_map(|p| self.axios_types.get(&(p.id(), self.text(ty))))
                            .copied()
                            == Some(true) =>
                {
                    Some(Client::new("axios"))
                }
                Some(Binding::Import(module, member)) => Self::module(module)?.select(member),
                Some(Binding::Value(value, member)) if value.end_byte() <= n.start_byte() => {
                    self.resolve(value, depth + 1)?.select(member)
                }
                None if self.text(n) == "fetch" => Some(Client::new("fetch")),
                _ => None,
            },
            "member_expression" => {
                let obj = field("object")?;
                let member = self.text(field("property")?);
                if obj.kind() == "this" {
                    let (class, _) = Self::receiver(obj)?;
                    return self.resolve((*self.fields.get(&(class, member))?)?, depth + 1);
                }
                if obj.kind() == "identifier" && self.changed(obj, member) {
                    return None;
                }
                if member == "fetch"
                    && matches!(self.text(obj), "globalThis" | "window")
                    && self.lookup(obj).is_none()
                    && !self.changed(obj, "")
                {
                    return Some(Client::new("fetch"));
                }
                self.resolve(obj, depth + 1)?.select(member)
            }
            "call_expression" => {
                let f = field("function")?;
                let arg = children(field("arguments")?).next();
                if self.text(f) == "require" && self.lookup(f).is_none() && !self.changed(f, "") {
                    return Self::module(&literal(arg?, self.src)?);
                }
                let client = self.resolve(f, depth + 1)?;
                if (client.name, client.member) != ("axios", "create") {
                    return None;
                }
                Some(Client {
                    base: arg.and_then(|a| self.property(a, "baseURL")),
                    ..Client::new("axios")
                })
            }
            _ => None,
        }
    }

    // Follow only earlier const declarations. Share a depth limit across
    // aliases and members so cyclic objects cannot keep evaluation alive.
    fn constant(&self, n: Node<'a>, depth: usize) -> Option<Node<'a>> {
        if depth > 12 {
            return None;
        }
        if self.imported(n).is_some() {
            return Some(n);
        }
        match n.kind() {
            "parenthesized_expression" | "as_expression" | "satisfies_expression" => {
                self.constant(children(n).next()?, depth + 1)
            }
            "identifier" | "shorthand_property_identifier" => {
                let key = self.lookup(n)?;
                let Binding::Value(value, "") = self.bindings[&key] else {
                    return None;
                };
                let decl = value.parent()?.parent()?;
                if value.end_byte() > n.start_byte()
                    || decl
                        .child_by_field_name("kind")
                        .is_none_or(|k| k.kind() != "const")
                    || self.reassigned.contains_key(&(key.0, key.1, ""))
                {
                    return None;
                }
                self.constant(value, depth + 1)
            }
            "member_expression" => {
                let obj = self.constant(n.child_by_field_name("object")?, depth + 1)?;
                if obj.kind() != "object" {
                    return None;
                }
                let key = self.text(n.child_by_field_name("property")?);
                self.constant(self.object_property(obj, key)?, depth + 1)
            }
            _ => Some(n),
        }
    }

    fn string(&self, n: Node<'a>, depth: usize) -> Option<String> {
        let n = self.constant(n, depth)?;
        if n.end_byte() - n.start_byte() > 4096 {
            return None;
        }
        if let Some(fact) = self.imported(n)
            && let crate::link::Value::Text(text) = &fact.value
        {
            self.record(fact);
            return Some(text.clone());
        }
        let value = match n.kind() {
            "binary_expression" if self.text(n.child_by_field_name("operator")?) == "+" => {
                let mut left = self.string(n.child_by_field_name("left")?, depth + 1)?;
                let right = n.child_by_field_name("right")?;
                let suffix = self.string(right, depth + 1)?;
                // Do not substitute a constant token into a path segment.
                if !matches!(right.kind(), "string" | "template_string")
                    && !suffix.starts_with('/')
                    && left.contains('/')
                {
                    left.push_str("{}");
                } else {
                    left.push_str(&suffix);
                }
                left
            }
            "template_string" => {
                let mut value = String::new();
                for part in children(n) {
                    match part.kind() {
                        "string_fragment" => value.push_str(self.text(part)),
                        "template_substitution" => {
                            // Only substitute a leading URL base. Keep path parameters opaque.
                            let base = value
                                .is_empty()
                                .then(|| self.string(children(part).next()?, depth + 1))
                                .flatten()
                                .filter(|s| {
                                    s.starts_with("https://")
                                        || s.starts_with("http://")
                                        || s.starts_with('/')
                                });
                            value.push_str(base.as_deref().unwrap_or("{}"));
                        }
                        _ => return None,
                    }
                }
                value
            }
            _ => literal(n, self.src)?,
        };
        (value.len() <= 4096).then_some(value)
    }

    fn property(&self, obj: Node<'a>, key: &str) -> Option<Node<'a>> {
        match self.constant(obj, 0) {
            Some(o) if o.kind() == "object" => self.object_property(o, key),
            Some(o) if matches!(o.kind(), "string" | "template_string" | "binary_expression") => {
                None
            }
            // Unknown options may supply any key.
            _ => Some(obj),
        }
    }

    // A spread or computed key after a known field can override it.
    fn object_property(&self, obj: Node<'a>, key: &str) -> Option<Node<'a>> {
        if self.mutated.contains(&obj.id()) {
            return Some(obj);
        }
        let mut result = None;
        for item in children(obj) {
            let k = item.child_by_field_name("key").unwrap_or(item);
            if item.kind() == "method_definition"
                && item.child_by_field_name("name").is_some_and(|name| {
                    name.kind() == "computed_property_name"
                        || self.text(name).trim_matches(['\'', '"']) == key
                })
            {
                result = Some(item);
            } else if matches!(k.kind(), "computed_property_name" | "spread_element")
                || self.text(k).trim_matches(['\'', '"']) == key
            {
                result = Some(item.child_by_field_name("value").unwrap_or(item));
                if k.kind() == "computed_property_name" {
                    result = Some(item);
                }
            }
        }
        result
    }

    fn node_target(&self, protocol: &str, options: Node<'a>) -> Option<String> {
        if options.kind() != "object" || self.property(options, "socketPath").is_some() {
            return None;
        }
        let prop = |key| self.property(options, key);
        let host = self.string(prop("hostname").or_else(|| prop("host"))?, 0)?;
        if host.is_empty()
            || host.contains(['/', '?', '#', '@'])
            || host.contains(':') && !host.starts_with('[')
        {
            return None;
        }
        if let Some(scheme) = prop("protocol")
            && self.string(scheme, 0)? != format!("{protocol}:")
        {
            return None;
        }
        let port = match prop("port") {
            Some(p) => {
                let number = if p.kind() == "number" {
                    self.text(p).into()
                } else {
                    self.string(p, 0)?
                };
                format!(":{}", number.parse::<u16>().ok()?)
            }
            None => String::new(),
        };
        let path = match prop("path") {
            Some(p) => self.string(p, 0)?,
            None => "/".into(),
        };
        path.starts_with('/')
            .then(|| format!("{protocol}://{host}{port}{path}"))
    }

    fn call(&self, call: Node<'a>) -> Option<HttpCall> {
        let client = self.resolve(call.child_by_field_name("function")?, 0)?;
        let args: Vec<_> = children(call.child_by_field_name("arguments")?).collect();
        let first = args.first().copied();
        let first_object = first
            .and_then(|n| self.constant(n, 0))
            .filter(|v| v.kind() == "object");
        let second = args.get(1).copied();
        let mut url = first;
        let mut options = second;
        let mut request_options = None;
        let mut node_options = None;
        let fixed = match (client.name, client.member) {
            ("fetch" | "node-fetch", "") | ("undici", "fetch") => {
                if let Some(request) = first.filter(|a| a.kind() == "new_expression")
                    && let Some(ctor) = request.child_by_field_name("constructor")
                    && self.text(ctor) == "Request"
                    && self.lookup(ctor).is_none()
                    && !self.changed(ctor, "")
                {
                    let mut inner = children(request.child_by_field_name("arguments")?);
                    url = inner.next();
                    request_options = inner.next();
                }
                None
            }
            ("undici", "request") => None,
            ("http" | "https", "get" | "request") => {
                if first_object.is_some() {
                    options = first;
                    node_options = first_object;
                    url = None;
                } else if second.is_some_and(function) {
                    options = None;
                }
                (client.member == "get").then_some("get")
            }
            ("axios", "" | "request") => {
                if first_object.is_some() {
                    options = first;
                    url = first.and_then(|o| self.property(o, "url"));
                }
                None
            }
            (
                "axios",
                verb @ ("get" | "head" | "delete" | "options" | "post" | "put" | "patch"),
            ) => {
                if matches!(verb, "post" | "put" | "patch") {
                    options = args.get(2).copied();
                }
                Some(verb)
            }
            _ => return None,
        };
        let mut value = if let Some(obj) = node_options {
            self.node_target(client.name, obj)
        } else {
            url.and_then(|u| self.string(u, 0))
        };
        let method = match (
            fixed,
            options
                .and_then(|o| self.property(o, "method"))
                .or_else(|| request_options.and_then(|o| self.property(o, "method"))),
        ) {
            (Some(verb), _) => Some(verb.to_ascii_uppercase()),
            (_, Some(m)) => self
                .string(m, 0)
                .filter(|v| {
                    !v.is_empty() && v.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-')
                })
                .map(|v| v.to_ascii_uppercase()),
            _ if value.is_none() && node_options.is_none() => None,
            _ if client.name == "undici"
                && client.member == "request"
                && options.is_some_and(|o| self.property(o, "body").is_some()) =>
            {
                None
            }
            _ => Some("GET".into()),
        };
        if client.name == "axios"
            && let Some(path) = &value
            && !path.contains("://")
            && !path.starts_with("//")
            && let Some(base) = options
                .and_then(|o| self.property(o, "baseURL"))
                .or(client.base)
                .map(|n| self.string(n, 0))
                .or_else(|| client.linked_base.map(Some))
        {
            value = base.map(|b| {
                format!(
                    "{}/{}",
                    b.trim_end_matches('/'),
                    path.trim_start_matches('/')
                )
            });
        }
        Some(HttpCall {
            client: client.name,
            method,
            url: value,
            site: url
                .filter(|u| u.start_byte() >= call.start_byte())
                .or(first)
                .unwrap_or(call)
                .into(),
        })
    }
}

fn context<'a>(root: Node<'a>, source: &'a str, imports: &'a Values) -> Context<'a> {
    let mut ctx = Context {
        src: source,
        imports,
        trace: Default::default(),
        imported_types: HashMap::new(),
        bindings: HashMap::new(),
        axios_types: HashMap::new(),
        fields: HashMap::new(),
        mutated: HashSet::new(),
        writes: Vec::new(),
        reassigned: HashMap::new(),
        calls: Vec::new(),
    };
    ctx.gather(root);
    // Resolve writes after gathering all declarations, including later lexical
    // declarations that shadow globals. Treat a reassigned binding as unknown.
    for &left in &ctx.writes {
        let id = left.child_by_field_name("object").unwrap_or(left);
        // Class methods can execute in any order. A computed write to this
        // can replace any field, and a method override changes the client.
        if let Some((class, _)) = Context::receiver(left) {
            if id.kind() == "this" {
                if left.kind() == "subscript_expression" {
                    ctx.fields.retain(|(owner, _), _| *owner != class);
                } else if left
                    .parent()
                    .is_some_and(|p| matches!(p.kind(), "unary_expression" | "update_expression"))
                    && let Some(prop) = left.child_by_field_name("property")
                {
                    ctx.fields.remove(&(class, ctx.text(prop)));
                }
            } else if id
                .child_by_field_name("object")
                .is_some_and(|obj| obj.kind() == "this")
                && let Some(prop) = id.child_by_field_name("property")
            {
                ctx.fields.remove(&(class, ctx.text(prop)));
            }
        }
        if id != left
            && let Some(obj) = ctx.constant(id, 0)
        {
            ctx.mutated.insert(obj.id());
        }
        if id.kind() == "identifier" {
            let member = left
                .child_by_field_name("property")
                .map_or("", |p| ctx.text(p));
            let (scope, name) = ctx.lookup(id).unwrap_or((0, ctx.text(id)));
            ctx.reassigned
                .entry((scope, name, member))
                .or_insert(left.start_byte());
        }
    }
    for &call in &ctx.calls {
        if call.child_by_field_name("function").is_some_and(|f| {
            matches!(
                ctx.text(f),
                "Object.assign"
                    | "Object.defineProperty"
                    | "Object.defineProperties"
                    | "Reflect.set"
                    | "Reflect.deleteProperty"
            )
        }) && let Some(target) = call
            .child_by_field_name("arguments")
            .and_then(|args| children(args).next())
            && let Some(obj) = ctx.constant(target, 0)
        {
            ctx.mutated.insert(obj.id());
        }
    }
    ctx
}

pub(crate) fn extract<'a>(root: Node<'a>, source: &'a str) -> (Vec<HttpCall>, Vec<ServiceCall>) {
    let imports = Values::new();
    let ctx = context(root, source, &imports);
    let mut http = Vec::new();
    let mut services = Vec::new();
    for &node in &ctx.calls {
        if let Some(call) = ctx.call(node) {
            http.push(call);
        } else if let Some(call) = ctx.service(node) {
            services.push(call);
        }
    }
    (http, services)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(source: &str) -> Vec<HttpCall> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        extract(tree.root_node(), source).0
    }

    #[test]
    fn native_methods_templates_and_sites() {
        let source = r#"
            fetch(`https://host/users/${user.id}/${secret()}`, {method: "post"});
            window.fetch(dynamic(), {method: verb});
            globalThis.fetch("/ping");
            fetch('/unknown', {method: 'get', ...override});
        "#;
        let c = calls(source);
        assert_eq!(c.len(), 4);
        assert_eq!(c[0].url.as_deref(), Some("https://host/users/{}/{}"));
        assert_eq!(c[0].method.as_deref(), Some("POST"));
        assert_eq!(
            &source[c[0].site.start..c[0].site.end],
            "`https://host/users/${user.id}/${secret()}`"
        );
        assert!(c[1].url.is_none() && c[1].method.is_none());
        assert_eq!(c[2].method.as_deref(), Some("GET"));
        assert!(c[3].method.is_none());
    }

    #[test]
    fn imports_and_instances() {
        let c = calls(
            r#"
            import ax from 'axios';
            import {fetch as send} from 'undici';
            import * as https from 'node:https';
            const {request: run} = require('http');
            const nf = require('node-fetch');
            const api = ax.create({baseURL: 'https://host/v1/'});
            api.post('/users', data);
            ax({method:'put', url:'/update'});
            send('/list');
            https.get('https://host');
            run('/jobs', {method:'patch'});
            nf('/items');
        "#,
        );
        assert_eq!(
            c.iter().map(|x| x.client).collect::<Vec<_>>(),
            ["axios", "axios", "undici", "https", "http", "node-fetch"]
        );
        assert_eq!(c[0].url.as_deref(), Some("https://host/v1/users"));
        assert_eq!(c[1].method.as_deref(), Some("PUT"));
        assert_eq!(c[4].method.as_deref(), Some("PATCH"));
    }

    #[test]
    fn commonjs_and_reassigned_methods_in_javascript() {
        let source = r#"
            const net = require("axios");
            net.get("/first");
            net.get = stub;
            net.get("/ignored");
            net.post("/second");
            const local = fetch => fetch("/ignored");
            window.fetch = stub;
            window.fetch("/ignored");
        "#;
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let c = extract(tree.root_node(), source).0;
        assert_eq!(
            c.iter()
                .filter_map(|c| c.url.as_deref())
                .collect::<Vec<_>>(),
            ["/first", "/second"]
        );
    }

    #[test]
    fn node_options_and_native_request_objects() {
        let c = calls(
            r#"
            const tls=require("node:https");
            tls.request({hostname:'orders.test',path:'/v2',port:8443,method:'POST'},handler);
            tls.get({host:dynamic,path:'/unknown'});
            fetch(new Request('/orders',{method:'PATCH'}));
            fetch(new Request('/confirm',{method:'PUT'}), {method:'POST'});
            fetch(request);
        "#,
        );
        assert_eq!(c[0].url.as_deref(), Some("https://orders.test:8443/v2"));
        assert_eq!(c[0].method.as_deref(), Some("POST"));
        assert!(c[1].url.is_none());
        assert_eq!(c[2].method.as_deref(), Some("PATCH"));
        assert_eq!(c[3].method.as_deref(), Some("POST"));
        assert_eq!(c[3].url.as_deref(), Some("/confirm"));
        assert!(c[4].method.is_none());
    }

    #[test]
    fn shadowing_and_unrelated_clients() {
        let c = calls(
            r#"
            import net from 'axios';
            function f(fetch: any, net: any) { fetch('/local'); net.get('/local'); }
            { fetch('/tdz'); const fetch = mock; }
            function g({fetch}: any) { fetch('/local'); }
            const axios = mock;
            axios.post('/local'); cache.get('/local'); app.get('/route', handler);
            let old = net; old = mock; old.get('/local');
            fetch('/real'); net.get('/real');
        "#,
        );
        assert_eq!(c.len(), 2);
        assert!(c.iter().all(|c| c.url.as_deref() == Some("/real")));
        assert!(calls("import fetch from './cache'; fetch('/local')").is_empty());
        assert!(calls("function fetch() {} fetch('/local')").is_empty());
    }

    #[test]
    fn const_options_and_interpolation() {
        let source = r#"
            import ax from 'axios';
            const origin = 'https://orders.test', prefix = origin + '/v1';
            const cfg = { baseURL: prefix, endpoint: '/orders' } as const;
            const method = 'patch', url = cfg.endpoint;
            const opts = { method, url };
            const api = ax.create(cfg);
            function submit() { api.request(opts); }
            const token = 'SECRET';
            fetch(`${prefix}/orders/${token}`, { method });
            fetch(origin + '/orders/' + token);
            fetch(process.env.API + '/users');
            { let origin = 'https://other'; fetch(origin); }
            const changed = {url:'/old', method:'PUT'};
            const alias = changed;
            alias.url = dynamic;
            ax.request(changed);
            const overwritten = {url:'/before'};
            Object.assign(overwritten, other);
            ax.request(overwritten);
        "#;
        let c = calls(source);
        assert_eq!(c.len(), 7);
        assert_eq!(c[0].url.as_deref(), Some("https://orders.test/v1/orders"));
        assert_eq!(c[0].method.as_deref(), Some("PATCH"));
        assert_eq!(&source[c[0].site.start..c[0].site.end], "opts");
        assert_eq!(
            c[1].url.as_deref(),
            Some("https://orders.test/v1/orders/{}")
        );
        assert_eq!(c[1].method.as_deref(), Some("PATCH"));
        assert_eq!(c[2].url.as_deref(), Some("https://orders.test/orders/{}"));
        assert!(c[3..].iter().all(|c| c.url.is_none()));
        assert!(c[5].method.is_none());
    }

    #[test]
    fn injected_clients_are_scoped_and_require_imported_types() {
        let c = calls(
            r#"
            import ax, { type AxiosInstance as Http } from 'axios';
            import type { AxiosInstance as Agent } from 'axios';
            function send(h: Http) { h.post('/send', {}); }
            class A {
                constructor(private readonly client: Agent) {}
                run() { this.client.get('/one'); }
            }
            class B {
                constructor(provided: Http) { this.client = provided; }
                run() { this.client.get('/two'); }
            }
            class C {
                client = ax.create({baseURL:'https://host'});
                run() { this.client.get('/three'); }
            }
            class D {
                constructor() { this.client = ax.create({baseURL:'/api'}); }
                run() { this.client.get('/four'); }
            }
            class E { run() { this.client.get('/unrelated'); } }
            class F {
                constructor(private client: Agent) {}
                reset() { this.client = mock; }
                run() { this.client.get('/replaced'); }
            }
            class G {
                client = ax.create();
                replace() { this.client.get = mock; }
                run() { this.client.get('/overridden'); }
            }
            function shadow<Http>(h: Http) { h.post('/generic'); }
            function unrelated(h: AxiosInstance) { h.post('/wrong'); }
        "#,
        );
        assert_eq!(
            c.iter()
                .filter_map(|c| c.url.as_deref())
                .collect::<Vec<_>>(),
            ["/send", "/one", "/two", "https://host/three", "/api/four"]
        );
    }
}
