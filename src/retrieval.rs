//! Local retrieval. Only the small explored subgraph participates in ranking.
use crate::{
    graph::Graph,
    query::{Read, clip, witness},
};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Controlled comparisons use the same token counter, source windows and evidence schema.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextStrategy {
    /// Use the measured bug ranking for bug queries and the full pipeline otherwise.
    #[default]
    Auto,
    /// Exact name, BM25 and literal matches without graph traversal.
    Lexical,
    /// Breadth-first discovery order.
    Traversal,
    /// Short weighted paths from the strongest matches, discounting repeated tests.
    Local,
    /// Personalized PageRank alone.
    PageRank,
    /// PageRank with the connector heuristic.
    Connected,
    /// PageRank with diminishing returns per token.
    Diverse,
    /// PageRank, connectors and diminishing returns per token.
    Full,
}

impl ContextStrategy {
    fn choose(self, g: &Graph, task: &str, exact: &[usize]) -> Self {
        if self != Self::Auto {
            return self;
        }
        if task != "bug" {
            return Self::Full;
        }
        // Issue text and direct test witnesses are strong local signals.
        // When an exact API fans out into competing helpers without a
        // directly visible test, use the graph to break discovery-order ties.
        if let [id] = exact
            && !g.symbols[*id].test
            && !has_test(g, *id)
        {
            let callees: HashSet<_> = g
                .forward
                .row(*id)
                .iter()
                .take(24)
                .map(|&i| &g.edges[i])
                .filter(|e| e.kind == "CALLS" && e.dst != *id)
                .map(|e| e.dst)
                .collect();
            if callees.len() >= 3 {
                return Self::PageRank;
            }
        }
        Self::Local
    }
}

fn has_test(g: &Graph, id: usize) -> bool {
    g.reverse.row(id).iter().take(24).any(|&eid| {
        let e = &g.edges[eid];
        e.kind == "CALLS" && g.symbols[e.src].test
    })
}

fn count(v: &Value) -> usize {
    tiktoken_rs::o200k_base_singleton()
        .encode_ordinary(&v.to_string())
        .len()
}
pub fn trim(v: &mut Value, budget: usize) {
    if count(v) <= budget {
        return;
    }
    v["truncated"] = json!(true);
    for name in ["evidence", "choices", "connections", "anchors", "drift"] {
        while count(v) > budget && v[name].as_array().is_some_and(|a| a.len() > 1) {
            v[name].as_array_mut().unwrap().pop();
        }
    }
    if count(v) > budget
        && let Some(first) = v["evidence"].as_array_mut().and_then(|a| a.first_mut())
    {
        first.as_object_mut().unwrap().remove("source");
    }
    if count(v) > budget {
        *v = json!({"view":v["view"],"schema":1,"status":if v["status"]=="ok"{json!("truncated")}else{v["status"].clone()},"truncated":true,"reason":"increase token budget for evidence"});
    }
}

struct Neighborhood {
    nodes: Vec<usize>,
    arcs: Vec<Vec<(usize, f64, usize)>>, // neighbor, transition weight, evidence edge
    truncated: bool,
    examined: usize,
}

