use crate::{
    analytics,
    graph::{Edge, Graph},
    retrieval,
    store::{self, Revision, Workspace},
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    time::{SystemTime, UNIX_EPOCH},
};

fn limit() -> usize {
    20
}
fn depth() -> usize {
    2
}
fn hops() -> usize {
    6
}
fn budget() -> usize {
    2000
}
fn feature() -> String {
    "feature".into()
}
fn backward() -> String {
    "backward".into()
}
fn calls() -> String {
    "CALLS".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, Subcommand, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Inspect the published inventory and outstanding gaps.
    Status,
    /// Find symbols by key, issue text, path or one-based line and UTF-8 byte column.
    Search {
        #[arg(default_value = "")]
        #[serde(default)]
        query: String,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        line: Option<usize>,
        #[arg(long)]
        column: Option<usize>,
        #[arg(long, default_value_t = 20)]
        #[serde(default = "limit")]
        limit: usize,
    },
    /// Get source and witnesses for a symbol, issue or literal error. Use task=bug for fixes. A test matched by name alone has no verified call path.
    Context {
        query: String,
        #[arg(long, default_value_t = 2000)]
        #[serde(default = "budget")]
        tokens: usize,
        #[arg(long, default_value = "feature")]
        #[serde(default = "feature")]
        task: String,
    },
    /// Walk incoming dependencies, trace callers and tests for an external host, target or client, or compare two snapshots including external changes.
    Impact {
        symbol: Option<String>,
        /// Exact hostname, URL, resource name or client.
        #[arg(long)]
        external: Option<String>,
        #[arg(long)]
        #[serde(default)]
        diff: bool,
        #[arg(long, default_value_t = 2)]
        #[serde(default = "depth")]
        depth: usize,
    },
    /// Shortest directed path with witnessed hops. Relations are comma-separated.
    Trace {
        from: String,
        to: String,
        #[arg(long, default_value_t = 6)]
        #[serde(default = "hops")]
        hops: usize,
        #[arg(long, default_value = "CALLS")]
        #[serde(default = "calls")]
        relations: String,
    },
    /// Read more sites or source from a signed continuation.
    Expand { handle: String },
    /// Analyze cycles, dominators, communities, centrality, min_cut, similarity, links, history, contracts, external or gaps. Use external to find HTTP, database, queue and cloud calls, optionally following wrappers from a symbol. Supply symbol for dominators, similarity, links and history.
    Analyze {
        method: String,
        symbol: Option<String>,
        /// Filter external sites by category before limiting the result.
        #[arg(long)]
        category: Option<crate::syntax::Category>,
        /// Exact HTTP hostname, including a port if present.
        #[arg(long)]
        host: Option<String>,
        /// Exact client label.
        #[arg(long)]
        client: Option<String>,
        /// Exact HTTP target or named resource.
        #[arg(long)]
        target: Option<String>,
        /// Workspace-relative directory, including descendants.
        #[arg(long)]
        directory: Option<String>,
        /// HTTP method, SDK operation or SQL verb.
        #[arg(long)]
        operation: Option<String>,
        /// Group external sites by system, category, client, host, target, operation or directory.
        #[arg(long)]
        group_by: Option<String>,
        /// Start at this zero-based row in the filtered or grouped inventory. Pin view when paging.
        #[arg(long, default_value_t = 0)]
        #[serde(default)]
        offset: usize,
        #[arg(long, default_value_t = 20)]
        #[serde(default = "limit")]
        limit: usize,
        #[arg(long, default_value = "CALLS")]
        #[serde(default = "calls")]
        relations: String,
    },
    /// On-demand intraprocedural statement slice from a one-based line.
    Slice {
        path: String,
        line: usize,
        #[arg(long, default_value = "backward")]
        #[serde(default = "backward")]
        direction: String,
    },
}

