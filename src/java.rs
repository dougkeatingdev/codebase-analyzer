use crate::external::{HttpCall, ServiceCall, boundaries, services};
use crate::syntax::{Category, Def, Import, Unit, Usage};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

pub fn extract(path: &str, source: &str) -> anyhow::Result<Unit> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_java::LANGUAGE.into())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow::anyhow!("Java parse failed for {path}"))?;
    let root = tree.root_node();
    let mut java = Java {
        source,
        ..Default::default()
    };
    java.unit.errors = root.has_error();
    // A same-file type can take precedence over a library import, even when
    // declared later. Be conservative when attributing outbound calls.
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        if matches!(
            n.kind(),
            "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
                | "type_parameter"
        ) && let Some(id) = field(n, "name").or_else(|| n.named_child(0))
        {
            java.local_types.insert(java.text(id));
        }
        pending.extend(children(n));
    }
    java.walk(root, "", "");
    if !java.unit.errors {
        java.unit.boundaries = boundaries(java.http, &java.unit.definitions);
        java.unit
            .boundaries
            .extend(services(java.services, &java.unit.definitions));
        java.unit.boundaries.sort_by_key(|b| b.span.start);
    }
    Ok(java.unit)
}

fn field<'a>(n: Node<'a>, key: &str) -> Option<Node<'a>> {
    n.child_by_field_name(key)
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(i))
        .filter(|n| !n.is_extra())
}

fn arg(n: Node<'_>) -> Option<Node<'_>> {
    children(field(n, "arguments")?).next()
}

#[derive(Default)]
struct Binding {
    ty: Option<String>,
    request: Option<Request>,
}

#[derive(Clone)]
struct Request {
    method: Option<String>,
    url: Option<String>,
}

#[derive(Default)]
struct Scope {
    class: bool,
    names: HashMap<String, Binding>,
}

#[derive(Default)]
struct Java<'a> {
    source: &'a str,
    unit: Unit,
    scopes: Vec<Scope>,
    local_types: HashSet<&'a str>,
    http: Vec<HttpCall>,
    services: Vec<ServiceCall>,
}

