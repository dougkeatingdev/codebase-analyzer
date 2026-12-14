//! Recompute cross-file client facts independently of cached local syntax.
use super::{Resolver, managed, qualified};
use crate::{
    link::{Rule, Values},
    syntax::Boundary,
};
use rustworkx_core::petgraph::{algo::kosaraju_scc, graph::DiGraph};
use std::collections::HashSet;
use tree_sitter::{Node, Parser};

const MAX_VALUES: usize = 512;
const MAX_ORIGINS: usize = 16;
#[derive(Default)]
struct Mapped {
    values: Values,
    ambiguous: HashSet<String>,
}
impl Mapped {
    fn add(&mut self, source: &Values, member: &str, local: &str) {
        for (key, value) in source {
            if self.values.len() + self.ambiguous.len() >= MAX_VALUES {
                break;
            }
            let name = if member == "*" {
                if local == "*" {
                    if key == "default" {
                        continue;
                    }
                    key.clone()
                } else {
                    qualified(local, key)
                }
            } else if let Some(suffix) = key
                .strip_prefix(member)
                .filter(|s| s.is_empty() || s.starts_with('.'))
            {
                format!("{local}{suffix}")
            } else {
                continue;
            };
            if name.len() > 256 || self.ambiguous.contains(&name) {
                continue;
            }
            if self.values.remove(&name).is_some() {
                self.ambiguous.insert(name);
            } else {
                self.values.insert(name, value.clone());
            }
        }
    }
}

pub(super) fn resolve(r: &Resolver<'_>, rules: &[Rule]) -> Vec<Option<Vec<Boundary>>> {
    let mut imports = DiGraph::<(), ()>::new();
    let nodes: Vec<_> = r.files.iter().map(|_| imports.add_node(())).collect();
    let mut links = vec![Vec::new(); nodes.len()];
    let mut provider = vec![false; nodes.len()];
    for (f, input) in r.files.iter().enumerate() {
        if input.unit.errors || managed(&input.meta.language) {
            continue;
        }
        // A second import can shadow the first even when it exports no
        // recognized facts. Never apply one module's facts to another.
        let mut aliases = HashSet::new();
        let duplicates: HashSet<_> = input
            .unit
            .imports
            .iter()
            .filter(|im| !im.reexport && !aliases.insert(&im.local))
            .map(|im| &im.local)
            .collect();
        for im in &input.unit.imports {
            if im.module.is_empty()
                || (!im.reexport && duplicates.contains(&im.local))
                || im.local.is_empty()
                || im.local.starts_with('<')
                || (im.local == "*" && !im.reexport)
            {
                continue;
            }
            if let Some((dest, member)) = r.imported_module(f, im)
                && dest != f
                && !r.files[dest].unit.errors
                && (input.meta.language == r.files[dest].meta.language
                    || (matches!(input.meta.language.as_str(), "javascript" | "typescript")
                        && matches!(
                            r.files[dest].meta.language.as_str(),
                            "javascript" | "typescript"
                        )))
            {
                imports.add_edge(nodes[f], nodes[dest], ());
                links[f].push((im, dest, member));
                provider[dest] = true;
            }
        }
    }
    let mut exports = vec![Values::new(); nodes.len()];
    let mut result = vec![None; nodes.len()];
    let mut parser = Parser::new();
    // Reverse topological order. Don't assume an initialization order within
    // an import cycle. Publish a component's facts only after visiting it.
    for component in kosaraju_scc(&imports) {
        let mut pending = Vec::new();
        for node in component {
            let f = node.index();
            let input = &r.files[f];
            if input.unit.errors || input.unit.multiple_namespaces {
                continue;
            }
            let mut locals = Mapped::default();
            let mut forwarded = Mapped::default();
            for &(im, dest, member) in &links[f] {
                let mapping = if im.reexport {
                    &mut forwarded
                } else {
                    &mut locals
                };
                mapping.add(&exports[dest], member, &im.local);
            }
            let src = &input.source;
            let custom = rules
                .iter()
                .any(|rule| src.contains(&rule.method) && src.contains(&rule.class));
            let needs_calls = custom || !locals.values.is_empty();
            let mut values = forwarded.values;
            // Skip the extra syntax pass for files with no client, URL or
            // imported facts. Pure re-exports need no AST.
            if needs_calls
                || (provider[f]
                    && [
                        "http", "\"/", "'/", "`/", "axios", "reqwest", "requests", "HTTP",
                    ]
                    .iter()
                    .any(|s| src.contains(s)))
            {
                let Ok(language) = crate::slice::language_for(&input.meta.path) else {
                    continue;
                };
                if parser.set_language(&language).is_err() {
                    continue;
                }
                let Some(tree) = parser.parse(src, None) else {
                    continue;
                };
                let root = tree.root_node();
                let defs = &input.unit.definitions;
                let args = &locals.values;
                let (local, calls) = match input.meta.language.as_str() {
                    "rust" => crate::rust_http::linked(root, src, defs, args, rules),
                    "python" => crate::py_http::linked(root, src, defs, args, rules),
                    "java" | "csharp" => (Values::new(), managed_calls(root, r, f, rules)),
                    _ => crate::js_http::linked(root, src, defs, args, rules),
                };
                if needs_calls {
                    let mut updated: Vec<_> = input
                        .unit
                        .boundaries
                        .iter()
                        .filter(|b| b.outbound.is_none())
                        .cloned()
                        .collect();
                    updated.extend(calls.into_iter().filter(|b| b.outbound.is_some()));
                    updated.sort_by_key(|b| b.span.start);
                    result[f] = Some(updated);
                }
                values.extend(local);
            }
            if provider[f] {
                values.retain(|name, v| {
                    if name.len() > 256 || v.provenance.len() >= MAX_ORIGINS {
                        return false;
                    }
                    v.provenance.push(format!("{}#{name}", input.meta.path));
                    true
                });
                pending.push((f, values.into_iter().take(MAX_VALUES).collect()));
            }
        }
        for (f, facts) in pending {
            exports[f] = facts
        }
    }
    result
}

