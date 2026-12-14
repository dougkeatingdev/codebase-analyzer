//! Queries over sanitized outbound evidence. No service-to-service edges are inferred.
use crate::graph::{Endpoint, Graph};
use crate::syntax::Outbound;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

const SITE_LIMIT: usize = 50;
const SYMBOL_LIMIT: usize = 100;
const EDGE_LIMIT: usize = 10_000;

fn annotated(site: &Endpoint) -> Value {
    let mut row = json!(site.outbound);
    row["owner"] = json!(site.owner);
    row["path"] = json!(site.path);
    row["site"] = json!(site.site);
    row
}

pub(crate) fn reverse(g: &Graph, target: &str, depth: usize) -> Value {
    let mut matches: Vec<_> = g
        .endpoints
        .iter()
        .filter(|site| {
            site.outbound.as_ref().is_some_and(|call| {
                call.client == target
                    || call.target.as_deref() == Some(target)
                    || call
                        .host
                        .as_ref()
                        .is_some_and(|host| host.eq_ignore_ascii_case(target))
            })
        })
        .collect();
    matches.sort_by_key(|s| (&s.path, s.site.start, s.site.end));
    let total = matches.len();
    let mut truncated = total > SITE_LIMIT;
    let sites = matches
        .iter()
        .take(SITE_LIMIT)
        .map(|s| annotated(s))
        .collect::<Vec<_>>();

    // Seed all owners before walking callers so the first visit is a shortest
    // path to any matching operation, even when owners also call each other.
    let mut queue = VecDeque::new();
    let mut next = HashMap::<usize, Option<usize>>::new();
    for site in matches {
        if let Some(&id) = site.owner.as_ref().and_then(|key| g.keys.get(key))
            && !next.contains_key(&id)
        {
            if next.len() == SYMBOL_LIMIT {
                truncated = true;
                break;
            }
            next.insert(id, None);
            queue.push_back((id, 0));
        }
    }
    let mut examined = 0;
    let mut affected = Vec::new();
    let mut entries = Vec::new();
    let mut tests = Vec::new();
    while let Some((id, distance)) = queue.pop_front() {
        let mut entry = true;
        for &index in g.reverse.row(id) {
            if examined == EDGE_LIMIT {
                // An unexamined row cannot establish absence of callers.
                entry = false;
                truncated = true;
                break;
            }
            examined += 1;
            let edge = &g.edges[index];
            if edge.kind != "CALLS" {
                continue;
            }
            entry = false;
            if next.contains_key(&edge.src) {
                continue;
            }
            if distance == depth || next.len() == SYMBOL_LIMIT {
                truncated = true;
                continue;
            }
            next.insert(edge.src, Some(index));
            queue.push_back((edge.src, distance + 1));
        }
        let mut owner = id;
        let mut via = Vec::with_capacity(distance);
        while let Some(index) = next[&owner] {
            let edge = &g.edges[index];
            via.push(crate::query::witness(g, edge));
            owner = edge.dst;
        }
        let symbol = &g.symbols[id];
        let row = json!({"key":symbol.key,"path":g.path(id),"site":symbol.span,
            "owner":g.symbols[owner].key,"distance":distance,"via":via});
        if entry {
            entries.push(row.clone());
        }
        if symbol.test {
            tests.push(row.clone());
        }
        affected.push(row);
    }
    json!({"status":if total == 0 {"no_match"} else {"ok"}, "sites":sites,"total":total,
        "affected_symbols":affected,"entry_points":entries,"candidate_tests":tests,
        "depth":depth,"examined":examined,"truncated":truncated,
        "rule":"Static candidates only. Each via follows resolved CALLS to one nearest owner. Entry points have no resolved incoming CALLS in this graph."})
}

// The detector's provenance and source coordinates can change independently
// of the operation. Compare only the public operation fields.
fn identity(call: &Outbound) -> impl Ord + '_ {
    (
        call.category,
        &call.client,
        &call.operation,
        &call.method,
        &call.target,
        &call.host,
        &call.resolution,
        &call.sql_verb,
    )
}

