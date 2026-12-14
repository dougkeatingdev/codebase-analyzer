//! Syntax-only C# extraction. An unknown lexical binding hides a known field
//! or static type, even when we cannot infer the binding's own type.
use crate::external::{HttpCall, ServiceCall, boundaries, services};
use crate::syntax::{Category, Def, Import, Unit, Usage};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

pub fn extract(path: &str, source: &str) -> anyhow::Result<Unit> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_c_sharp::LANGUAGE.into())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow::anyhow!("C# parse failed for {path}"))?;
    let root = tree.root_node();
    let mut visitor = Visitor {
        source,
        scopes: vec![Scope::default()],
        ..Default::default()
    };
    visitor.unit.errors = root.has_error();
    if source.contains("HttpClient") || source.contains("SqlCommand") {
        visitor.collect_type_names(root);
    }
    visitor.walk(root, "", "", "");
    let mut unit = visitor.unit;
    let multiple_namespaces = visitor.namespaces.len() > 1;
    if visitor.namespaces.len() == 1 {
        unit.namespace = visitor.namespaces.into_iter().next().unwrap();
    } else if visitor.namespaces.len() > 1 {
        // Unit imports cannot express separate namespace scopes.
        unit.multiple_namespaces = true;
        unit.imports.clear();
    }
    if !unit.errors && !multiple_namespaces {
        unit.boundaries = boundaries(visitor.http, &unit.definitions);
        unit.boundaries
            .extend(services(visitor.sql, &unit.definitions));
        unit.boundaries.sort_by_key(|b| b.span.start);
    }
    Ok(unit)
}

#[derive(Default)]
struct Scope {
    fields: bool,
    bindings: HashMap<String, Option<String>>,
}

#[derive(Default)]
struct Visitor<'a> {
    source: &'a str,
    unit: Unit,
    scopes: Vec<Scope>,
    namespaces: HashSet<String>,
    local_types: HashSet<String>,
    http: Vec<HttpCall>,
    sql: Vec<ServiceCall>,
}

fn field<'a>(n: Node<'a>, key: &str) -> Option<Node<'a>> {
    n.child_by_field_name(key)
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count()).filter_map(move |i| n.named_child(i))
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}.{name}")
    }
}