fn managed_calls(root: Node<'_>, r: &Resolver<'_>, f: usize, rules: &[Rule]) -> Vec<Boundary> {
    let input = &r.files[f];
    let mut calls = input.unit.boundaries.clone();
    for usage in input.unit.uses.iter().filter(|u| u.kind == "CALLS") {
        let Some((ty, method)) = usage.target.rsplit_once('.') else {
            continue;
        };
        let mut matches = rules.iter().filter(|rule| {
            if method != rule.method {
                return false;
            }
            let full = qualified(&rule.module, &rule.class);
            if ty == full || qualified(&input.unit.namespace, ty) == full {
                return true;
            }
            if input.unit.definitions.iter().any(|d| d.name == ty)
                || r.managed_lookup(f, ty).iter().any(|&id| {
                    let symbol = &r.graph.symbols[id];
                    qualified(&r.files[symbol.file].unit.namespace, &symbol.name) != full
                })
            {
                return false;
            }
            input.unit.imports.iter().any(|i| {
                i.imported == "*"
                    && ((i.local == ty && i.module == full)
                        || (i.local == "*" && i.module == rule.module && ty == rule.class))
            })
        });
        let Some(rule) = matches.next() else { continue };
        if matches.next().is_some() {
            continue;
        }
        let Some(mut node) = root.descendant_for_byte_range(usage.span.start, usage.span.end)
        else {
            continue;
        };
        while !matches!(node.kind(), "method_invocation" | "invocation_expression") {
            let Some(parent) = node.parent() else { break };
            node = parent;
        }
        let Some(args) = node.child_by_field_name("arguments") else {
            continue;
        };
        let target = rule.target_argument.and_then(|i| {
            let mut arg = args
                .named_children(&mut args.walk())
                .filter(|n| !n.is_extra())
                .nth(i)?;
            if arg.kind() == "argument" {
                arg = arg.named_child(0)?
            }
            if arg.kind() != "string_literal" {
                return None;
            }
            let value = input.source[arg.byte_range()]
                .strip_prefix('"')?
                .strip_suffix('"')?;
            (!value.contains(['\\', '"'])).then(|| value.to_owned())
        });
        if let Some(b) = rule.boundary(&input.unit.definitions, node.into(), target) {
            calls.retain(|old| old.span != b.span);
            calls.push(b);
        }
    }
    calls
}