pub(crate) fn diff(old: &Graph, new: &Graph) -> Value {
    let pending: HashSet<_> = old
        .files
        .iter()
        .chain(&new.files)
        .filter(|f| f.pending)
        .map(|f| f.path.as_str())
        .collect();
    let mut owners = BTreeMap::new();
    for (side, graph) in [old, new].into_iter().enumerate() {
        for site in &graph.endpoints {
            let Some(call) = &site.outbound else { continue };
            if pending.contains(site.path.as_str()) {
                continue;
            }
            let operations = owners
                .entry((&site.path, &site.owner))
                .or_insert_with(BTreeMap::new);
            let occurrences = operations
                .entry(identity(call))
                .or_insert_with(|| [Vec::new(), Vec::new()]);
            occurrences[side].push(site);
        }
    }

    let mut changes = Vec::new();
    let (mut added, mut removed, mut changed) = (0, 0, 0);
    let mut record = |kind: &str, before: Option<&Endpoint>, after: Option<&Endpoint>| {
        if changes.len() < SITE_LIMIT {
            changes.push(
                json!({"change":kind,"before":before.map(annotated),"after":after.map(annotated)}),
            );
        }
    };
    for ((_, owner), operations) in owners {
        let mut before = Vec::new();
        let mut after = Vec::new();
        for [mut a, mut b] in operations.into_values() {
            let common = a.len().min(b.len());
            a.sort_by_key(|s| s.site.start);
            b.sort_by_key(|s| s.site.start);
            before.extend(a.into_iter().skip(common));
            after.extend(b.into_iter().skip(common));
        }
        // Without a unique owner and one remaining site on each side, a
        // pairing would imply correspondence the graph cannot establish.
        if owner.is_some() && before.len() == 1 && after.len() == 1 {
            changed += 1;
            record("changed", Some(before[0]), Some(after[0]));
        } else {
            removed += before.len();
            added += after.len();
            for site in before {
                record("removed", Some(site), None);
            }
            for site in after {
                record("added", None, Some(site));
            }
        }
    }
    let count = added + removed + changed;
    json!({"changes":changes,"change_count":count,"added":added,"removed":removed,"changed":changed,
        "truncated":count > SITE_LIMIT,"incomplete":!pending.is_empty(),"pending_files":pending.len()})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Edge, File, Symbol};
    use crate::syntax::Span;

    fn graph(targets: &[&str]) -> Graph {
        let mut g = Graph::default();
        g.files.push(File {
            path: "app.py".into(),
            hash: String::new(),
            language: "python".into(),
            pending: false,
            overlay: false,
        });
        for key in ["send", "wrapper", "test_send", "reader"] {
            g.symbols.push(Symbol {
                key: key.into(),
                name: key.into(),
                kind: "function".into(),
                file: 0,
                signature: String::new(),
                signature_hash: String::new(),
                body_hash: String::new(),
                span: Span::default(),
                name_span: Span::default(),
                test: key == "test_send",
                exported: false,
                docs: String::new(),
            });
        }
        for (src, dst, kind) in [
            (1, 0, "CALLS"),
            (0, 1, "CALLS"),
            (2, 1, "CALLS"),
            (3, 0, "REFERENCES"),
        ] {
            g.edges.push(Edge {
                src,
                dst,
                kind: kind.into(),
                site: Span::default(),
                file: 0,
                evidence: "resolved".into(),
            });
        }
        for (start, target) in targets.iter().enumerate() {
            g.endpoints.push(Endpoint {
                owner:Some("send".into()), path:"app.py".into(), kind:"HTTP_CALL".into(),
                contract:String::new(), site:Span{start,..Span::default()},
                outbound:Some(serde_json::from_value(json!({
                    "client":"requests","method":"GET","target":target,"host":"api.test","resolution":"literal"
                })).unwrap()),
            });
        }
        g.index();
        g
    }

    #[test]
    fn reverse_follows_calls_in_caller_order_and_respects_depth() {
        let g = graph(&["https://api.test/orders"]);
        let result = reverse(&g, "API.TEST", 2);
        assert_eq!(result["affected_symbols"].as_array().unwrap().len(), 3);
        assert_eq!(result["entry_points"], result["candidate_tests"]);
        let via = &result["candidate_tests"][0]["via"];
        assert_eq!(via[0]["from"], "test_send");
        assert_eq!(via[0]["to"], "wrapper");
        assert_eq!(via[1]["to"], "send");
        assert_eq!(result["truncated"], false);
        let limited = reverse(&g, "requests", 1);
        assert_eq!(limited["truncated"], true);
        assert_eq!(limited["entry_points"], json!([]));
        assert_eq!(reverse(&g, "https://api.test/orders", 0)["total"], 1);
        assert_eq!(reverse(&g, "api", 3)["status"], "no_match");
    }

    #[test]
    fn diff_cancels_duplicates_before_pairing_and_ignores_location_and_provenance() {
        let old = graph(&["a", "a", "b"]);
        let mut new = graph(&["b", "c", "a"]);
        new.endpoints[0]
            .outbound
            .as_mut()
            .unwrap()
            .provenance
            .push("alias".into());
        let delta = diff(&old, &new);
        assert_eq!(delta["change_count"], 1);
        assert_eq!(delta["changed"], 1);
        assert_eq!(delta["changes"][0]["before"]["target"], "a");
        assert_eq!(delta["changes"][0]["after"]["target"], "c");
        let ambiguous = diff(&old, &graph(&["b", "c", "d"]));
        assert_eq!(ambiguous["changed"], 0);
        assert_eq!(ambiguous["added"], 2);
        assert_eq!(ambiguous["removed"], 2);
    }

    #[test]
    fn exhausted_edge_budget_does_not_create_an_entry_point() {
        let mut g = graph(&["a"]);
        let reference = g.edges.pop().unwrap();
        g.edges = vec![reference; EDGE_LIMIT + 1];
        g.index();
        let result = reverse(&g, "a", 1);
        assert_eq!(result["examined"], EDGE_LIMIT);
        assert_eq!(result["truncated"], true);
        assert_eq!(result["entry_points"], json!([]));
    }

    #[test]
    fn multiple_owners_use_the_nearest_site() {
        let mut g = graph(&["a", "b"]);
        g.endpoints[1].owner = Some("wrapper".into());
        let result = reverse(&g, "requests", 1);
        assert_eq!(result["candidate_tests"][0]["owner"], "wrapper");
        assert_eq!(result["candidate_tests"][0]["distance"], 1);
        assert_eq!(result["truncated"], false);
    }

    #[test]
    fn sql_verb_is_part_of_the_operation() {
        let mut old = graph(&["a"]);
        let mut new = graph(&["a"]);
        for (g, verb) in [(&mut old, "SELECT"), (&mut new, "UPDATE")] {
            let call = g.endpoints[0].outbound.as_mut().unwrap();
            call.category = crate::syntax::Category::Database;
            call.sql_verb = Some(verb.into());
        }
        assert_eq!(diff(&old, &new)["changed"], 1);
    }

    #[test]
    fn diff_skips_pending_paths_and_counts_beyond_page() {
        let old = graph(&["a"; SITE_LIMIT + 1]);
        let mut new = graph(&[]);
        let delta = diff(&old, &new);
        assert_eq!(delta["removed"], SITE_LIMIT + 1);
        assert_eq!(delta["changes"].as_array().unwrap().len(), SITE_LIMIT);
        assert_eq!(delta["truncated"], true);
        new.files[0].pending = true;
        let pending = diff(&old, &new);
        assert_eq!(pending["incomplete"], true);
        assert_eq!(pending["removed"], 0);
    }
}