fn explore(g: &Graph, anchors: &[usize], task: &str) -> Result<Neighborhood> {
    let (call, back, implement, tests, import) = match task {
        "feature" => (1., 0.6, 0.8, 0.7, 0.3),
        "bug" => (1., 1., 0.5, 1., 0.2),
        "refactor" => (0.8, 1., 1., 0.9, 0.8),
        _ => bail!("task must be feature, bug or refactor"),
    };
    let mut nodes = anchors.to_vec();
    let mut local: HashMap<usize, usize> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let mut queue: VecDeque<_> = (0..nodes.len()).map(|i| (i, 0)).collect();
    let mut arcs = vec![vec![]; nodes.len()];
    let mut seen = HashSet::new();
    let mut truncated = false;
    let mut examined = 0;
    while let Some((idx, depth)) = queue.pop_front() {
        if depth >= 2 {
            continue;
        }
        let u = nodes[idx];
        let (out, inc) = (g.forward.row(u), g.reverse.row(u));
        truncated |= out.len() + inc.len() > 24;
        for &eid in (0..24)
            .flat_map(|i| [out.get(i), inc.get(i)])
            .flatten()
            .take(24)
        {
            if examined >= 400 {
                truncated = true;
                break;
            }
            examined += 1;
            if !seen.insert(eid) {
                continue;
            }
            let e = &g.edges[eid];
            if e.kind == "DECLARES" && !g.symbols[u].key.ends_with("#<module>") {
                continue;
            }
            let v = if u == e.dst { e.src } else { e.dst };
            if !local.contains_key(&v) && nodes.len() >= 100 {
                truncated = true;
                continue;
            }
            local.entry(v).or_insert_with(|| {
                let i = nodes.len();
                nodes.push(v);
                queue.push_back((i, depth + 1));
                arcs.push(vec![]);
                i
            });
            let (a, b) = (local[&e.src], local[&e.dst]);
            let (w, r) = match e.kind.as_str() {
                "CALLS" => (call, if g.symbols[e.src].test { tests } else { back }),
                "IMPLEMENTS" => (implement, implement),
                "IMPORTS" | "DECLARES" => (import, import),
                _ => (0.4, 0.4),
            };
            arcs[a].push((b, w, eid));
            arcs[b].push((a, r, eid));
        }
    }
    Ok(Neighborhood {
        nodes,
        arcs,
        truncated,
        examined,
    })
}

/// Weighted Personalized PageRank with seed redistribution at dangling nodes.
fn pagerank(net: &Neighborhood, seeds: usize) -> Vec<f64> {
    let mut restart = vec![0.; net.nodes.len()];
    for (i, r) in restart.iter_mut().take(seeds).enumerate() {
        *r = 1. / (i + 1) as f64
    }
    let mass: f64 = restart.iter().sum();
    for r in &mut restart {
        *r /= mass
    }
    let mut score = restart.clone();
    let totals: Vec<f64> = net
        .arcs
        .iter()
        .map(|a| a.iter().map(|x| x.1).sum())
        .collect();
    for _ in 0..80 {
        let leaked: f64 = score
            .iter()
            .zip(&totals)
            .filter(|&(_, t)| *t == 0.)
            .map(|(s, _)| s)
            .sum();
        let mut next: Vec<_> = restart.iter().map(|r| r * (0.15 + 0.85 * leaked)).collect();
        for (u, row) in net.arcs.iter().enumerate() {
            for &(v, w, _) in row {
                next[v] += 0.85 * score[u] * w / totals[u]
            }
        }
        let delta: f64 = score.iter().zip(&next).map(|(a, b)| (a - b).abs()).sum();
        score = next;
        if delta < 1e-8 {
            break;
        }
    }
    score
}

/// Score the best one- or two-hop route from a seed. Keep the actual
/// predecessor edge, including when a later seed offers a stronger path.
fn local_paths(net: &Neighborhood, seeds: usize) -> (Vec<f64>, BTreeMap<usize, usize>) {
    let mut scores = vec![0.; net.nodes.len()];
    let mut via = BTreeMap::new();
    for (i, score) in scores.iter_mut().take(seeds).enumerate() {
        *score = 1. / (1 + i) as f64;
    }
    for _ in 0..2 {
        let previous = scores.clone();
        for (i, row) in net.arcs.iter().enumerate() {
            for &(j, weight, edge) in row {
                let score = previous[i] * weight * 0.5;
                // An independently matched regression can also be a direct
                // caller. Keep the stronger of its lexical and graph scores.
                if score > scores[j] {
                    scores[j] = score;
                    via.insert(j, edge);
                }
            }
        }
    }
    (scores, via)
}

