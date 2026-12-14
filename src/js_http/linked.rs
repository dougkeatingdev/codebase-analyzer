use super::*;
use crate::link::{Fact, Rule, Value, safe_url};
use crate::syntax::{Boundary, Def};

impl<'a> Context<'a> {
    pub(super) fn imported(&self, mut n: Node<'a>) -> Option<&Fact> {
        if self.imports.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        while n.kind() == "member_expression" && parts.len() < 4 {
            parts.push(self.text(n.child_by_field_name("property")?));
            n = n.child_by_field_name("object")?;
        }
        if !matches!(n.kind(), "identifier" | "shorthand_property_identifier")
            || !matches!(self.bindings[&self.lookup(n)?], Binding::Import(..))
            || self.changed(n, "")
            || parts.last().is_some_and(|m| self.changed(n, m))
        {
            return None;
        }
        parts.push(self.text(n));
        parts.reverse();
        self.imports.get(&parts.join("."))
    }

    pub(super) fn record(&self, fact: &Fact) {
        let mut trace = self.trace.borrow_mut();
        for origin in &fact.provenance {
            if !trace.contains(origin) {
                trace.push(origin.clone())
            }
        }
    }

    pub(super) fn imported_client(&self, n: Node<'a>) -> Option<Client<'a>> {
        let invoked = n.kind() == "call_expression";
        let binding = if invoked {
            if children(n.child_by_field_name("arguments")?)
                .next()
                .is_some()
            {
                return None;
            }
            n.child_by_field_name("function")?
        } else {
            n
        };
        let fact = self.imported(binding)?;
        let Value::Client {
            client,
            base,
            factory,
        } = &fact.value
        else {
            return None;
        };
        if client != "axios" || *factory != invoked {
            return None;
        }
        self.record(fact);
        Some(Client {
            linked_base: base.clone(),
            ..Client::new("axios")
        })
    }

    fn exported(&self, n: Node<'a>) -> Option<Value> {
        if let Some(text) = self.string(n, 0).and_then(|v| safe_url(&v)) {
            return Some(Value::Text(text));
        }
        let factory = function(n);
        let expression = if factory {
            if !matches!(
                n.kind(),
                "function_declaration" | "arrow_function" | "function_expression"
            ) || children(n.child_by_field_name("parameters")?)
                .next()
                .is_some()
                || n.child(0)?.kind() == "async"
            {
                return None;
            }
            let body = n.child_by_field_name("body")?;
            if body.kind() == "statement_block" {
                let mut statements = children(body);
                let ret = statements.next()?;
                if statements.next().is_some() || ret.kind() != "return_statement" {
                    return None;
                }
                children(ret).next()?
            } else {
                body
            }
        } else {
            n
        };
        let client = self.resolve(expression, 0)?;
        if client.name != "axios" || !client.member.is_empty() {
            return None;
        }
        let base = match client.base {
            Some(b) => Some(safe_url(&self.string(b, 0)?)?),
            None => client.linked_base,
        };
        Some(Value::Client {
            client: "axios".into(),
            base,
            factory,
        })
    }

    fn add_export(&self, values: &mut Values, key: String, n: Node<'a>) {
        self.trace.borrow_mut().clear();
        if let Some(value) = self.exported(n) {
            values.insert(
                key,
                Fact {
                    value,
                    provenance: self.trace.take(),
                },
            );
        }
    }

    fn exports(&self, root: Node<'a>) -> Values {
        let mut values = Values::new();
        for statement in children(root).filter(|n| n.kind() == "export_statement") {
            let default = statement.child(1).is_some_and(|n| n.kind() == "default");
            if let Some(expr) = statement.child_by_field_name("value") {
                self.export_binding(&mut values, "default", expr);
            }
            for decl in children(statement) {
                match decl.kind() {
                    "lexical_declaration"
                        if decl
                            .child_by_field_name("kind")
                            .is_some_and(|k| k.kind() == "const") =>
                    {
                        for d in children(decl) {
                            if let (Some(id), Some(v)) = (
                                d.child_by_field_name("name"),
                                d.child_by_field_name("value"),
                            ) && id.kind() == "identifier"
                                && !self
                                    .reassigned
                                    .contains_key(&(root.id(), self.text(id), ""))
                            {
                                self.export_binding(&mut values, self.text(id), v)
                            }
                        }
                    }
                    "function_declaration" => {
                        if let Some(id) = decl.child_by_field_name("name")
                            && !self
                                .reassigned
                                .contains_key(&(root.id(), self.text(id), ""))
                        {
                            self.add_export(
                                &mut values,
                                if default { "default" } else { self.text(id) }.into(),
                                decl,
                            )
                        }
                    }
                    "export_clause" if statement.child_by_field_name("source").is_none() => {
                        for spec in children(decl) {
                            if let Some(id) = spec.child_by_field_name("name")
                                && let Some(v) = self.constant(id, 0)
                            {
                                self.export_binding(
                                    &mut values,
                                    self.text(spec.child_by_field_name("alias").unwrap_or(id)),
                                    v,
                                )
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        values
    }

    fn export_binding(&self, values: &mut Values, name: &str, n: Node<'a>) {
        if let Some(obj) = self.constant(n, 0).filter(|v| v.kind() == "object") {
            // Scan in reverse so the last property wins. Earlier fields may
            // be replaced by a spread, computed key or accessor.
            if self.mutated.contains(&obj.id()) {
                return;
            }
            let mut seen = HashSet::new();
            for item in children(obj).collect::<Vec<_>>().into_iter().rev() {
                let field = item
                    .child_by_field_name("key")
                    .or_else(|| item.child_by_field_name("name"))
                    .unwrap_or(item);
                if matches!(field.kind(), "spread_element" | "computed_property_name") {
                    break;
                }
                let key = self.text(field).trim_matches(['"', '\'']);
                if seen.insert(key)
                    && item.kind() != "method_definition"
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
                {
                    let v = item.child_by_field_name("value").unwrap_or(item);
                    self.add_export(values, format!("{name}.{key}"), v)
                }
            }
        } else {
            self.add_export(values, name.into(), n)
        }
    }

    fn instance(&self, n: Node<'a>, rule: &Rule, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let class = match n.kind() {
            "new_expression" => n.child_by_field_name("constructor"),
            "identifier" if !self.changed(n, "") && !self.changed(n, &rule.method) => {
                match self.lookup(n).map(|k| self.bindings[&k]) {
                    Some(Binding::Value(v, "")) if v.end_byte() <= n.start_byte() => {
                        return self.instance(v, rule, depth + 1);
                    }
                    Some(Binding::Parameter(ty)) if ty.kind() == "type_identifier" => {
                        let name = self.text(ty);
                        return ancestors(ty).find_map(|p| {
                            let key = (p.id(), name);
                            if self.axios_types.get(&key) == Some(&false) {
                                return Some(false);
                            }
                            self.imported_types
                                .get(&key)
                                .map(|&(m, c)| m == rule.module && c == rule.class)
                                .or_else(|| self.bindings.contains_key(&key).then_some(false))
                        }) == Some(true);
                    }
                    _ => None,
                }
            }
            "member_expression"
                if n.child_by_field_name("object")
                    .is_some_and(|o| o.kind() == "this") =>
            {
                return Self::receiver(n)
                    .and_then(|(class, _)| {
                        self.fields
                            .get(&(class, self.text(n.child_by_field_name("property")?)))
                            .copied()
                            .flatten()
                    })
                    .is_some_and(|v| self.instance(v, rule, depth + 1));
            }
            _ => None,
        };
        class.is_some_and(|id| {
            if self.changed(id, "") {
                return false;
            }
            match self.lookup(id).map(|k| self.bindings[&k]) {
                Some(Binding::Import(module, class)) => {
                    module == rule.module && class == rule.class
                }
                _ => false,
            }
        })
    }

    fn custom(&self, call: Node<'a>, defs: &[Def], rules: &[Rule]) -> Option<Boundary> {
        let method = call.child_by_field_name("function")?;
        let receiver = method.child_by_field_name("object")?;
        let name = self.text(method.child_by_field_name("property")?);
        let rule = rules
            .iter()
            .find(|r| r.method == name && self.instance(receiver, r, 0))?;
        let target = rule.target_argument.and_then(|index| {
            let args = call.child_by_field_name("arguments")?;
            let arg = children(args)
                .take_while(|a| a.kind() != "spread_element")
                .nth(index)?;
            let value = self.string(arg, 0)?;
            (!value.contains(['{', '}'])).then_some(value)
        });
        rule.boundary(defs, call.into(), target)
    }
}

pub(crate) fn linked(
    root: Node<'_>,
    source: &str,
    defs: &[Def],
    imports: &Values,
    rules: &[Rule],
) -> (Values, Vec<Boundary>) {
    let ctx = context(root, source, imports);
    let exports = ctx.exports(root);
    let mut boundaries = Vec::new();
    for &call in &ctx.calls {
        ctx.trace.borrow_mut().clear();
        let boundary = if let Some(b) = ctx.custom(call, defs, rules) {
            Some(b)
        } else if let Some(http) = ctx.call(call) {
            crate::external::boundaries(vec![http], defs).pop()
        } else if let Some(service) = ctx.service(call) {
            crate::external::services(vec![service], defs).pop()
        } else {
            None
        };
        if let Some(mut b) = boundary {
            if let Some(out) = &mut b.outbound {
                out.provenance.extend(ctx.trace.take())
            }
            boundaries.push(b);
        }
    }
    (exports, boundaries)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn analyze(src: &str, imports: &Values, rules: &[Rule]) -> (Values, Vec<Boundary>) {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        let tree = parser.parse(src, None).unwrap();
        assert!(!tree.root_node().has_error());
        linked(tree.root_node(), src, &[], imports, rules)
    }

    #[test]
    fn imported_config_instances_and_factories() {
        let (mut config, _) = analyze(
            r#"
            export const config = {url: 'https://api.example/v1', key: 'opaque'};
            export const path = '/items';
            export const secret = process.env.SECRET;
        "#,
            &Values::new(),
            &[],
        );
        assert_eq!(config.len(), 2);
        config
            .get_mut("config.url")
            .unwrap()
            .provenance
            .push("settings#config.url".into());
        let (clients, _) = analyze(
            r#"
            import axios from 'axios';
            import { config } from './settings';
            export const client = axios.create({baseURL:config.url});
            export function make() {return axios.create({baseURL:config.url})}
        "#,
            &config,
            &[],
        );
        assert_eq!(clients.len(), 2);
        config.extend(clients);
        let (_, calls) = analyze(
            r#"
            import {client,make} from './clients';
            import {path} from './settings';
            client.get(path);
            make().get('/items');
            function hidden(client, path) { client.post(path); fetch(path); }
            client.get = fake;
            client.get('/invalid');
        "#,
            &config,
            &[],
        );
        assert_eq!(calls.len(), 3);
        for b in &calls[..2] {
            let out = b.outbound.as_ref().unwrap();
            assert_eq!(out.target.as_deref(), Some("https://api.example/v1/items"));
            assert_eq!(out.provenance, ["settings#config.url"]);
        }
        assert!(calls[2].outbound.as_ref().unwrap().target.is_none());
    }

    #[test]
    fn namespace_templates_only_trace_the_bound_base() {
        let (exports, _) = analyze(
            r#"
            const url = 'https://server.example';
            export const settings = {url, ignored: '/old', ...dynamic, endpoint: url} as const;
            export const mutated = {url};
            mutated.url = replacement;
            export const env = process.env.BASE_URL;
        "#,
            &Values::new(),
            &[],
        );
        assert_eq!(exports.len(), 1);
        let mut fact = exports["settings.endpoint"].clone();
        fact.provenance.push("config#settings.endpoint".into());
        let imports = Values::from([("cfg.settings.endpoint".into(), fact)]);
        let (_, calls) = analyze(
            r#"
            import * as cfg from './config';
            fetch(`${cfg.settings.endpoint}/items/${id}`);
            function local(cfg) { fetch(cfg.settings.endpoint); }
        "#,
            &imports,
            &[],
        );
        assert_eq!(calls.len(), 2);
        let first = calls[0].outbound.as_ref().unwrap();
        assert_eq!(
            first.target.as_deref(),
            Some("https://server.example/items/{}")
        );
        assert_eq!(first.provenance, ["config#settings.endpoint"]);
        let shadow = calls[1].outbound.as_ref().unwrap();
        assert!(shadow.target.is_none() && shadow.provenance.is_empty());
    }

    #[test]
    fn rules_require_bound_receivers() {
        let rule = Rule {
            module: "package".into(),
            class: "Queue".into(),
            method: "publish".into(),
            category: crate::syntax::Category::Queue,
            target_argument: Some(1),
            client: None,
            http_method: None,
        };
        let (_, calls) = analyze(
            r#"
            import {Queue as Q} from 'package';
            import {Queue} from 'other';
            let q=new Q();
            q.publish(data,'orders');
            q=other;
            q.publish(data,'ignored');
            function push(queue: Q) {queue.publish(data, process.env.QUEUE)}
            function shadow(Q) {new Q().publish(data,'ignored')}
            new Queue().publish(data,'ignored');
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