/// One reader per client. A warm reader only reloads CSR and symbol maps when the generation changes.
pub struct Reader {
    /// Library clients can compare retrieval methods on the same cached snapshot.
    pub strategy: retrieval::ContextStrategy,
    workspace: Workspace,
    conn: Connection,
    cache: Option<(u64, Graph)>,
    secret: [u8; 32],
}
impl Workspace {
    pub fn reader(&self) -> Result<Reader> {
        let conn = self.connect()?;
        let secret = conn.query_row("SELECT secret FROM workspace", [], |row| row.get(0))?;
        Ok(Reader {
            strategy: Default::default(),
            workspace: self.clone(),
            conn,
            cache: None,
            secret,
        })
    }
}
impl Reader {
    pub fn query(&mut self, request: &Request, view: Option<&str>) -> Result<Value> {
        let tx = self.conn.transaction()?;
        let Some(revision) = store::current(&tx)? else {
            return Ok(json!({"schema":1,"status":"pending","reason":"build an index first"}));
        };
        if view.is_some_and(|v| v != revision.view) {
            return Ok(json!({"schema":1,"status":"stale_view","view":revision.view}));
        }
        if self
            .cache
            .as_ref()
            .is_none_or(|(n, _)| *n != revision.generation)
        {
            self.cache = Some((
                revision.generation,
                store::load_graph(&tx, revision.generation)?,
            ));
        }
        let read = Read {
            strategy: self.strategy,
            ws: &self.workspace,
            conn: &tx,
            rev: &revision,
            g: &self.cache.as_ref().unwrap().1,
            secret: &self.secret,
            drift: RefCell::default(),
            sources: RefCell::default(),
        };
        let mut result = read.dispatch(request)?;
        read.decorate(&mut result);
        if let Request::Context { tokens, .. } = request {
            retrieval::trim(&mut result, *tokens);
        }
        if serde_json::to_vec(&result)?.len() > 256 * 1024 {
            result = json!({"schema":1,"status":"truncated","view":revision.view,"truncated":true,"reason":"256 KiB response limit; narrow the query or reduce the limit"});
        }
        tx.commit()?;
        Ok(result)
    }
}

pub(crate) struct Read<'a> {
    pub strategy: retrieval::ContextStrategy,
    pub g: &'a Graph,
    pub rev: &'a Revision,
    ws: &'a Workspace,
    conn: &'a Connection,
    secret: &'a [u8; 32],
    drift: RefCell<BTreeMap<usize, bool>>,
    sources: RefCell<HashMap<usize, String>>,
}
pub(crate) fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_owned();
    }
    let end = (0..=n).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0);
    format!("{}…", &s[..end])
}

pub(crate) fn witness(g: &Graph, e: &Edge) -> Value {
    json!({"from":g.symbols[e.src].key,"to":g.symbols[e.dst].key,"kind":e.kind,"evidence":e.evidence,
        "path":g.files[e.file].path,"site":e.site})
}

fn relations(s: &str) -> Result<HashSet<String>> {
    let mut kinds = HashSet::new();
    for k in s.split(',').map(|s| s.trim().to_uppercase()) {
        ensure!(
            matches!(
                k.as_str(),
                "CALLS" | "REFERENCES" | "READS" | "WRITES" | "IMPLEMENTS" | "IMPORTS" | "DECLARES"
            ),
            "unknown relation {k}"
        );
        kinds.insert(k);
    }
    Ok(kinds)
}

/// Match the longest spelled-out function name in a prose query. A single
/// word needs corroboration from a high-ranked name (e.g. a regression test)
/// so a common path component or signature type cannot win on its own.
fn identifiers(
    g: &Graph,
    words: &[&str],
    hits: &[usize],
    inside: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let mut found = Vec::new();
    let names: Vec<_> = hits
        .iter()
        .take(5)
        .map(|&i| store::terms(g.symbols[i].name.rsplit('.').next().unwrap()))
        .collect();
    for len in (1..=words.len().min(6)).rev() {
        for phrase in words.windows(len) {
            if len == 1
                && (phrase[0].len() < 4
                    || !names
                        .iter()
                        .any(|name| name.split_whitespace().any(|w| w == phrase[0])))
            {
                continue;
            }
            let mut camel = phrase[0].to_owned();
            for word in &phrase[1..] {
                let mut chars = word.chars();
                camel.extend(chars.next().unwrap().to_uppercase());
                camel.push_str(chars.as_str());
            }
            for name in [phrase.join("_"), camel]
                .into_iter()
                .take(if len == 1 { 1 } else { 2 })
            {
                let Some(ids) = g.names.get(&name) else {
                    continue;
                };
                let mut matches = ids
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let s = &g.symbols[id];
                        inside(id) && !s.test && matches!(s.kind.as_str(), "function" | "method")
                    })
                    .take(6);
                if len == 1 {
                    if let Some(id) = matches.next()
                        && matches.next().is_none()
                    {
                        found.push(id);
                    }
                } else {
                    found.extend(matches);
                }
            }
        }
        if !found.is_empty() {
            break;
        }
    }
    found
}

pub(crate) fn phrase_keys(text: &str) -> BTreeSet<String> {
    let normalized = store::terms(text);
    let words: Vec<_> = normalized.split_whitespace().take(16).collect();
    (2..=4)
        .flat_map(|size| words.windows(size))
        .filter(|w| w.iter().all(|s| s.len() >= 2))
        .map(|w| w.concat())
        .filter(|key| (5..=96).contains(&key.len()))
        .collect()
}