impl<'a> Java<'a> {
    fn text(&self, n: Node<'_>) -> &'a str {
        &self.source[n.byte_range()]
    }

    fn ty(&self, n: Node<'_>) -> Option<String> {
        match n.kind() {
            "generic_type" => self.ty(n.named_child(0)?),
            "type_identifier" | "scoped_type_identifier" if self.text(n) != "var" => {
                Some(self.text(n).replace(char::is_whitespace, ""))
            }
            _ => None,
        }
    }

    fn import(&mut self, n: Node<'_>) {
        let Some(path) =
            children(n).find(|c| matches!(c.kind(), "identifier" | "scoped_identifier"))
        else {
            return;
        };
        let path = self.text(path).replace(char::is_whitespace, "");
        let wildcard = children(n).any(|c| c.kind() == "asterisk");
        let mut cursor = n.walk();
        let is_static = n.children(&mut cursor).any(|c| c.kind() == "static");
        let (module, imported, local) = if wildcard {
            (path.as_str(), "*", "*")
        } else if is_static {
            let Some((module, name)) = path.rsplit_once('.') else {
                return;
            };
            (module, name, name)
        } else {
            (path.as_str(), "*", path.rsplit('.').next().unwrap())
        };
        self.unit.imports.push(Import {
            module: module.into(),
            imported: imported.into(),
            local: local.into(),
            span: n.into(),
            ..Default::default()
        });
    }

    fn define(&mut self, n: Node<'_>, id: Node<'_>, owner: &str, kind: &str) -> String {
        let name = if owner.is_empty() {
            self.text(id).into()
        } else {
            format!("{owner}.{}", self.text(id))
        };
        let modifiers = children(n).find(|c| c.kind() == "modifiers");
        let has =
            |token| modifiers.is_some_and(|m| m.children(&mut m.walk()).any(|c| c.kind() == token));
        let interface = n.parent().is_some_and(|p| p.kind() == "interface_body");
        let test = kind == "method"
            && modifiers.is_some_and(|m| {
                children(m).any(|a| {
                    field(a, "name").is_some_and(|id| {
                        matches!(
                            self.text(id).rsplit('.').next(),
                            Some(
                                "Test"
                                    | "ParameterizedTest"
                                    | "RepeatedTest"
                                    | "TestFactory"
                                    | "TestTemplate"
                            )
                        )
                    })
                })
            });
        let docs = n
            .prev_named_sibling()
            .filter(|c| c.kind() == "block_comment")
            .and_then(|c| self.text(c).strip_prefix("/**")?.strip_suffix("*/"))
            .map(|doc| {
                doc.lines()
                    .map(|s| s.trim().trim_start_matches('*').trim())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .into()
            })
            .unwrap_or_default();
        let end = field(n, "body").map_or(n.end_byte(), |b| b.start_byte());
        self.unit.definitions.push(Def {
            name: name.clone(),
            kind: kind.into(),
            signature: self.source[n.start_byte()..end].trim().into(),
            span: n.into(),
            name_span: id.into(),
            exported: has("public") || (interface && !has("private")),
            docs,
            test,
            ..Default::default()
        });
        name
    }

    fn usage(&mut self, owner: &str, target: String, kind: &str, n: Node<'_>) {
        self.unit.uses.push(Usage {
            owner: owner.into(),
            target,
            kind: kind.into(),
            span: n.into(),
        });
    }

    fn bind(&mut self, decl: Node<'_>, var: Node<'_>) {
        if decl.kind() == "spread_parameter"
            && let Some(v) = children(decl).find(|v| v.kind() == "variable_declarator")
        {
            return self.bind(v, v);
        }
        let Some(id) = field(var, "name") else { return };
        let value = field(var, "value");
        let mut ty = field(decl, "type").and_then(|t| self.ty(t));
        if field(decl, "type").is_some_and(|t| self.text(t) == "var")
            && let Some(v) = value
        {
            ty = match v.kind() {
                "object_creation_expression" => field(v, "type").and_then(|t| self.ty(t)),
                "method_invocation" if self.http_client(v) => Some(CLIENT.into()),
                _ => None,
            };
        }
        let request = if decl.kind() == "local_variable_declaration" {
            value.and_then(|v| self.request(v))
        } else {
            None
        };
        let key = self.text(id).to_owned();
        if let Some(scope) = self.scopes.last_mut() {
            scope.names.insert(key, Binding { ty, request });
        }
    }

    fn walk(&mut self, n: Node<'_>, owner: &str, class: &str) {
        let kind = match n.kind() {
            "package_declaration" => {
                if let Some(p) =
                    children(n).find(|c| matches!(c.kind(), "identifier" | "scoped_identifier"))
                {
                    self.unit.namespace = self.text(p).replace(char::is_whitespace, "");
                }
                return;
            }
            "import_declaration" => return self.import(n),
            "class_declaration" => "class",
            "interface_declaration" | "annotation_type_declaration" => "interface",
            "record_declaration" => "record",
            "enum_declaration" => "enum",
            "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration" => "method",
            _ => "",
        };
        if !kind.is_empty() {
            let Some(id) = field(n, "name") else { return };
            let name = self.define(n, id, owner, kind);
            let is_type = kind != "method";
            self.scopes.push(Scope {
                class: is_type,
                ..Default::default()
            });
            if let Some(params) = field(n, "parameters") {
                for p in children(params) {
                    self.bind(p, p);
                    if kind == "record"
                        && let Some(id) = field(p, "name")
                    {
                        self.define(p, id, &name, "field");
                    }
                }
            }
            if let Some(body) = field(n, "body") {
                if is_type {
                    for base in children(n).filter(|b| {
                        matches!(
                            b.kind(),
                            "superclass" | "super_interfaces" | "extends_interfaces"
                        )
                    }) {
                        for t in children(base).flat_map(|c| {
                            if c.kind() == "type_list" {
                                children(c).collect()
                            } else {
                                vec![c]
                            }
                        }) {
                            if let Some(ty) = self.ty(t) {
                                self.usage(&name, ty, "IMPLEMENTS", t);
                            }
                        }
                    }
                    // Fields are visible even to methods that precede them.
                    for f in children(body)
                        .flat_map(|c| {
                            if c.kind() == "enum_body_declarations" {
                                children(c).collect()
                            } else {
                                vec![c]
                            }
                        })
                        .filter(|c| {
                            matches!(c.kind(), "field_declaration" | "constant_declaration")
                        })
                    {
                        for v in children(f).filter(|v| v.kind() == "variable_declarator") {
                            self.bind(f, v);
                        }
                    }
                }
                self.walk(body, &name, if is_type { &name } else { class });
            }
            self.scopes.pop();
            return;
        }
        let scope = matches!(
            n.kind(),
            "block"
                | "constructor_body"
                | "for_statement"
                | "enhanced_for_statement"
                | "catch_clause"
                | "lambda_expression"
                | "try_with_resources_statement"
        );
        if scope {
            self.scopes.push(Scope::default());
        }
        match n.kind() {
            "field_declaration" | "constant_declaration" => {
                for v in children(n).filter(|v| v.kind() == "variable_declarator") {
                    if let Some(id) = field(v, "name") {
                        let name = self.define(n, id, owner, "field");
                        if let Some(value) = field(v, "value") {
                            self.walk(value, &name, class);
                        }
                    }
                }
                return;
            }
            "enum_constant" => {
                if let Some(id) = field(n, "name") {
                    self.define(n, id, owner, "field");
                }
            }
            "variable_declarator" => {
                if let Some(decl) = n.parent() {
                    self.bind(decl, n);
                }
            }
            "enhanced_for_statement"
            | "catch_formal_parameter"
            | "resource"
            | "formal_parameter" => self.bind(n, n),
            "lambda_expression" => {
                if let Some(params) = field(n, "parameters") {
                    for id in std::iter::once(params)
                        .chain(children(params))
                        .filter(|c| c.kind() == "identifier")
                    {
                        let key = self.text(id).to_owned();
                        self.scopes
                            .last_mut()
                            .unwrap()
                            .names
                            .insert(key, Binding::default());
                    }
                }
            }
            "assignment_expression" => {
                if let Some(left) = field(n, "left") {
                    let key = self.text(left);
                    if let Some(b) = self
                        .scopes
                        .iter_mut()
                        .rev()
                        .find_map(|s| s.names.get_mut(key))
                    {
                        b.request = None;
                    }
                }
            }
            "method_invocation" => self.call(n, owner, class),
            "object_creation_expression" => {
                if let Some(t) = field(n, "type")
                    && let Some(ty) = self.ty(t)
                {
                    self.usage(
                        owner,
                        format!("{ty}.{}", ty.rsplit('.').next().unwrap()),
                        "CALLS",
                        t,
                    );
                }
            }
            // Anonymous classes have no stable qualified owner.
            "class_body"
                if n.parent()
                    .is_some_and(|p| p.kind() == "object_creation_expression") =>
            {
                return;
            }
            _ => {}
        }
        for c in children(n) {
            self.walk(c, owner, class);
        }
        if scope {
            self.scopes.pop();
        }
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|s| s.names.get(name))
    }

