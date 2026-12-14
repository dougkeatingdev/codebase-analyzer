//! Adapt cross-file facts to the Python visitor's lexical bindings.
use super::*;
use crate::link::{Fact, Value, safe_url};

pub(super) fn forget(name: &str, names: &mut Bindings) {
    names.remove(name);
    let prefix = format!("{name}.");
    names.retain(|key, _| !key.starts_with(&prefix));
}

fn prefixes(key: &str) -> impl Iterator<Item = &str> {
    key.match_indices('.')
        .map(|(i, _)| &key[..i])
        .chain(std::iter::once(key))
}
pub(super) fn changed(key: &str, writes: &HashMap<String, usize>) -> bool {
    prefixes(key).any(|p| writes.contains_key(p))
}
pub(super) fn unstable(key: &str, writes: &HashMap<String, usize>) -> bool {
    prefixes(key).any(|p| writes.get(p).is_some_and(|n| *n > 1))
}

fn from_fact(fact: &Fact) -> Binding {
    let mut result = Binding {
        provenance: fact.provenance.clone(),
        ..Default::default()
    };
    match &fact.value {
        Value::Text(s) => result.constant = Some(s.clone()),
        Value::Client {
            client,
            base,
            factory,
        } => {
            result.path = format!("{client}()");
            result.base = base.clone().map_or(Base::Unset, Base::Literal);
            result.factory = *factory;
        }
    }
    result
}

pub(super) fn import(
    import: &crate::syntax::Import,
    names: &mut Bindings,
    sites: &Sites,
    top: bool,
) {
    if top && let Some(values) = sites.imports {
        let prefix = format!("{}.", import.local);
        for (name, fact) in values.range(import.local.clone()..) {
            if !name.starts_with(&import.local) {
                break;
            }
            if name == &import.local || name.starts_with(&prefix) {
                names.insert(name.clone(), from_fact(fact));
            }
        }
    }
    for rule in sites.rules {
        let key = if import.module == rule.module && import.imported == rule.class {
            import.local.clone()
        } else if import.module == rule.module && import.imported == "*" {
            format!("{}.{}", import.local, rule.class)
        } else {
            continue;
        };
        names.insert(
            key,
            Binding {
                path: format!("rule:{}.{}", rule.module, rule.class),
                ..Default::default()
            },
        );
    }
}

pub(super) fn evidence(node: Node<'_>, source: &str, names: &Bindings) -> Vec<String> {
    match node.kind() {
        "subscript" => resolve(node, source, names)
            .map(|b| b.provenance)
            .unwrap_or_default(),
        "identifier" | "attribute" => names
            .get(text(node, source))
            .map(|b| b.provenance.clone())
            .unwrap_or_default(),
        "binary_operator" | "parenthesized_expression" => node
            .named_children(&mut node.walk())
            .flat_map(|n| evidence(n, source, names))
            .collect(),
        "string" => node
            .named_child(1)
            .filter(|n| n.kind() == "interpolation" && n.named_child_count() == 1)
            .and_then(|n| n.child_by_field_name("expression"))
            .filter(|n| {
                names
                    .get(text(*n, source))
                    .and_then(|b| b.constant.as_deref())
                    .is_some_and(absolute)
            })
            .map(|n| evidence(n, source, names))
            .unwrap_or_default(),
        _ => vec![],
    }
}

fn fact(binding: &Binding) -> Option<Fact> {
    let value = if let Some(url) = &binding.constant {
        Value::Text(safe_url(url)?)
    } else {
        let client = binding.path.strip_suffix("()")?;
        if !matches!(client, "requests" | "httpx" | "aiohttp") {
            return None;
        }
        let base = match &binding.base {
            Base::Unknown => return None,
            Base::Unset => None,
            Base::Literal(url) => Some(safe_url(url)?),
        };
        Value::Client {
            client: client.into(),
            base,
            factory: binding.factory,
        }
    };
    Some(Fact {
        value,
        provenance: binding.provenance.clone(),
    })
}

pub(super) fn factory(stmt: Node<'_>, source: &str, names: &Bindings) -> Option<Binding> {
    if stmt.kind() != "function_definition"
        || stmt.child(0)?.kind() == "async"
        || stmt.child_by_field_name("parameters")?.named_child_count() != 0
    {
        return None;
    }
    let body = stmt.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut statements = body.named_children(&mut cursor).filter(|n| !n.is_extra());
    let first = statements.next()?;
    let ret = if first.kind() == "expression_statement"
        && first.named_child(0).is_some_and(|n| n.kind() == "string")
    {
        statements.next()?
    } else {
        first
    };
    if statements.next().is_some() || ret.kind() != "return_statement" {
        return None;
    }
    let mut binding = resolve(ret.named_child(0)?, source, names)?;
    if !matches!(fact(&binding)?.value, Value::Client { factory: false, .. }) {
        return None;
    }
    binding.factory = true;
    Some(binding)
}