/// Rooted prize-collecting Steiner heuristic. Grow a tree by buying the
/// highest positive net-prize shortest path from the current tree.
fn connect(g: &Graph, net: &Neighborhood, scores: &[f64], seeds: usize) -> BTreeMap<usize, usize> {
    let n = net.nodes.len();
    let mut tree = HashSet::from([0]);
    let mut via = BTreeMap::new();
    let prizes: Vec<_> = net
        .nodes
        .iter()
        .enumerate()
        .map(|(i, &u)| {
            18. * scores[i]
                + if i < seeds {
                    4.
                } else if g.symbols[u].test {
                    1.2
                } else {
                    0.
                }
        })
        .collect();
    for _ in 0..16 {
        let mut dist = vec![f64::INFINITY; n];
        let mut prev = vec![None; n];
        let mut visited = vec![false; n];
        for &i in &tree {
            dist[i] = 0.
        }
        while let Some(i) = (0..n)
            .filter(|&i| !visited[i] && dist[i].is_finite())
            .min_by(|&a, &b| dist[a].total_cmp(&dist[b]))
        {
            visited[i] = true;
            for &(j, w, e) in &net.arcs[i] {
                let s = &g.symbols[net.nodes[j]];
                let confidence = if g.edges[e].evidence == "typescript" {
                    1.
                } else {
                    0.85
                };
                let cost = 0.15 / (w * confidence) + s.signature.len().min(500) as f64 / 1800.;
                if dist[i] + cost < dist[j] {
                    dist[j] = dist[i] + cost;
                    prev[j] = Some((i, e))
                }
            }
        }
        let gain = |i: usize| prizes[i] - dist[i];
        let Some(mut i) = (0..n)
            .filter(|i| !tree.contains(i) && gain(*i) > 0.)
            .max_by(|&a, &b| gain(a).total_cmp(&gain(b)))
        else {
            break;
        };
        while let Some((p, e)) = prev[i] {
            if !tree.insert(i) {
                break;
            }
            via.insert(i, e);
            i = p;
        }
    }
    via
}

struct Candidate {
    id: usize,
    value: Value,
    cost: usize,
    relevance: f64,
    role: &'static str,
    file: usize,
    focus: usize,
}

struct Anchors {
    nodes: Vec<usize>,
    literals: HashSet<usize>,
    compounds: HashSet<usize>,
    named_test: Option<usize>,
}

fn find_anchors(
    read: &Read<'_>,
    query: &str,
    task: &str,
    strategy: ContextStrategy,
    exact: Vec<usize>,
) -> Result<Anchors> {
    let g = read.g;
    let named_test = if task == "bug"
        && let [id] = exact.as_slice()
        && (strategy == ContextStrategy::Lexical || !has_test(g, *id))
    {
        read.named_test(*id)?
    } else {
        None
    };
    let mut anchors = exact;
    let mut literals = HashSet::new();
    let mut compounds = HashSet::new();
    if strategy == ContextStrategy::Lexical || anchors.is_empty() {
        let hits = read.rank_with_options(query, None, true)?;
        anchors.clear();
        // Preserve strong same-file matches. Tests and their implementations
        // commonly share a Rust module, as do local helpers and entry points.
        let mut test_seen = false;
        let limit = if strategy == ContextStrategy::Lexical {
            20
        } else {
            3
        };
        for (mut id, _, why) in hits {
            let s = &g.symbols[id];
            if strategy != ContextStrategy::Lexical {
                // A shared error variant may occur in every formatter and
                // classifier. Keep a slot for independent name/doc hits.
                if why.contains(&"body_identifier") && !compounds.is_empty() {
                    continue;
                }
                if s.test && test_seen {
                    continue;
                }
                test_seen |= s.test;
                // A local constant often carries the searchable error or
                // limit. Show the surrounding function and its call graph.
                if s.kind == "constant"
                    && let Some((owner, _)) = s.name.rsplit_once('.')
                    && let Some(&parent) = g.keys.get(&format!("{}#{owner}", g.path(id)))
                {
                    let parent_span = g.symbols[parent].span;
                    if parent_span.start <= s.span.start && s.span.end <= parent_span.end {
                        id = parent;
                    }
                }
                if anchors.contains(&id) {
                    continue;
                }
            }
            if why.contains(&"literal") {
                literals.insert(id);
            } else if why.contains(&"body_identifier") {
                compounds.insert(id);
            }
            anchors.push(id);
            if anchors.len() == limit {
                break;
            }
        }
    }
    if let Some(test) = named_test {
        anchors.retain(|&i| i != test);
        anchors.insert(1, test);
        anchors.truncate(20);
    }
    Ok(Anchors {
        nodes: anchors,
        literals,
        compounds,
        named_test,
    })
}