    fn receiver(&self, n: Node<'_>) -> Option<String> {
        let name = self.text(n);
        if n.kind() == "identifier"
            && let Some(b) = self.lookup(name)
        {
            return b.ty.clone();
        }
        match n.kind() {
            "field_access" if field(n, "object")?.kind() == "this" => {
                let fields = self.scopes.iter().rev().find(|s| s.class)?;
                return fields.names.get(self.text(field(n, "field")?))?.ty.clone();
            }
            "object_creation_expression" => return self.ty(field(n, "type")?),
            "method_invocation" if self.http_client(n) => {
                return Some(CLIENT.into());
            }
            "identifier" | "field_access" => {}
            _ => return None,
        }
        let first = name.split('.').next()?;
        if self.lookup(first).is_some()
            || !name.rsplit('.').next()?.starts_with(char::is_uppercase)
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '$'))
        {
            return None;
        }
        Some(name.into())
    }

    fn call(&mut self, n: Node<'_>, owner: &str, class: &str) {
        let Some(id) = field(n, "name") else { return };
        let method = self.text(id);
        let target = match field(n, "object") {
            None => method.into(),
            Some(o) if o.kind() == "this" => format!("{class}.{method}"),
            Some(o) => {
                let Some(ty) = self.receiver(o) else { return };
                if !self.unit.errors {
                    let count = self.http.len() + self.services.len();
                    self.external(n, &ty, method);
                    if self.http.len() + self.services.len() > count {
                        self.unit
                            .external_receivers
                            .insert(n.start_byte(), ty.clone());
                    }
                }
                format!("{ty}.{method}")
            }
        };
        self.usage(owner, target, "CALLS", id);
    }

    fn matches_type(&self, ty: &str, full: &str) -> bool {
        if ty == full {
            return true;
        }
        let Some((package, short)) = full.rsplit_once('.') else {
            return false;
        };
        if ty != short || self.local_types.contains(short) {
            return false;
        }
        let mut imports = self.unit.imports.iter().filter(|i| i.local == short);
        if let Some(i) = imports.next() {
            return i.module == full && imports.next().is_none();
        }
        let mut wildcards = self.unit.imports.iter().filter(|i| i.local == "*");
        wildcards.next().is_some_and(|i| i.module == package) && wildcards.next().is_none()
    }

    fn factory(&self, n: Node<'_>, ty: &str, method: &str) -> bool {
        n.kind() == "method_invocation"
            && field(n, "name").is_some_and(|id| self.text(id) == method)
            && field(n, "object").is_some_and(|o| {
                self.lookup(self.text(o)).is_none() && self.matches_type(self.text(o), ty)
            })
    }

    fn http_client(&self, mut n: Node<'_>) -> bool {
        if self.factory(n, CLIENT, "newHttpClient") {
            return true;
        }
        if field(n, "name").is_none_or(|id| self.text(id) != "build") {
            return false;
        }
        while let Some(o) = field(n, "object").filter(|o| o.kind() == "method_invocation") {
            if self.factory(o, CLIENT, "newBuilder") {
                return true;
            }
            n = o;
        }
        false
    }

    fn literal(&self, n: Node<'_>) -> Option<String> {
        (n.kind() == "string_literal").then_some(())?;
        let s = self.text(n).strip_prefix('"')?.strip_suffix('"')?;
        (!s.contains(['"', '\\', '\n', '\r'])).then(|| s.to_owned())
    }

    fn uri(&self, n: Node<'_>) -> Option<String> {
        if self.factory(n, "java.net.URI", "create")
            || (n.kind() == "object_creation_expression"
                && self.matches_type(self.text(field(n, "type")?), "java.net.URI")
                && children(field(n, "arguments")?).count() == 1)
        {
            return self.literal(arg(n)?);
        }
        None
    }

    // Walk from build() to newBuilder(). The last method and URI setters win.
    fn request(&self, mut n: Node<'_>) -> Option<Request> {
        if n.kind() == "identifier" {
            return self.lookup(self.text(n))?.request.clone();
        }
        if n.kind() != "method_invocation" || self.text(field(n, "name")?) != "build" {
            return None;
        }
        let mut method = None;
        let mut url = None;
        loop {
            n = field(n, "object")?;
            if n.kind() != "method_invocation" {
                return None;
            }
            let name = self.text(field(n, "name")?);
            match name {
                "newBuilder" if self.factory(n, "java.net.http.HttpRequest", "newBuilder") => {
                    return Some(Request {
                        method: method.unwrap_or_else(|| Some("GET".into())),
                        url: url.unwrap_or_else(|| arg(n).and_then(|a| self.uri(a))),
                    });
                }
                "uri" if url.is_none() => url = Some(arg(n).and_then(|a| self.uri(a))),
                "GET" | "POST" | "PUT" | "DELETE" if method.is_none() => {
                    method = Some(Some(name.into()))
                }
                "method" if method.is_none() => method = Some(arg(n).and_then(|a| self.literal(a))),
                _ => {}
            }
        }
    }

    fn external(&mut self, n: Node<'_>, ty: &str, method: &str) {
        let site = n.into();
        if matches!(method, "send" | "sendAsync") && self.matches_type(ty, CLIENT) {
            let request = arg(n).and_then(|a| self.request(a));
            self.http.push(HttpCall {
                client: CLIENT,
                method: request.as_ref().and_then(|r| r.method.clone()),
                url: request.and_then(|r| r.url),
                site,
            });
        } else if self.matches_type(ty, "org.springframework.web.client.RestTemplate") {
            let verb = match method {
                "getForObject" | "getForEntity" => "GET",
                "postForObject" | "postForEntity" | "postForLocation" => "POST",
                "put" => "PUT",
                "delete" => "DELETE",
                "patchForObject" => "PATCH",
                "headForHeaders" => "HEAD",
                "optionsForAllow" => "OPTIONS",
                _ => return,
            };
            self.http.push(HttpCall {
                client: "RestTemplate",
                method: Some(verb.into()),
                url: arg(n).and_then(|a| self.literal(a).or_else(|| self.uri(a))),
                site,
            });
        } else if matches!(
            method,
            "execute"
                | "executeQuery"
                | "executeUpdate"
                | "executeBatch"
                | "executeLargeUpdate"
                | "executeLargeBatch"
        ) && [
            "java.sql.Statement",
            "java.sql.PreparedStatement",
            "java.sql.CallableStatement",
        ]
        .iter()
        .any(|t| self.matches_type(ty, t))
        {
            self.services.push(ServiceCall {
                client: "JDBC",
                sql_verb: crate::external::sql_verb(n, self.source),
                category: Category::Database,
                operation: method.into(),
                resource: None,
                site,
            });
        } else if method == "send"
            && self.matches_type(ty, "org.springframework.kafka.core.KafkaTemplate")
        {
            self.services.push(ServiceCall {
                client: "KafkaTemplate",
                sql_verb: None,
                category: Category::Queue,
                operation: method.into(),
                resource: arg(n).and_then(|a| self.literal(a)),
                site,
            });
        }
    }
}