pub(super) fn exports(root: Node<'_>, source: &str, names: &Bindings) -> Values {
    let mut writes = HashMap::new();
    module_writes(root, source, &mut writes);
    let mut result = Values::new();
    let mut roots = std::collections::HashSet::new();
    for stmt in root.named_children(&mut root.walk()) {
        let target = match stmt.kind() {
            "function_definition" | "class_definition" => stmt.child_by_field_name("name"),
            "expression_statement" => stmt
                .named_child(0)
                .filter(|n| n.kind() == "assignment")
                .and_then(|n| n.child_by_field_name("left")),
            _ => None,
        };
        if let Some(id) = target.filter(|n| n.kind() == "identifier") {
            let key = text(id, source);
            if writes.get(key) == Some(&1) {
                roots.insert(key);
            }
        }
    }
    for (key, binding) in names {
        if roots.contains(key.split('.').next().unwrap())
            && (!key.contains('.') || !writes.contains_key(key))
            && let Some(value) = fact(binding)
        {
            result.insert(key.clone(), value);
        }
    }
    result
}

pub(super) fn module_writes(root: Node<'_>, source: &str, writes: &mut HashMap<String, usize>) {
    count_writes(root, source, writes);
    for stmt in root.named_children(&mut root.walk()) {
        let def = stmt.child_by_field_name("definition").unwrap_or(stmt);
        match def.kind() {
            "function_definition" | "class_definition" => {
                if let Some(id) = def.child_by_field_name("name") {
                    count_target(id, source, writes);
                }
            }
            "import_statement" | "import_from_statement" => {
                for i in crate::python::imports(def, source) {
                    *writes
                        .entry(i.local.split('.').next().unwrap().into())
                        .or_default() += 1;
                }
            }
            _ => {}
        }
    }
}

pub(super) fn custom(
    node: Node<'_>,
    source: &str,
    binding: &Binding,
    names: &Bindings,
    sites: &mut Sites,
) {
    let Some(rule) = sites
        .rules
        .iter()
        .find(|r| binding.path == format!("rule:{}.{}().{}", r.module, r.class, r.method))
    else {
        return;
    };
    let arg = rule
        .target_argument
        .and_then(|i| argument(node, source, Some(i), ""));
    let target = arg
        .and_then(|n| value_of(n, source, names, 0))
        .filter(|s| !s.contains(['{', '}']))
        .and_then(|s| {
            if rule.category == crate::syntax::Category::Http {
                safe_url(&s)
            } else {
                Some(s)
            }
        });
    let evidence = arg
        .filter(|_| target.is_some())
        .map(|n| evidence(n, source, names))
        .unwrap_or_default();
    if let Some(mut boundary) = rule.boundary(sites.defs, node.into(), target) {
        if let Some(outbound) = &mut boundary.outbound {
            outbound.provenance.extend(evidence);
        }
        sites.routes.push(boundary);
    }
}

pub(super) fn subscript(node: Node<'_>, source: &str) -> Option<String> {
    let obj = text(node.child_by_field_name("value")?, source);
    let field = literal(node.child_by_field_name("subscript")?, source)?;
    (!field.contains('.')).then(|| format!("{obj}.{field}"))
}

pub(super) fn dict_config(key: &str, dict: Node<'_>, source: &str, names: &mut Bindings) {
    let mut fields = Bindings::new();
    let mut seen = std::collections::HashSet::new();
    for pair in dict
        .named_children(&mut dict.walk())
        .filter(|n| !n.is_extra())
    {
        let Some(field) = pair
            .child_by_field_name("key")
            .and_then(|n| literal(n, source))
        else {
            return;
        };
        if !seen.insert(field.clone()) {
            return;
        }
        if field.chars().all(|c| c == '_' || c.is_alphanumeric())
            && let Some(value) = pair
                .child_by_field_name("value")
                .and_then(|n| binding_for(n, source, names))
                .filter(|b| b.constant.is_some())
        {
            fields.insert(format!("{key}.{field}"), value);
        }
    }
    names.extend(fields);
}