impl Read<'_> {
    pub fn decorate(&self, result: &mut Value) {
        result["schema"] = json!(1);
        result["view"] = json!(self.rev.view);
        result["basis"] = json!(if self.rev.checker {
            "static+typescript"
        } else {
            "static"
        });
        if result.get("status").is_none() {
            result["status"] = json!("ok")
        }
        let drift: Vec<_> = self
            .drift
            .borrow()
            .iter()
            .filter(|(_, v)| **v)
            .map(|(f, _)| &self.g.files[*f].path)
            .collect();
        if !drift.is_empty() {
            result["drift"] = json!(drift);
            if result["status"] == "ok" {
                result["status"] = json!("partial")
            }
        }
        if !self.rev.pending.is_empty() || !self.rev.skipped.is_empty() {
            result["incomplete"] =
                json!({"pending":self.rev.pending.len(),"skipped":self.rev.skipped.len()});
        }
    }

    fn dispatch(&self, r: &Request) -> Result<Value> {
        match r {
            Request::Status => Ok(
                json!({"revision":self.rev,"limitations":["static dependencies only","test candidates do not establish coverage","dynamic or external calls may be unresolved"]}),
            ),
            Request::Search {
                query,
                path,
                line,
                column,
                limit,
            } => self.search(query, path.as_deref(), *line, *column, *limit),
            Request::Context {
                query,
                tokens,
                task,
            } => retrieval::context(self, query, *tokens, task),
            Request::Trace {
                from,
                to,
                hops,
                relations: kinds,
            } => {
                let a = match self.one(from) {
                    Ok(id) => id,
                    Err(v) => return Ok(v),
                };
                let b = match self.one(to) {
                    Ok(id) => id,
                    Err(v) => return Ok(v),
                };
                ensure!(*hops <= 16, "hops must be 0..16");
                Ok(trace(self.g, a, b, *hops, &relations(kinds)?))
            }
            Request::Impact {
                symbol,
                external,
                diff,
                depth,
            } => {
                ensure!((1..=8).contains(depth), "depth must be 1..8");
                if let Some(target) = external {
                    ensure!(
                        !*diff && symbol.is_none() && !target.trim().is_empty(),
                        "provide an external target without a symbol or diff"
                    );
                    return Ok(crate::dependencies::reverse(self.g, target.trim(), *depth));
                }
                if *diff {
                    ensure!(symbol.is_none(), "use either symbol or diff");
                    return self.diff(*depth);
                }
                let id = match self.one(
                    symbol
                        .as_deref()
                        .context("provide a symbol, external target or diff")?,
                ) {
                    Ok(id) => id,
                    Err(v) => return Ok(v),
                };
                let mut v = impact(self.g, &[id], *depth);
                v["anchor"] = json!(self.g.symbols[id].key);
                v["handles"] = self.handles(id);
                let mut observed = self.coverage(id, 25)?;
                if observed.len() > 24 {
                    v["truncated"] = json!(true);
                    observed.truncate(24)
                }
                v["observations"] = json!(observed);
                if self.g.files[self.g.symbols[id].file].pending {
                    v["status"] = json!("pending")
                }
                self.check(self.g.symbols[id].file);
                Ok(v)
            }
            Request::Expand { handle } => self.expand(handle),
            Request::Analyze {
                method,
                symbol,
                category,
                host,
                client,
                target,
                directory,
                operation,
                group_by,
                offset,
                limit,
                relations: kinds,
            } => {
                ensure!(
                    method == "external"
                        || (category.is_none()
                            && *offset == 0
                            && [host, client, target, directory, operation, group_by]
                                .iter()
                                .all(|f| f.is_none())),
                    "external filters, grouping and pagination require method external"
                );
                ensure!((1..=100).contains(limit), "limit must be 1..100");
                let id = if let Some(name) = symbol {
                    match self.one(name) {
                        Ok(i) => Some(i),
                        Err(v) => return Ok(v),
                    }
                } else {
                    None
                };
                if method == "history" {
                    let id = id.context("history requires a symbol or file")?;
                    let Some(base) = self.rev.base_commit.as_deref() else {
                        return Ok(
                            json!({"status":"unsupported","reason":"no Git commit in this snapshot"}),
                        );
                    };
                    return crate::history::history_at(
                        &self.ws.root,
                        self.g.path(id),
                        *limit,
                        base,
                    );
                }
                if method == "contracts" {
                    return Ok(crate::evidence::contracts(self.g, id, *limit));
                }
                if method == "external" {
                    return crate::external::report(
                        self.g,
                        id,
                        *limit,
                        &crate::external::Inventory {
                            category: *category,
                            host: host.as_deref(),
                            client: client.as_deref(),
                            target: target.as_deref(),
                            directory: directory.as_deref(),
                            operation: operation.as_deref(),
                            group_by: group_by.as_deref(),
                            offset: *offset,
                        },
                    );
                }
                if method == "gaps" {
                    let mut gaps = self
                        .g
                        .gaps
                        .iter()
                        .filter(|u| id.is_none_or(|i| u.owner == i));
                    let items=gaps.by_ref().take(*limit).map(|u|json!({
                        "owner":self.g.symbols[u.owner].key,"target":clip(&u.target,256),"kind":u.kind,"site":u.site,
                        "candidates":u.candidates.iter().take(10).map(|&i|&self.g.symbols[i].key).collect::<Vec<_>>()
                    })).collect::<Vec<_>>();
                    return Ok(
                        json!({"method":"gaps","sites":items,"truncated":gaps.next().is_some()}),
                    );
                }
                let kinds = relations(kinds)?;
                // Exclude file nodes from a function graph and vice versa.
                let modules = kinds.contains("IMPORTS") || kinds.contains("DECLARES");
                let mixed = kinds.contains("DECLARES") || (modules && kinds.len() > 1);
                let mut keys = Vec::new();
                let mut indices = HashMap::new();
                for (i, s) in self.g.symbols.iter().enumerate() {
                    let file = s.key.ends_with("#<module>");
                    if !mixed && file != modules {
                        continue;
                    }
                    indices.insert(i, keys.len());
                    keys.push(s.key.clone());
                }
                let edges: Vec<_> = self
                    .g
                    .edges
                    .iter()
                    .filter(|e| kinds.contains(&e.kind))
                    .filter_map(|e| Some((*indices.get(&e.src)?, *indices.get(&e.dst)?)))
                    .collect();
                let mut data = analytics::analyze(
                    method,
                    &keys,
                    &edges,
                    id.and_then(|i| indices.get(&i).copied()),
                    *limit,
                )?;
                data["nodes"] = json!(keys.len());
                data["sites"] = json!(edges.len());
                if data["partial"] == true {
                    data["status"] = json!("partial")
                }
                Ok(data)
            }
            Request::Slice {
                path,
                line,
                direction,
            } => {
                let Some(f) = self.g.files.iter().position(|f| &f.path == path) else {
                    return Ok(json!({"status":"no_match"}));
                };
                if !self.check(f) {
                    return Ok(json!({"status":"partial","reason":"file changed since indexing"}));
                }
                let raw = self.source(f)?;
                let mut v = crate::slice::slice(path, &raw, *line, direction)?;
                v["basis_detail"] = json!(
                    "local syntactic def-use and control approximation; excludes cross-function effects"
                );
                Ok(v)
            }
        }
    }
    pub fn coverage(&self, id: usize, limit: usize) -> Result<Vec<Value>> {
        if self.rev.observations == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT data FROM observation WHERE rev=? AND target=? ORDER BY site LIMIT ?",
        )?;
        stmt.query_map(
            params![self.rev.generation, self.g.symbols[id].key, limit],
            |r| r.get::<_, String>(0),
        )?
        .map(|row| Ok(serde_json::from_str(&row?)?))
        .collect()
    }
    fn check(&self, f: usize) -> bool {
        !*self
            .drift
            .borrow_mut()
            .entry(f)
            .or_insert_with(|| self.ws.drifted(&self.g.files[f]))
    }
    fn source(&self, f: usize) -> Result<String> {
        let hash = &self.g.files[f].hash;
        let s: String =
            self.conn
                .query_row("SELECT source FROM blob WHERE hash=?", [hash], |r| r.get(0))?;
        ensure!(
            &crate::graph::digest(&s) == hash,
            "stored source failed hash check"
        );
        Ok(s)
    }
    pub fn excerpt(
        &self,
        f: usize,
        first: usize,
        last: usize,
        bytes: usize,
    ) -> Result<Option<Value>> {
        if !self.check(f) {
            return Ok(None);
        }
        let mut cache = self.sources.borrow_mut();
        if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(f) {
            e.insert(self.source(f)?);
        }
        let s = &cache[&f];
        let mut lines = Vec::new();
        let mut size = 0;
        for line in s
            .lines()
            .skip(first.saturating_sub(1))
            .take(last.saturating_sub(first) + 1)
        {
            if size + line.len() > bytes {
                break;
            }
            lines.push(line);
            size += line.len() + 1;
        }
        if lines.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            json!({"path":self.g.files[f].path,"line":first,"end_line":first+lines.len()-1,"text":lines.join("\n")}),
        ))
    }
    /// Search only the indexed symbol. Offset and line stay in the same
    /// generation even if the worktree changes during this request.
    pub fn match_line(&self, id: usize, literal: &str, compound: bool) -> Result<Option<usize>> {
        let s = &self.g.symbols[id];
        let mut cache = self.sources.borrow_mut();
        if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(s.file) {
            e.insert(self.source(s.file)?);
        }
        let body = &cache[&s.file][s.span.start..s.span.end];
        let offset = if compound {
            let keys = phrase_keys(literal);
            store::compounds(body)
                .find(|(_, name)| keys.contains(name))
                .map(|p| p.0)
        } else {
            body.find(literal)
        };
        Ok(offset.map(|i| s.span.line + body[..i].bytes().filter(|&b| b == b'\n').count()))
    }
    fn describe(&self, id: usize) -> Value {
        let s = &self.g.symbols[id];
        json!({"key":s.key,"kind":s.kind,"path":self.g.path(id),"span":s.span,"signature":clip(&s.signature,350),"source_hash":self.g.files[s.file].hash,
            "test":s.test,"pending":self.g.files[s.file].pending})
    }
    pub fn one(&self, name: &str) -> Result<usize, Value> {
        let ids = self.g.candidates(name);
        match ids.as_slice() {
            [] => Err(json!({"status":"no_match","query":name})),
            [id] => Ok(*id),
            _ => Err(
                json!({"status":"ambiguous","query":name,"choices":ids.iter().take(20).map(|&i|self.describe(i)).collect::<Vec<_>>(),"total":ids.len()}),
            ),
        }
    }

    /// Reciprocal-rank fusion over exact names, BM25 and literal source matches.
    pub fn rank(
        &self,
        text: &str,
        path: Option<&str>,
    ) -> Result<Vec<(usize, f64, Vec<&'static str>)>> {
        self.rank_with_options(text, path, false)
    }

    /// A test named after an API can still be useful when a custom macro
    /// or dynamic receiver prevents static binding. This never adds an edge.
    pub fn named_test(&self, id: usize) -> Result<Option<usize>> {
        let symbol = &self.g.symbols[id];
        let name = symbol.name.rsplit('.').next().unwrap();
        if name.len() < 4
            || !matches!(symbol.kind.as_str(), "function" | "method")
            || symbol.test
            || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
            || self.g.names[name]
                .iter()
                .filter(|&&i| !self.g.symbols[i].test)
                .count()
                != 1
        {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare(
            "SELECT rowid-1 FROM search WHERE search MATCH ? ORDER BY bm25(search),rowid LIMIT 24",
        )?;
        let hits = stmt.query_map([format!("name:\"{name}\"")], |row| row.get::<_, usize>(0))?;
        for hit in hits {
            let i = hit?;
            if self.g.symbols[i].test {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    pub fn rank_with_options(
        &self,
        text: &str,
        path: Option<&str>,
        include_related: bool,
    ) -> Result<Vec<(usize, f64, Vec<&'static str>)>> {
        ensure!(text.len() <= 4096, "query too long");
        let mut scores = BTreeMap::<usize, (f64, Vec<&str>)>::new();
        let inside = |i| path.is_none_or(|p| self.g.path(i).starts_with(p));
        let mut add = |ids: Vec<usize>, why: &'static str| {
            let mut seen = HashSet::new();
            for (rank, id) in ids
                .into_iter()
                .filter(|&i| inside(i) && seen.insert(i))
                .take(20)
                .enumerate()
            {
                let (score, reasons) = scores.entry(id).or_default();
                *score += 1.0 / (61 + rank) as f64;
                reasons.push(why);
            }
        };
        let exact = self.g.candidates(text);
        let prose = exact.is_empty() && text.split_whitespace().nth(1).is_some();
        if exact.is_empty()
            && text
                .split_once('#')
                .is_some_and(|(p, _)| store::language(p).is_some())
        {
            return Ok(Vec::new());
        }
        if !include_related && exact.iter().any(|&i| inside(i)) {
            return Ok(exact
                .into_iter()
                .filter(|&i| inside(i))
                .map(|i| (i, 1., vec!["exact"]))
                .collect());
        }
        let text = if !exact.is_empty() {
            add(exact, "exact");
            text.split_once('#').map_or(text, |(_, name)| name)
        } else {
            text
        };
        let tokens = store::terms(text);
        let words: Vec<_> = tokens.split_whitespace().take(16).collect();
        let expr = words
            .iter()
            .copied()
            .filter(|s| s.len() > 1)
            .filter(|s| {
                words.len() < 3
                    || !matches!(
                        *s,
                        "in" | "the" | "and" | "to" | "with" | "for" | "from" | "of" | "on" | "an"
                    )
            })
            .map(|s| {
                if prose && s.len() >= 7 {
                    s.strip_suffix("ing").unwrap_or(s)
                } else {
                    s
                }
            })
            .map(|s| format!("\"{s}\"*"))
            .collect::<Vec<_>>()
            .join(" OR ");
        if !expr.is_empty() {
            let mut stmt=self.conn.prepare("SELECT rowid-1 FROM search WHERE search MATCH ?1 AND substr(path,1,length(?2))=?2 ORDER BY bm25(search,10,2,4,2,4),rowid LIMIT 20")?;
            let hits = stmt
                .query_map(params![expr, path.unwrap_or("")], |r| r.get::<_, usize>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if words.len() > 1 {
                let named = identifiers(self.g, &words, &hits, inside);
                if prose && named.is_empty() {
                    let terms = phrase_keys(text)
                        .into_iter()
                        .map(|s| format!("\"{s}\""))
                        .collect::<Vec<_>>()
                        .join(" OR ");
                    if !terms.is_empty() {
                        let mut stmt=self.conn.prepare("SELECT compound.rowid-1 FROM compound JOIN search ON search.rowid=compound.rowid WHERE compound MATCH ?1 AND substr(search.path,1,length(?2))=?2 ORDER BY bm25(compound),compound.rowid LIMIT 20")?;
                        let body_hits = stmt
                            .query_map(params![terms, path.unwrap_or("")], |r| {
                                r.get::<_, usize>(0)
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        add(body_hits, "body_identifier");
                    }
                }
                add(named, "identifier");
            }
            add(hits, "bm25");
        }
        if text.len() >= 3 {
            let mut stmt=self.conn.prepare("SELECT file.id,instr(blob.source,?1),length(CAST(substr(blob.source,1,instr(blob.source,?1)-1) AS BLOB)) FROM file JOIN blob USING(hash) WHERE rev=?2 AND instr(blob.source,?1)>0 AND substr(path,1,length(?3))=?3 ORDER BY file.id LIMIT 20")?;
            let hits = stmt.query_map(
                params![text, self.rev.generation, path.unwrap_or("")],
                |r| Ok((r.get::<_, usize>(0)?, r.get::<_, usize>(2)?)),
            )?;
            let mut ids = vec![];
            for hit in hits {
                let (f, offset) = hit?;
                // A literal in leading documentation belongs to its declaration.
                let doc = self
                    .g
                    .symbols
                    .iter()
                    .enumerate()
                    .find(|(_, s)| s.file == f && s.docs.contains(text))
                    .map(|(i, _)| i);
                if let Some(id) = doc.or_else(|| self.enclosing(f, offset)) {
                    ids.push(id)
                }
            }
            add(ids, "literal");
        }
        let mut ranked: Vec<_> = scores.into_iter().map(|(i, (s, r))| (i, s, r)).collect();
        ranked.sort_by(|a, b| {
            let priority = |id: usize, why: &[&str]| {
                let compound = why.contains(&"body_identifier");
                (
                    why.contains(&"exact"),
                    why.contains(&"literal") && words.len() > 1,
                    why.contains(&"identifier"),
                    compound
                        && store::terms(&self.g.symbols[id].name)
                            .split_whitespace()
                            .any(|w| w.len() >= 3 && words.contains(&w)),
                    compound,
                )
            };
            priority(b.0, &b.2)
                .cmp(&priority(a.0, &a.2))
                .then_with(|| b.1.total_cmp(&a.1))
                .then(a.0.cmp(&b.0))
        });
        Ok(ranked)
    }
    fn enclosing(&self, file: usize, offset: usize) -> Option<usize> {
        self.g
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, s)| s.file == file && s.span.start <= offset && offset < s.span.end)
            .min_by_key(|(_, s)| (s.span.end - s.span.start, s.key.ends_with("#<module>")))
            .map(|(i, _)| i)
    }
    fn search(
        &self,
        text: &str,
        path: Option<&str>,
        line: Option<usize>,
        column: Option<usize>,
        limit: usize,
    ) -> Result<Value> {
        ensure!((1..=100).contains(&limit), "limit must be 1..100");
        ensure!(column.is_none() || line.is_some(), "column requires line");
        let ranked = if let Some(line) = line {
            ensure!(line > 0 && column != Some(0), "coordinates are one-based");
            let path = path.context("line requires path")?;
            let Some(f) = self.g.files.iter().position(|x| x.path == path) else {
                return Ok(json!({"status":"no_match"}));
            };
            let source = self.source(f)?;
            if source
                .lines()
                .nth(line - 1)
                .is_none_or(|s| column.is_some_and(|c| c > s.len() + 1))
            {
                return Ok(json!({"status":"no_match","reason":"coordinate outside file"}));
            }
            let offset = source
                .split_inclusive('\n')
                .take(line - 1)
                .map(str::len)
                .sum::<usize>()
                + column.unwrap_or(1)
                - 1;
            let target = if column.is_some() {
                self.g
                    .edges
                    .iter()
                    .filter(|e| e.file == f && e.site.start <= offset && offset < e.site.end)
                    .min_by_key(|e| e.site.end - e.site.start)
                    .map(|e| e.dst)
                    .or_else(|| self.enclosing(f, offset))
            } else {
                self.g
                    .symbols
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.file == f && s.span.line <= line && s.span.end_line >= line)
                    .min_by_key(|(_, s)| (s.span.end - s.span.start, s.key.ends_with("#<module>")))
                    .map(|(i, _)| i)
            };
            target
                .into_iter()
                .map(|id| (id, 1., vec!["location"]))
                .collect()
        } else if text.trim().is_empty() {
            let mut ids: Vec<_> = self
                .g
                .symbols
                .iter()
                .enumerate()
                .filter(|(i, s)| {
                    path.is_none_or(|p| self.g.path(*i).starts_with(p))
                        && (path.is_some()
                            || s.exported
                            || s.name == "main"
                            || s.key.ends_with("#<module>"))
                })
                .collect();
            ids.sort_by_key(|(_, s)| (s.name != "main", !s.exported, s.file));
            ids.into_iter().map(|(i, _)| (i, 1., vec!["map"])).collect()
        } else {
            self.rank(text, path)?
        };
        let mut results = vec![];
        for (id, _, why) in ranked.iter().take(limit) {
            let mut v = self.describe(*id);
            v["reasons"] = json!(why);
            v["handle"] = json!(self.sign(*id, "source", 0));
            results.push(v);
        }
        Ok(
            json!({"status":if results.is_empty(){"no_match"}else{"ok"},"results":results,"truncated":ranked.len()>limit,"ambiguous":self.g.candidates(text).len()>1}),
        )
    }
    fn diff(&self, depth: usize) -> Result<Value> {
        if self.rev.generation < 2 {
            return Ok(json!({"status":"no_match","reason":"no previous generation"}));
        }
        let prev = self.rev.generation - 1;
        let old = store::load_graph(self.conn, prev)?;
        let previous: String = self.conn.query_row(
            "SELECT view FROM revision WHERE generation=?",
            [prev],
            |r| r.get(0),
        )?;
        let mut before = vec![];
        let mut after = vec![];
        let mut changes = vec![];
        let mut total = 0;
        let mut keys: Vec<_> = old.keys.keys().chain(self.g.keys.keys()).collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            let a = old.keys.get(key).copied();
            let b = self.g.keys.get(key).copied();
            let kind = match (a, b) {
                (Some(ai), Some(bi)) => {
                    let (x, y) = (&old.symbols[ai], &self.g.symbols[bi]);
                    if x.signature_hash != y.signature_hash || x.exported != y.exported {
                        "signature"
                    } else if x.body_hash != y.body_hash {
                        "body"
                    } else {
                        continue;
                    }
                }
                (None, Some(_)) => "added",
                (Some(_), None) => "removed",
                _ => unreachable!(),
            };
            total += 1;
            if changes.len() >= 50 {
                continue;
            }
            before.extend(a);
            after.extend(b);
            changes.push(json!({"key":key,"change":kind,"before":a.map(|i|old.symbols[i].span),"after":b.map(|i|self.g.symbols[i].span)}));
        }
        let external = crate::dependencies::diff(&old, self.g);
        Ok(
            json!({"previous_view":previous,"changes":changes,"change_count":total,"truncated":total>50 || external["truncated"]==true,
            "external":external,
            "before":impact(&old,&before,depth),"after":impact(self.g,&after,depth)}),
        )
    }
    pub fn sign_source(&self, id: usize) -> String {
        self.sign(id, "source", 0)
    }
    fn sign(&self, id: usize, section: &str, offset: usize) -> String {
        let expires = now() + 1800;
        let data = format!("1:{}:{id}:{section}:{offset}:{expires}", self.rev.view);
        format!(
            "{data}:{}",
            blake3::keyed_hash(self.secret, data.as_bytes()).to_hex()
        )
    }
    pub fn handles(&self, id: usize) -> Value {
        json!({"incoming":self.sign(id,"in",0),"outgoing":self.sign(id,"out",0),"source":self.sign(id,"source",0)})
    }
    fn expand(&self, handle: &str) -> Result<Value> {
        let invalid = || json!({"status":"invalid_handle"});
        let Some((data, mac)) = handle.rsplit_once(':') else {
            return Ok(invalid());
        };
        if blake3::Hash::from_hex(mac).ok()
            != Some(blake3::keyed_hash(self.secret, data.as_bytes()))
        {
            return Ok(invalid());
        }
        let parts: Vec<_> = data.split(':').collect();
        let ["1", view, id, section, offset, expires] = parts.as_slice() else {
            return Ok(invalid());
        };
        if *view != self.rev.view {
            return Ok(json!({"status":"stale_view"}));
        }
        if expires.parse::<u64>()? < now() {
            return Ok(json!({"status":"expired_handle"}));
        }
        let id = id.parse::<usize>()?;
        let offset = offset.parse::<usize>()?;
        let s = &self.g.symbols[id];
        let mut result = json!({"key":s.key,"section":section});
        if *section == "source" {
            let first = s.span.line + offset;
            let last = (first + 39).min(s.span.end_line);
            let Some(excerpt) = self.excerpt(s.file, first, last, 8192)? else {
                return Ok(
                    json!({"status":"partial","reason":"source drift or line exceeds excerpt limit"}),
                );
            };
            let end = excerpt["end_line"].as_u64().unwrap() as usize;
            if end < s.span.end_line {
                result["next"] = json!(self.sign(id, section, end + 1 - s.span.line))
            }
            result["excerpt"] = excerpt;
        } else {
            let row = if *section == "in" {
                self.g.reverse.row(id)
            } else {
                self.g.forward.row(id)
            };
            result["total"] = json!(row.len());
            result["sites"] = json!(
                row.iter()
                    .skip(offset)
                    .take(24)
                    .map(|&i| witness(self.g, &self.g.edges[i]))
                    .collect::<Vec<_>>()
            );
            if offset + 24 < row.len() {
                result["next"] = json!(self.sign(id, section, offset + 24))
            }
        }
        Ok(result)
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn trace(g: &Graph, start: usize, end: usize, hops: usize, kinds: &HashSet<String>) -> Value {
    let mut queue = VecDeque::from([(start, 0usize)]);
    let mut seen = HashSet::from([start]);
    let mut parent = HashMap::new();
    let mut examined = 0;
    let mut truncated = false;
    while let Some((u, d)) = queue.pop_front() {
        if u == end {
            let mut path = vec![];
            let mut node = end;
            while node != start {
                let e: &Edge = &g.edges[parent[&node]];
                path.push(witness(g, e));
                node = e.src;
            }
            path.reverse();
            return json!({"path":path,"hops":path.len(),"examined":examined});
        }
        if d >= hops {
            continue;
        }
        for &i in g.forward.row(u) {
            if examined >= 4000 || seen.len() >= 1000 {
                truncated = true;
                break;
            }
            examined += 1;
            let e = &g.edges[i];
            if kinds.contains(&e.kind) && seen.insert(e.dst) {
                parent.insert(e.dst, i);
                queue.push_back((e.dst, d + 1));
            }
        }
    }
    json!({"status":if truncated{"truncated"}else{"no_match"},"truncated":truncated,"examined":examined,"reason":"no witnessed directed path within relation, hop and work limits"})
}

fn impact(g: &Graph, anchors: &[usize], depth: usize) -> Value {
    let mut seen: HashSet<_> = anchors.iter().copied().collect();
    let mut queue: VecDeque<_> = anchors.iter().map(|&i| (i, 0)).collect();
    let mut callers = vec![];
    let mut tests = vec![];
    let mut consumers = vec![];
    let mut examined = 0;
    let mut truncated = false;
    let mut boundary = 0;
    while let Some((id, d)) = queue.pop_front() {
        if d >= depth {
            boundary += 1;
            continue;
        }
        let row = g.reverse.row(id);
        truncated |= row.len() > 24;
        for &idx in row.iter().take(24) {
            if examined >= 400 || seen.len() >= 100 {
                truncated = true;
                break;
            }
            examined += 1;
            let e = &g.edges[idx];
            if e.kind == "DECLARES" || !seen.insert(e.src) {
                continue;
            }
            let mut v = witness(g, e);
            v["distance"] = json!(d + 1);
            if g.symbols[e.src].test {
                tests.push(v)
            } else if e.kind == "CALLS" {
                callers.push(v)
            } else {
                consumers.push(v)
            }
            queue.push_back((e.src, d + 1));
        }
    }
    json!({"depth":depth,"callers":callers,"consumers":consumers,"candidate_tests":tests,"truncated":truncated,"examined":examined,
        "at_depth_limit":boundary,"unresolved_in_workspace":g.gaps.len(),"limits":["static dependencies; no runtime coverage inferred","24 sites per node, 100 nodes, 400 examined edges"]})
}