const CLIENT: &str = "java.net.http.HttpClient";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Unit {
        let unit = extract("Example.java", source).unwrap();
        assert!(!unit.errors);
        unit
    }

    #[test]
    fn members_imports_and_dispatch() {
        let u = parse(
            r#"
            package a.b;
            import pkg.Worker;
            import other.*;
            import static helpers.Tools.log;
            interface Job extends Runnable { void run(); }
            /** Run it. */
            public class Example extends Base<String> implements Job, AutoCloseable {
                public Example() {}
                @org.junit.jupiter.api.Test void check(Worker param) {
                    Worker local = new Worker();
                    local.start(); param.run(); field.stop(); this.run(); log(); Tools.help();
                    { var field = unknown(); field.skip(); this.field.stop(); }
                    list.forEach(field -> field.skip());
                }
                private Worker field;
                record Nested(String value) { void process() {} }
                enum State { ON, OFF }
            }"#,
        );
        assert_eq!(u.namespace, "a.b");
        assert_eq!(
            u.imports
                .iter()
                .map(|i| (i.module.as_str(), i.imported.as_str(), i.local.as_str()))
                .collect::<Vec<_>>(),
            [
                ("pkg.Worker", "*", "Worker"),
                ("other", "*", "*"),
                ("helpers.Tools", "log", "log")
            ]
        );
        let def = |name| u.definitions.iter().find(|d| d.name == name).unwrap();
        assert!(def("Example").exported && def("Job.run").exported);
        assert_eq!(def("Example").docs, "Run it.");
        assert!(def("Example.check").test);
        assert_eq!(def("Example.Example").kind, "method");
        assert_eq!(def("Example.Nested.process").kind, "method");
        assert_eq!(def("Example.State").kind, "enum");
        let targets = |kind| {
            u.uses
                .iter()
                .filter(|s| s.kind == kind)
                .map(|s| s.target.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            targets("IMPLEMENTS"),
            ["Runnable", "Base", "Job", "AutoCloseable"]
        );
        assert_eq!(
            targets("CALLS"),
            [
                "Worker.Worker",
                "Worker.start",
                "Worker.run",
                "Worker.stop",
                "Example.run",
                "log",
                "Tools.help",
                "unknown",
                "Worker.stop"
            ]
        );
    }

    #[test]
    fn requests_require_a_send_and_a_known_client() {
        let u = parse(
            r#"
            import java.net.URI;
            import java.net.http.*;
            class Example {
                void run(HttpClient client, Other other) {
                    var req = HttpRequest.newBuilder(URI.create("https://api.example/items?secret=abc")).POST(body).build();
                    other.send(req, handler);
                    client.send(req, handler);
                    req = unknown();
                    client.sendAsync(req, handler);
                    var local = HttpClient.newHttpClient();
                    local.send(HttpRequest.newBuilder().uri(URI.create("https://example.org/")).build(), handler);
                }
            }"#,
        );
        let sites = u.boundaries;
        assert_eq!(sites.len(), 3);
        assert_eq!(sites[0].owner, "Example.run");
        assert_eq!(sites[0].contract, "POST https://api.example/items");
        assert_eq!(sites[1].outbound.as_ref().unwrap().resolution, "dynamic");
        assert_eq!(sites[2].contract, "GET https://example.org/");
    }

    #[test]
    fn shadowed_and_ambiguous_clients() {
        for imports in [
            "import java.net.http.*; import custom.*;",
            "import java.net.http.*; class HttpClient {}",
        ] {
            let u = parse(&format!(
                "{imports} class A {{ void run(HttpClient c) {{ c.send(req, handler); }} }}"
            ));
            assert!(u.boundaries.is_empty());
        }
        let u = parse(
            "import java.net.http.HttpClient; class A { void run() { var c = HttpClient.newBuilder().version(v).build(); c.send(req, handler); } }",
        );
        assert_eq!(u.boundaries.len(), 1);
    }

    #[test]
    fn typed_services_omit_payloads_and_sql() {
        let u = parse(
            r#"
            import org.springframework.web.client.RestTemplate;
            import org.springframework.kafka.core.KafkaTemplate;
            class App {
                void run(RestTemplate rest, java.sql.Statement db, KafkaTemplate<String,String> queue) {
                    rest.getForObject("/items/{id}", Item.class, id);
                    db.executeQuery("SELECT secret FROM t");
                    queue.send("orders", "secret");
                    arbitrary.get("/ignore");
                }
            }"#,
        );
        let calls = u
            .boundaries
            .iter()
            .map(|b| b.outbound.as_ref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].resolution, "template");
        assert_eq!(calls[1].resolution, "omitted");
        assert_eq!(calls[2].target.as_deref(), Some("orders"));
        assert!(!format!("{calls:?}").contains("secret"));
    }
}