fn ty_kind(n: Node<'_>) -> Option<&'static str> {
    Some(match n.kind() {
        "class_declaration" => "class",
        "interface_declaration" => "interface",
        "struct_declaration" => "struct",
        "record_declaration" => "record",
        "enum_declaration" => "enum",
        _ => return None,
    })
}

impl<'a> Visitor<'a> {
    // A declaration later in the file can shadow an imported SDK type.
    fn collect_type_names(&mut self, n: Node<'_>) {
        for child in children(n) {
            if ty_kind(child).is_some() {
                if let Some(id) = field(child, "name") {
                    self.local_types
                        .insert(self.text(id).trim_start_matches('@').to_owned());
                }
                self.collect_type_names(child);
            } else if matches!(
                child.kind(),
                "namespace_declaration" | "declaration_list" | "preproc_if" | "preproc_else"
            ) {
                self.collect_type_names(child);
            }
        }
    }

    fn text(&self, n: Node<'_>) -> &'a str {
        &self.source[n.byte_range()]
    }

    // Erase generic arguments without mistaking a type argument for a receiver.
    fn path(&self, n: Node<'_>) -> Option<String> {
        match n.kind() {
            "identifier" => Some(self.text(n).trim_start_matches('@').to_owned()),
            "generic_name" | "nullable_type" => self.path(n.named_child(0)?),
            "primary_constructor_base_type" => self.path(field(n, "type")?),
            "qualified_name" | "member_access_expression" => {
                let left = field(n, "qualifier").or_else(|| field(n, "expression"))?;
                Some(join(&self.path(left)?, &self.path(field(n, "name")?)?))
            }
            "alias_qualified_name" if self.text(n).starts_with("global::") => {
                self.path(field(n, "name")?)
            }
            _ => None,
        }
    }

    fn docs(&self, n: Node<'_>) -> String {
        let mut lines = vec![];
        let mut prev = n.prev_named_sibling();
        while let Some(p) = prev {
            let raw = self.text(p);
            if p.kind() != "comment" || !raw.starts_with("///") || raw.starts_with("////") {
                break;
            }
            lines.push(raw[3..].trim());
            prev = p.prev_named_sibling();
        }
        lines.reverse();
        lines.join("\n").chars().take(2048).collect()
    }

    fn define(&mut self, n: Node<'_>, id: Node<'_>, parent: &str, kind: &str) -> String {
        let name = join(parent, self.text(id).trim_start_matches('@'));
        let end = field(n, "body")
            .or_else(|| field(n, "accessors"))
            .or_else(|| field(n, "value"))
            .map_or(n.end_byte(), |body| body.start_byte());
        let signature = if n.kind() == "field_declaration" {
            // Avoid including an initializer (possibly a credential or SQL)
            // in a field signature. A declaration can also have several names.
            let ty = children(n)
                .find(|c| c.kind() == "variable_declaration")
                .and_then(|d| field(d, "type"));
            let prefix = &self.source[n.start_byte()..ty.map_or(id.start_byte(), |t| t.end_byte())];
            format!("{} {}", prefix.trim(), self.text(id))
        } else {
            self.source[n.start_byte()..end]
                .trim()
                .trim_end_matches(';')
                .to_owned()
        };
        let exported = children(n).any(|c| c.kind() == "modifier" && self.text(c) == "public")
            || n.parent()
                .and_then(|p| p.parent())
                .is_some_and(|p| p.kind() == "interface_declaration");
        let test = kind == "method"
            && children(n)
                .filter(|c| c.kind() == "attribute_list")
                .flat_map(children)
                .filter_map(|attr| field(attr, "name"))
                .any(|attr| {
                    let short = self.text(attr).rsplit('.').next().unwrap();
                    matches!(
                        short.strip_suffix("Attribute").unwrap_or(short),
                        "Fact"
                            | "Theory"
                            | "Test"
                            | "TestCase"
                            | "TestCaseSource"
                            | "TestMethod"
                            | "DataTestMethod"
                    )
                });
        self.unit.definitions.push(Def {
            name: name.clone(),
            kind: kind.into(),
            signature,
            span: n.into(),
            name_span: id.into(),
            exported,
            test,
            docs: self.docs(n),
            ..Default::default()
        });
        name
    }

    fn bind(&mut self, id: Node<'_>, ty: Option<String>) {
        let name = self.text(id).trim_start_matches('@');
        self.scopes
            .last_mut()
            .unwrap()
            .bindings
            .entry(name.to_owned())
            .and_modify(|old| *old = None)
            .or_insert(ty.filter(|t| !matches!(t.as_str(), "dynamic" | "var")));
    }

    fn variables(&mut self, decl: Node<'_>) {
        let ty = field(decl, "type").and_then(|t| self.path(t));
        for var in children(decl).filter(|v| v.kind() == "variable_declarator") {
            if let Some(id) = field(var, "name") {
                let inferred = field(decl, "type")
                    .filter(|t| self.text(*t) == "var")
                    .and_then(|_| {
                        children(var)
                            .find(|v| v.kind() == "object_creation_expression")
                            .and_then(|v| field(v, "type"))
                            .and_then(|t| self.path(t))
                    });
                self.bind(id, ty.clone().or(inferred));
            }
        }
    }

    fn fields(&mut self, n: Node<'_>) {
        if let Some(body) = field(n, "body") {
            for member in children(body) {
                match member.kind() {
                    "field_declaration" => {
                        if let Some(decl) =
                            children(member).find(|c| c.kind() == "variable_declaration")
                        {
                            self.variables(decl);
                        }
                    }
                    "property_declaration" => {
                        if let Some(id) = field(member, "name") {
                            self.bind(id, field(member, "type").and_then(|t| self.path(t)));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn usage(&mut self, owner: &str, target: String, kind: &str, site: Node<'_>) {
        self.unit.uses.push(Usage {
            owner: owner.into(),
            target,
            kind: kind.into(),
            span: site.into(),
        });
    }

    fn walk(&mut self, n: Node<'_>, owner: &str, class: &str, ns: &str) {
        let ty = ty_kind(n);
        let scope = ty.is_some()
            || matches!(
                n.kind(),
                "method_declaration"
                    | "constructor_declaration"
                    | "local_function_statement"
                    | "lambda_expression"
                    | "anonymous_method_expression"
                    | "block"
                    | "for_statement"
                    | "foreach_statement"
                    | "using_statement"
                    | "catch_clause"
                    | "accessor_declaration"
            );
        if scope {
            self.scopes.push(Scope {
                fields: ty.is_some(),
                ..Default::default()
            });
        }
        let mut current = owner.to_owned();
        let mut namespace = ns.to_owned();
        let mut class = class.to_owned();
        let kind = ty.or(match n.kind() {
            "method_declaration" | "constructor_declaration" => Some("method"),
            "local_function_statement" => Some("function"),
            "property_declaration" => Some("property"),
            "enum_member_declaration" => Some("field"),
            _ => None,
        });
        if let Some(kind) = kind
            && let Some(id) = field(n, "name")
        {
            current = self.define(n, id, owner, kind);
            if ty.is_some() {
                class = current.clone();
                self.namespaces.insert(namespace.clone());
                self.fields(n);
                if let Some(list) = children(n).find(|c| c.kind() == "base_list") {
                    for base in children(list) {
                        if let Some(target) = self.path(base) {
                            self.usage(&current, target, "IMPLEMENTS", base);
                        }
                    }
                }
            }
        }
        match n.kind() {
            "namespace_declaration" => {
                if let Some(name) = field(n, "name").and_then(|t| self.path(t)) {
                    namespace = join(ns, &name);
                }
            }
            "using_directive" => {
                if let Some(module) = children(n).filter_map(|c| self.path(c)).last() {
                    let local = field(n, "name").map_or("*", |id| self.text(id));
                    self.unit.imports.push(Import {
                        module,
                        local: local.into(),
                        imported: "*".into(),
                        span: n.into(),
                        ..Default::default()
                    });
                }
            }
            "variable_declaration"
                if n.parent().is_none_or(|p| p.kind() != "field_declaration") =>
            {
                self.variables(n)
            }
            "variable_declarator" => {
                if let Some(parent) = n
                    .parent()
                    .and_then(|p| p.parent())
                    .filter(|p| p.kind() == "field_declaration")
                    && let Some(id) = field(n, "name")
                {
                    current = self.define(parent, id, owner, "field");
                }
            }
            "parameter"
            | "catch_declaration"
            | "declaration_pattern"
            | "declaration_expression"
            | "foreach_statement" => {
                if let Some(id) = field(n, "name").or_else(|| field(n, "left")) {
                    self.bind(id, field(n, "type").and_then(|t| self.path(t)));
                }
            }
            "implicit_parameter" => self.bind(n, None),
            "invocation_expression" => self.call(n, owner, &class),
            "object_creation_expression" => {
                if let Some(t) = field(n, "type")
                    && let Some(name) = self.path(t)
                {
                    self.usage(
                        owner,
                        join(&name, name.rsplit('.').next().unwrap()),
                        "CALLS",
                        t,
                    );
                }
            }
            _ => {}
        }
        for child in children(n) {
            if child.kind() == "file_scoped_namespace_declaration"
                && let Some(name) = field(child, "name").and_then(|t| self.path(t))
            {
                namespace = name;
            }
            self.walk(child, &current, &class, &namespace);
        }
        if scope {
            self.scopes.pop();
        }
    }

    fn lookup(&self, name: &str, fields_only: bool) -> Option<&Option<String>> {
        for scope in self.scopes.iter().rev() {
            if (!fields_only || scope.fields)
                && let Some(binding) = scope.bindings.get(name)
            {
                return Some(binding);
            }
            if scope.fields {
                break;
            }
        }
        None
    }

    fn receiver(&self, n: Node<'_>, class: &str) -> Option<String> {
        if self.text(n) == "this" {
            return Some(class.to_owned());
        }
        if n.kind() == "object_creation_expression" {
            return self.path(field(n, "type")?);
        }
        if n.kind() == "member_access_expression" && self.text(field(n, "expression")?) == "this" {
            return self.lookup(&self.path(field(n, "name")?)?, true)?.clone();
        }
        let path = self.path(n)?;
        let first = path.split('.').next()?;
        if let Some(binding) = self.lookup(first, false) {
            return if first == path { binding.clone() } else { None };
        }
        // Without a binding only retain a plausible static type path.
        let last = path.rsplit('.').next()?;
        (last.starts_with(char::is_uppercase) || self.unit.imports.iter().any(|i| i.local == first))
            .then_some(path)
    }

    fn call(&mut self, n: Node<'_>, owner: &str, class: &str) {
        let Some(fun) = field(n, "function") else {
            return;
        };
        let target = match fun.kind() {
            "identifier" | "generic_name" => {
                let Some(name) = self.path(fun) else { return };
                if self.lookup(&name, false).is_some() {
                    return;
                }
                name
            }
            "member_access_expression" => {
                let Some(receiver) = field(fun, "expression") else {
                    return;
                };
                let Some(ty) = self.receiver(receiver, class) else {
                    return;
                };
                let Some(method) = field(fun, "name").and_then(|m| self.path(m)) else {
                    return;
                };
                // All supported SDK operations are instance methods.
                if receiver.kind() == "object_creation_expression"
                    || self.text(receiver).starts_with("this.")
                    || self
                        .lookup(self.text(receiver).trim_start_matches('@'), false)
                        .is_some()
                {
                    let count = self.http.len() + self.sql.len();
                    self.external(n, &ty, &method);
                    if self.http.len() + self.sql.len() > count {
                        self.unit
                            .external_receivers
                            .insert(n.start_byte(), ty.clone());
                    }
                }
                join(&ty, &method)
            }
            _ => return,
        };
        self.usage(owner, target, "CALLS", fun);
    }

    fn imported(&self, ty: &str, full: &str) -> bool {
        if ty == full {
            return true;
        }
        if self.local_types.contains(ty) {
            return false;
        }
        if let Some(alias) = self.unit.imports.iter().find(|i| i.local == ty) {
            return alias.module == full;
        }
        let (module, short) = full.rsplit_once('.').unwrap();
        ty == short
            && self
                .unit
                .imports
                .iter()
                .any(|i| i.local == "*" && i.module == module)
    }

    fn external(&mut self, n: Node<'_>, ty: &str, method: &str) {
        const HTTP: &str = "System.Net.Http.HttpClient";
        if self.imported(ty, HTTP) {
            let verb = match method {
                "GetAsync" | "GetStringAsync" | "GetStreamAsync" | "GetByteArrayAsync" => {
                    Some("GET")
                }
                "PostAsync" => Some("POST"),
                "PutAsync" => Some("PUT"),
                "DeleteAsync" => Some("DELETE"),
                "PatchAsync" => Some("PATCH"),
                "Send" | "SendAsync" => None,
                _ => return,
            };
            let url = verb
                .and_then(|_| field(n, "arguments"))
                .and_then(|args| args.named_child(0))
                .and_then(|arg| arg.named_child(0))
                .filter(|a| a.kind() == "string_literal")
                .and_then(|a| self.text(a).strip_prefix('"')?.strip_suffix('"'))
                .map(str::to_owned);
            self.http.push(HttpCall {
                client: HTTP,
                method: verb.map(str::to_owned),
                url,
                site: n.into(),
            });
        } else if matches!(
            method,
            "ExecuteNonQuery"
                | "ExecuteNonQueryAsync"
                | "ExecuteReader"
                | "ExecuteReaderAsync"
                | "ExecuteScalar"
                | "ExecuteScalarAsync"
        ) {
            for client in [
                "System.Data.SqlClient.SqlCommand",
                "Microsoft.Data.SqlClient.SqlCommand",
            ] {
                if self.imported(ty, client) {
                    self.sql.push(ServiceCall {
                        sql_verb: None,
                        client,
                        category: Category::Database,
                        operation: method.into(),
                        resource: None,
                        site: n.into(),
                    });
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_type_shadowing() {
        let unit = extract(
            "a.cs",
            r#"
using System.Net.Http;
class A {
    void Run(HttpClient local, System.Net.Http.HttpClient real) {
        local.GetAsync("/local");
        real.GetAsync("/remote");
    }
}
class HttpClient { public void GetAsync(string url) {} }
"#,
        )
        .unwrap();
        assert!(!unit.errors);
        assert_eq!(unit.boundaries.len(), 1);
        assert_eq!(unit.boundaries[0].contract, "GET /remote");
    }

    #[test]
    fn declarations_and_imports() {
        let unit = extract(
            "A.cs",
            r#"
using System;
using static System.Math;
using X = Example.Library;
namespace App.Core;
/// A service
public class Outer<T> : Base<T>, IService {
    public record Inner(string Name);
    public int Size { get; set; }
    private int a, b;
    public Outer() {}
    [Xunit.Fact] public async Task Check() { await Go(); }
    [TestCase(1)] public void Another(int i) {}
    [TestMethod] public void More() {}
}
"#,
        )
        .unwrap();
        assert!(!unit.errors);
        assert_eq!(unit.namespace, "App.Core");
        assert_eq!(
            unit.imports
                .iter()
                .map(|i| (i.module.as_str(), i.local.as_str()))
                .collect::<Vec<_>>(),
            [
                ("System", "*"),
                ("System.Math", "*"),
                ("Example.Library", "X")
            ]
        );
        assert_eq!(unit.definitions[0].docs, "A service");
        assert_eq!(unit.definitions.iter().filter(|d| d.test).count(), 3);
        assert!(
            unit.definitions
                .iter()
                .any(|d| d.signature.contains("async Task Check()"))
        );
        for name in [
            "Outer.Inner",
            "Outer.Size",
            "Outer.a",
            "Outer.b",
            "Outer.Outer",
        ] {
            assert!(unit.definitions.iter().any(|d| d.name == name), "{name}");
        }
        assert_eq!(
            unit.uses
                .iter()
                .map(|u| u.target.as_str())
                .collect::<Vec<_>>(),
            ["Base", "IService", "Go"]
        );
    }

    #[test]
    fn resolves_receivers_and_respects_shadowing() {
        let unit = extract(
            "a.cs",
            r#"
namespace One.Two {
class A {
    void Run(IWorker worker, dynamic field) {
        worker.Start(); field.Skip(); this.field.Work();
        var local = new Worker(); local.Work(); this.Run(); Util.Log<int>();
        items.ForEach(worker => worker.Skip());
        { var other = Factory(); other.Skip(); }
    }
    Worker field;
}
}"#,
        )
        .unwrap();
        assert!(!unit.errors);
        assert_eq!(unit.namespace, "One.Two");
        assert_eq!(
            unit.uses
                .iter()
                .map(|u| u.target.as_str())
                .collect::<Vec<_>>(),
            [
                "IWorker.Start",
                "Worker.Work",
                "Worker.Worker",
                "Worker.Work",
                "A.Run",
                "Util.Log",
                "Factory"
            ]
        );
    }

    #[test]
    fn external_sites_require_sdk_types_and_omit_sensitive_arguments() {
        let unit = extract(
            "a.cs",
            r#"
using System.Net.Http;
using Microsoft.Data.SqlClient;
class A {
    HttpClient http;
    void Run(Other other, SqlCommand cmd, string url) {
        http.GetAsync("https://example.com/a?secret=x");
        http.PostAsync(url, null);
        cmd.ExecuteReader();
        other.GetAsync(url);
        other.ExecuteReader();
    }
}"#,
        )
        .unwrap();
        assert!(!unit.errors);
        assert_eq!(unit.boundaries.len(), 3);
        assert!(unit.boundaries.iter().all(|b| b.owner == "A.Run"));
        assert_eq!(unit.boundaries[0].contract, "GET https://example.com/a");
        assert_eq!(
            unit.boundaries[1].outbound.as_ref().unwrap().resolution,
            "dynamic"
        );
        assert_eq!(
            unit.boundaries[2].outbound.as_ref().unwrap().resolution,
            "omitted"
        );
    }
}