impl Candidate {
    fn shorten(&mut self) {
        let Some(source) = self.value.get_mut("source") else {
            return;
        };
        let start = source["line"].as_u64().unwrap() as usize;
        let end = source["end_line"].as_u64().unwrap() as usize;
        if end < start + 3 {
            return;
        }
        let first = self.focus.saturating_sub(1).clamp(start, end - 2);
        source["text"] = json!(
            source["text"]
                .as_str()
                .unwrap()
                .split('\n')
                .skip(first - start)
                .take(3)
                .collect::<Vec<_>>()
                .join("\n")
        );
        source["line"] = json!(first);
        source["end_line"] = json!(first + 2);
        self.cost = count(&self.value) + 1;
    }

    fn load(&mut self, read: &Read<'_>, symbol_id: usize, tokens: usize) -> Result<()> {
        let s = &read.g.symbols[symbol_id];
        let first = self.focus.saturating_sub(2).max(s.span.line);
        let last = s.span.end_line.min(
            self.focus
                + if self.id == 0 {
                    (tokens / 80).min(15)
                } else {
                    4
                },
        );
        let bytes = if self.id == 0 { 2600 } else { 900 };
        let mut source = read.excerpt(s.file, first, last, bytes)?;
        // A long line before the match can exhaust the byte allowance.
        if first < self.focus
            && source
                .as_ref()
                .and_then(|v| v["end_line"].as_u64())
                .is_none_or(|end| end < self.focus as u64)
        {
            source = read.excerpt(s.file, self.focus, last, bytes)?;
        }
        if let Some(source) = source {
            self.value["source"] = source;
        } else {
            self.value["signature"] = json!(clip(&s.signature, 250));
        }
        self.cost = count(&self.value) + 1;
        Ok(())
    }
}