pub(super) fn class_config(stmt: Node<'_>, source: &str, globals: &Bindings, names: &mut Bindings) {
    if stmt.kind() != "class_definition" || stmt.child_by_field_name("superclasses").is_some() {
        return;
    }
    let Some(body) = stmt.child_by_field_name("body") else {
        return;
    };
    let Some(key) = stmt.child_by_field_name("name").map(|n| text(n, source)) else {
        return;
    };
    let mut writes = HashMap::new();
    module_writes(body, source, &mut writes);
    let mut scope = globals.clone();
    scope.retain(|name, _| !changed(name, &writes));
    for child in body.named_children(&mut body.walk()) {
        if let Some(assignment) = child
            .named_child(0)
            .filter(|n| child.kind() == "expression_statement" && n.kind() == "assignment")
            && let Some(field) = assignment
                .child_by_field_name("left")
                .filter(|id| id.kind() == "identifier")
                .map(|id| text(id, source))
            && writes.get(field) == Some(&1)
            && let Some(value) = assignment
                .child_by_field_name("right")
                .and_then(|n| binding_for(n, source, &scope))
                .filter(|b| b.constant.is_some())
        {
            scope.insert(field.into(), value.clone());
            names.insert(format!("{key}.{field}"), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn analyze(source: &str, imports: &Values, rules: &[Rule]) -> (Values, Vec<Boundary>) {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        assert!(!tree.root_node().has_error());
        linked(tree.root_node(), source, &[], imports, rules)
    }
    #[test]
    fn factory_and_clients_keep_import_evidence() {
        let (mut config, _) = analyze(
            r#"
BASE = "https://orders.test"
config = {"url": BASE, "token":"SECRET"}
class Settings:
    url = "/v1"
mutable = "/a"
mutable = "/b"
changed = {"url": BASE}
changed["url"] = "/b"
secret = f"https://{token}/api"
def build_dynamic():
    return httpx.Client(base_url=os.getenv("API"))
env = os.getenv("SECRET")
"#,
            &Values::new(),
            &[],
        );
        assert_eq!(
            config.keys().cloned().collect::<Vec<_>>(),
            ["BASE", "Settings.url", "config.url"]
        );
        for (key, value) in &mut config {
            value.provenance.push(format!("config.py#{key}"));
        }
        let (clients, _) = analyze(
            r#"
from config import config, Settings
import httpx
client = httpx.Client(base_url=config["url"] + Settings.url)
def build():
    return httpx.Client(base_url=config["url"])
def bad(arg):
    return httpx.Client(base_url=arg)
"#,
            &config,
            &[],
        );
        assert_eq!(clients.len(), 2);
        let (_, calls) = analyze(
            r#"
from api import client, build
def fetch():
    client.post("/items")
    build().get("/items")
    build(1).get("/ignored")
    build.get("/ignored")
def shadow(client):
    client.post("/ignored")
"#,
            &clients,
            &[],
        );
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].contract, "POST https://orders.test/v1/items");
        assert_eq!(
            calls[0].outbound.as_ref().unwrap().provenance,
            ["config.py#config.url", "config.py#Settings.url"]
        );
        assert_eq!(calls[1].contract, "GET https://orders.test/items");
    }
    #[test]
    fn imported_aliases_are_lexical_and_evidence_follows_url_arguments() {
        let mut imports = Values::new();
        imports.insert(
            "cfg.BASE".into(),
            Fact {
                value: Value::Text("https://orders.test".into()),
                provenance: vec!["config.py#BASE".into()],
            },
        );
        let (_, calls) = analyze(
            r#"
import config as cfg
import requests
def fetch():
    requests.get(cfg.BASE + "/orders")
def shadow(cfg):
    requests.get(cfg.BASE)
def later():
    requests.get(cfg.BASE)
    cfg = object()
"#,
            &imports,
            &[],
        );
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].contract, "GET https://orders.test/orders");
        assert_eq!(
            calls[0].outbound.as_ref().unwrap().provenance,
            ["config.py#BASE"]
        );
        for call in &calls[1..] {
            let outgoing = call.outbound.as_ref().unwrap();
            assert!(outgoing.target.is_none() && outgoing.provenance.is_empty());
        }
    }
    #[test]
    fn rules_require_imported_instance_and_correct_method() {
        let rule = Rule {
            module: "acme.sdk".into(),
            class: "Publisher".into(),
            method: "emit".into(),
            category: crate::syntax::Category::Queue,
            target_argument: Some(1),
            client: None,
            http_method: None,
        };
        let (_, calls) = analyze(
            r#"
import acme.sdk as sdk
from acme.sdk import Publisher as P
def run(p: P):
    p.emit("secret", "orders")
    sdk.Publisher().emit("secret", dynamic)
    P.emit("secret","ignored")
    p.other("secret","ignored")
def shadow(sdk):
    sdk.Publisher().emit("secret","ignored")
"#,
            &Values::new(),
            &[rule],
        );
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].outbound.as_ref().unwrap().target.as_deref(),
            Some("orders")
        );
        assert!(calls[1].outbound.as_ref().unwrap().target.is_none());
    }
}