pub fn context(read: &Read<'_>, query: &str, tokens: usize, task: &str) -> Result<Value> {
    ensure!((256..=16000).contains(&tokens), "tokens must be 256..16000");
    ensure!(
        !query.trim().is_empty(),
        "context requires a symbol or issue text"
    );
    ensure!(
        matches!(task, "bug" | "feature" | "refactor"),
        "task must be feature, bug or refactor"
    );
    let g = read.g;
    let exact = g.candidates(query);
    if exact.len() > 1 {
        return Ok(read.one(query).unwrap_err());
    }
    let strategy = read.strategy.choose(g, task, &exact);
    let Anchors {
        nodes: anchors,
        literals,
        compounds,
        named_test,
    } = find_anchors(read, query, task, strategy, exact)?;
    if anchors.is_empty() {
        return Ok(json!({"status":"no_match"}));
    }
    let net = if strategy == ContextStrategy::Lexical {
        Neighborhood {
            nodes: anchors.clone(),
            arcs: vec![vec![]; anchors.len()],
            truncated: false,
            examined: 0,
        }
    } else {
        explore(g, &anchors, task)?
    };
    let seeds = if strategy == ContextStrategy::Lexical {
        1
    } else {
        anchors.len()
    };
    let (scores, via) = match strategy {
        ContextStrategy::Lexical | ContextStrategy::Traversal => (
            (1..=net.nodes.len()).map(|i| 1. / i as f64).collect(),
            BTreeMap::new(),
        ),
        ContextStrategy::Local => local_paths(&net, seeds),
        _ => {
            let scores = pagerank(&net, seeds);
            let via = if matches!(strategy, ContextStrategy::Connected | ContextStrategy::Full) {
                connect(g, &net, &scores, seeds)
            } else {
                BTreeMap::new()
            };
            (scores, via)
        }
    };
    let mut candidates = Vec::new();
    for (i, &id) in net.nodes.iter().enumerate() {
        let s = &g.symbols[id];
        let role = if s.test {
            "candidate_test"
        } else if i < anchors.len() {
            "definition"
        } else {
            "dependency"
        };
        let witness_id = via
            .get(&i)
            .copied()
            .or_else(|| net.arcs[i].first().map(|a| a.2));
        let mut value = json!({"key":s.key,"role":role,"span":s.span,"rank":(scores[i]*100000.).round()/100000.});
        if named_test == Some(id) {
            value["matched_by"] = json!("test_name");
        }
        let mut focus = s.span.line;
        if (literals.contains(&id) || compounds.contains(&id))
            && let Some(line) = read.match_line(id, query, compounds.contains(&id))?
        {
            focus = line;
            if compounds.contains(&id) {
                value["matched_by"] = json!("body_identifier");
            }
        }
        if i >= anchors.len()
            && let Some(edge) = witness_id
        {
            let e = &g.edges[edge];
            if e.src == id {
                focus = e.site.line
            }
            value["via"] = witness(g, e);
        }
        let relevance = if strategy == ContextStrategy::Local {
            scores[i]
        } else {
            4. * scores[i]
                + if i == 0 {
                    100.
                } else if i < seeds {
                    1.5
                } else if via.contains_key(&i) {
                    0.5
                } else {
                    0.
                }
        };
        let mut candidate = Candidate {
            id: i,
            value,
            cost: 0,
            relevance,
            role,
            file: s.file,
            focus,
        };
        // Only cost-based strategies need every excerpt before ranking.
        if i == 0 || matches!(strategy, ContextStrategy::Full | ContextStrategy::Diverse) {
            candidate.load(read, id, tokens)?;
        }
        candidates.push(candidate);
    }
    let mut result = json!({"task":task,"strategy":strategy,"token_budget":tokens,"tokenizer":"o200k_base","anchors":anchors.iter().take(seeds).map(|&id|&g.symbols[id].key).collect::<Vec<_>>(),
        "examined":net.examined,"truncated":net.truncated,"evidence":[],"unresolved_in_workspace":g.gaps.len(),"handle":read.sign_source(anchors[0])});
    if tokens >= 800 && read.rev.observations > 0 {
        let observations = json!(read.coverage(anchors[0], 3)?);
        if count(&observations) < tokens / 4 {
            result["observations"] = observations
        }
    }
    if tokens < 800 {
        result.as_object_mut().unwrap().remove("handle");
    }
    read.decorate(&mut result);
    let mut remaining = tokens.saturating_sub(count(&result) + 5);
    // Fit the lead definition before comparing any cheaper neighbors. Use
    // complete lines around the match so a short budget still shows the hit.
    let lead = &mut candidates[0];
    if lead.cost > remaining {
        let s = &g.symbols[net.nodes[0]];
        for extra in [7, 3, 1, 0] {
            let last = s.span.end_line.min(lead.focus + extra);
            if let Some(source) = read.excerpt(s.file, lead.focus, last, 2600)? {
                lead.value["source"] = source;
                lead.cost = count(&lead.value) + 1;
                if lead.cost <= remaining {
                    break;
                }
            }
        }
        if lead.cost > remaining {
            lead.value.as_object_mut().unwrap().remove("source");
            lead.value["signature"] = json!(clip(&s.signature, 180));
            lead.cost = count(&lead.value) + 1;
        }
    }
    let mut files = HashMap::<usize, usize>::new();
    let mut roles = HashMap::<&str, usize>::new();
    let mut covered = HashSet::new();
    let mut evidence = vec![];
    let mut skipped = 0;
    // Greedy marginal gain per token. Harmonic file and role rewards are
    // concave in coverage, so duplicates have diminishing marginal utility.
    while !candidates.is_empty() && remaining >= 32 {
        let utility = |c: &Candidate| {
            if strategy == ContextStrategy::Local {
                let prior_tests = roles.get("candidate_test").copied().unwrap_or(0);
                return if c.role == "candidate_test" {
                    c.relevance / (1 + prior_tests) as f64
                } else {
                    c.relevance
                };
            }
            if !matches!(strategy, ContextStrategy::Diverse | ContextStrategy::Full) {
                return c.relevance;
            }
            let diversity = 0.65 / (1 + files.get(&c.file).copied().unwrap_or(0)) as f64;
            let coverage = if c.role == "candidate_test" { 1.2 } else { 0.5 }
                / (1 + roles.get(c.role).copied().unwrap_or(0)) as f64;
            (c.relevance + diversity + coverage) / c.cost as f64
        };
        let Some(index) = (0..candidates.len())
            .filter(|&i| candidates[i].cost <= remaining)
            .max_by(|&i, &j| {
                utility(&candidates[i])
                    .total_cmp(&utility(&candidates[j]))
                    .then_with(|| {
                        let first_test = |idx: usize| {
                            strategy == ContextStrategy::Local
                                && !roles.contains_key("candidate_test")
                                && candidates[idx].role == "candidate_test"
                        };
                        first_test(i).cmp(&first_test(j))
                    })
                    .then(j.cmp(&i))
            })
        else {
            break;
        };
        let mut c = candidates.remove(index);
        if c.cost == 0 {
            c.load(read, net.nodes[c.id], tokens)?;
            if c.cost > remaining {
                c.shorten();
            }
            if c.cost > remaining {
                // Avoid loading an entire high-fanout neighborhood just to
                // fill the tail of the budget with one tiny excerpt.
                skipped += 1;
                if skipped == 4 {
                    break;
                }
                continue;
            }
        }
        skipped = 0;
        // Keep the contiguous, previously unseen lines around this witness.
        // A second symbol on the same line still gets its own site metadata.
        if let Some(source) = c.value.get_mut("source") {
            let start = source["line"].as_u64().unwrap() as usize;
            let end = source["end_line"].as_u64().unwrap() as usize;
            let focus = c.focus.clamp(start, end);
            if covered.contains(&(c.file, focus)) {
                c.value.as_object_mut().unwrap().remove("source");
            } else {
                let mut first = focus;
                let mut last = focus;
                while first > start && !covered.contains(&(c.file, first - 1)) {
                    first -= 1;
                }
                while last < end && !covered.contains(&(c.file, last + 1)) {
                    last += 1;
                }
                if (first, last) != (start, end) {
                    source["text"] = json!(
                        source["text"]
                            .as_str()
                            .unwrap()
                            .split('\n')
                            .skip(first - start)
                            .take(last - first + 1)
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                    source["line"] = json!(first);
                    source["end_line"] = json!(last);
                }
                covered.extend((first..=last).map(|line| (c.file, line)));
            }
            c.cost = (count(&c.value) + 1).min(c.cost);
        }
        remaining -= c.cost;
        *files.entry(c.file).or_default() += 1;
        *roles.entry(c.role).or_default() += 1;
        evidence.push(c.value);
    }
    result["truncated"] = json!(net.truncated || evidence.len() < net.nodes.len());
    result["evidence"] = json!(evidence);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_rank_retains_the_witness_for_the_strongest_route() {
        let net = Neighborhood {
            nodes: vec![10, 11, 12, 13],
            arcs: vec![
                vec![(1, 1., 1), (2, 0.2, 2)],
                vec![(2, 1., 3)],
                vec![(3, 1., 4)],
                vec![],
            ],
            truncated: false,
            examined: 4,
        };
        let (scores, via) = local_paths(&net, 1);
        assert_eq!(scores, vec![1., 0.5, 0.25, 0.05]);
        assert_eq!(via[&2], 3);
        assert_eq!(via[&3], 4);
    }
    #[test]
    fn personalization_and_dangling_mass() {
        let net = Neighborhood {
            nodes: vec![0, 1, 2, 3],
            arcs: vec![vec![(1, 1., 0), (2, 0.1, 1)], vec![], vec![], vec![]],
            truncated: false,
            examined: 2,
        };
        let r = pagerank(&net, 1);
        assert!((r.iter().sum::<f64>() - 1.).abs() < 1e-8);
        assert!(r[0] > r[1] && r[1] > r[2] && r[3] == 0.);
    }
    #[test]
    fn steiner_buys_connectors_and_skips_low_prize_leaf() {
        let input = crate::graph::Input {
            meta: crate::graph::File {
                path: "a.ts".into(),
                language: "typescript".into(),
                pending: false,
                hash: "".into(),
                overlay: false,
            },
            source: "function a(){b();log()} function b(){c()} function c(){} function log(){}"
                .into(),
            unit: crate::syntax::Unit::default(),
        };
        let unit = crate::typescript::extract("a.ts", &input.source).unwrap();
        let g = crate::graph::assemble(
            &[crate::graph::Input { unit, ..input }],
            &Default::default(),
        );
        let net = explore(&g, &[1, 3], "feature").unwrap();
        let scores: Vec<_> = net
            .nodes
            .iter()
            .map(|&id| if id == 1 || id == 3 { 0.5 } else { 0. })
            .collect();
        let tree = connect(&g, &net, &scores, 2);
        let chosen: HashSet<_> = tree.keys().map(|&i| net.nodes[i]).collect();
        assert_eq!(chosen, HashSet::from([2, 3]));
    }
}
