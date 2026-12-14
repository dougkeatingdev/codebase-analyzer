//! External sites are evidence about the caller. They never create a CALLS edge
//! to a putative service just because a route has a similar spelling.
use crate::graph::Graph;
use crate::syntax::{Boundary, Category, Def, Outbound, Span};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};

#[derive(Debug, Clone)]
pub(crate) struct HttpCall {
    pub client: &'static str,
    pub method: Option<String>,
    pub url: Option<String>,
    pub site: Span,
}

/// Service detectors select operations from a fixed vocabulary. The only
/// argument allowed across this boundary is a resource identifier.
#[derive(Debug, Clone)]
pub(crate) struct ServiceCall {
    pub sql_verb: Option<String>,
    pub client: &'static str,
    pub category: Category,
    pub operation: String,
    pub resource: Option<String>,
    pub site: Span,
}

/// The public resource field is the same in boto3 and AWS JS SDK v3.
/// A command belongs to its specific client. Do not pair arbitrary send()
/// calls or arbitrary SDK arguments with a resource name.
pub(crate) fn aws_operation(service: &str, operation: &str) -> Option<(Category, &'static str)> {
    if operation.len() > 48 {
        return None;
    }
    let op = operation.replace('_', "").to_ascii_lowercase();
    match (service, op.as_str()) {
        (
            "s3",
            "putobject" | "getobject" | "headobject" | "deleteobject" | "deleteobjects"
            | "copyobject" | "listobjects" | "listobjectsv2" | "headbucket" | "createbucket"
            | "deletebucket" | "uploadfile" | "downloadfile" | "uploadfileobj" | "downloadfileobj",
        ) => Some((Category::Cloud, "Bucket")),
        (
            "sqs",
            "sendmessage"
            | "sendmessagebatch"
            | "receivemessage"
            | "deletemessage"
            | "deletemessagebatch"
            | "purgequeue"
            | "getqueueattributes"
            | "changemessagevisibility"
            | "deletequeue",
        ) => Some((Category::Queue, "QueueUrl")),
        ("sqs", "createqueue" | "getqueueurl") => Some((Category::Queue, "QueueName")),
        (
            "dynamodb",
            "getitem" | "putitem" | "updateitem" | "deleteitem" | "query" | "scan" | "createtable"
            | "deletetable" | "describetable",
        ) => Some((Category::Database, "TableName")),
        _ => None,
    }
}

fn owner(defs: &[Def], site: Span) -> String {
    defs.iter()
        .filter(|d| d.span.start <= site.start && d.span.end >= site.end)
        .min_by_key(|d| d.span.end - d.span.start)
        .map(|d| d.name.clone())
        .unwrap_or_default()
}

fn resource_name(client: &str, operation: &str, raw: &str) -> Option<String> {
    // A queue URL can contain an account ID, opaque tokens or credentials.
    // Preserve only the queue name. Reject unrecognized resource formats.
    let name = if client.ends_with("sqs")
        && aws_operation("sqs", operation) == Some((Category::Queue, "QueueUrl"))
    {
        let path = raw
            .split(['?', '#'])
            .next()?
            .strip_prefix("https://")?
            .split_once('/')?
            .1;
        path.rsplit('/').next()?
    } else {
        raw
    };
    (!name.is_empty()
        && name.len() <= 255
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
    .then(|| name.to_owned())
}

pub(crate) fn services(calls: Vec<ServiceCall>, defs: &[Def]) -> Vec<Boundary> {
    calls
        .into_iter()
        .map(|call| {
            let target = call
                .resource
                .as_deref()
                .and_then(|name| resource_name(call.client, &call.operation, name));
            let resolution = if target.is_some() {
                "literal"
            } else if call.category == Category::Database && !call.client.ends_with("dynamodb") {
                "omitted"
            } else {
                "dynamic"
            };
            Boundary {
                kind: "SERVICE_CALL".into(),
                owner: owner(defs, call.site),
                // Service operations are never route or event contracts.
                contract: String::new(),
                span: call.site,
                outbound: Some(Outbound {
                    sql_verb: call.sql_verb,
                    provenance: Vec::new(),
                    category: call.category,
                    client: call.client.into(),
                    operation: Some(call.operation),
                    target,
                    method: None,
                    host: None,
                    resolution: resolution.into(),
                }),
            }
        })
        .collect()
}

/// Only recognized SQL APIs pass their call AST here. Do not treat a Redis key,
/// a connection string or a nested expression as the statement.
pub(crate) fn sql_verb(call: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let arg = args
        .named_children(&mut args.walk())
        .find(|n| !n.is_extra())?;
    if !matches!(
        arg.kind(),
        "string" | "string_literal" | "template_string" | "raw_string_literal"
    ) {
        return None;
    }
    let raw = &source[arg.byte_range()];
    let literal = if arg.kind() == "raw_string_literal" {
        raw.split_once('"')?.1
    } else {
        raw.strip_prefix(['\'', '"', '`'])?
    };
    let verb = literal
        .trim_start_matches(['\'', '"'])
        .trim_start()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()?;
    if verb.len() > 8 {
        return None;
    }
    let verb = verb.to_ascii_uppercase();
    matches!(
        verb.as_str(),
        "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "REPLACE"
            | "CREATE"
            | "DROP"
            | "ALTER"
            | "TRUNCATE"
            | "UPSERT"
    )
    .then_some(verb)
}

/// Keep only the static parts useful for finding a service. Never store a
/// query, fragment, authority credentials or expression text as a target.
pub(crate) fn target(raw: &str) -> Option<(String, Option<String>)> {
    let url = raw.trim().split(['?', '#']).next()?;
    if url.is_empty() || url.len() > 1024 || url.contains(['\\', '\n', '\r', '\t']) {
        return None;
    }
    let (prefix, rest) = if let Some(rest) = url.strip_prefix("//") {
        ("//", rest)
    } else if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("https") {
            ("https://", rest)
        } else if scheme.eq_ignore_ascii_case("http") {
            ("http://", rest)
        } else {
            return None;
        }
    } else {
        let first = url.split('/').next()?;
        if first.contains([':', '@']) {
            return None;
        }
        return Some((url.into(), None));
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit('@').next()?.to_ascii_lowercase();
    if host.is_empty() || host.len() > 255 || host.contains(char::is_whitespace) {
        return None;
    }
    let target = format!("{prefix}{host}{path}");
    Some((target, (!host.contains(['{', '}'])).then_some(host)))
}

pub(crate) fn boundaries(calls: Vec<HttpCall>, defs: &[Def]) -> Vec<Boundary> {
    calls
        .into_iter()
        .filter_map(|call| {
            if let Some(url) = &call.url
                && url.trim().split_once(':').is_some_and(|(s, _)| {
                    matches!(
                        s.to_ascii_lowercase().as_str(),
                        "data" | "file" | "blob" | "about" | "javascript"
                    )
                })
            {
                return None;
            }
            let method = call.method.filter(|s| {
                !s.is_empty()
                    && s.len() <= 32
                    && s.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-')
            });
            let (url, host) = match call.url.as_deref().and_then(target) {
                Some((url, host)) => (Some(url), host),
                None => (None, None),
            };
            let resolution = match &url {
                Some(u) if u.contains(['{', '}']) => "template",
                Some(_) => "literal",
                None => "dynamic",
            };
            let contract = match (&method, &url) {
                (Some(method), Some(u))
                    if resolution == "literal" && (u.starts_with('/') || host.is_some()) =>
                {
                    format!("{method} {u}")
                }
                _ => String::new(),
            };
            Some(Boundary {
                kind: "REQUESTS".into(),
                owner: owner(defs, call.site),
                contract,
                span: call.site,
                outbound: Some(Outbound {
                    sql_verb: None,
                    provenance: Vec::new(),
                    category: Category::Http,
                    operation: None,
                    client: call.client.into(),
                    method,
                    target: url,
                    host,
                    resolution: resolution.into(),
                }),
            })
        })
        .collect()
}

const HOPS: usize = 6;
const EDGE_BUDGET: usize = 10_000;

/// Retain one shortest witnessed path to each reachable wrapper.
#[derive(Default)]
struct Reachable {
    parents: HashMap<usize, (usize, Option<usize>)>,
    truncated: bool,
}
impl Reachable {
    fn walk(g: &Graph, start: usize) -> Self {
        let mut reach = Self::default();
        reach.parents.insert(start, (0, None));
        let mut queue = VecDeque::from([(start, 0)]);
        let mut remaining = EDGE_BUDGET;
        while let Some((id, depth)) = queue.pop_front() {
            for &index in g.forward.row(id) {
                if remaining == 0 {
                    reach.truncated = true;
                    return reach;
                }
                remaining -= 1;
                let e = &g.edges[index];
                if e.kind != "CALLS" || reach.parents.contains_key(&e.dst) {
                    continue;
                }
                if depth == HOPS {
                    reach.truncated = true;
                    continue;
                }
                reach.parents.insert(e.dst, (depth + 1, Some(index)));
                queue.push_back((e.dst, depth + 1));
            }
        }
        reach
    }

    fn path(&self, g: &Graph, mut id: usize) -> Vec<Value> {
        let mut via = Vec::new();
        while let Some((_, Some(idx))) = self.parents.get(&id) {
            let edge = &g.edges[*idx];
            via.push(crate::query::witness(g, edge));
            id = edge.src;
        }
        via.reverse();
        via
    }
}

pub(crate) struct Inventory<'a> {
    pub category: Option<Category>,
    pub host: Option<&'a str>,
    pub client: Option<&'a str>,
    pub target: Option<&'a str>,
    pub operation: Option<&'a str>,
    pub directory: Option<&'a str>,
    pub group_by: Option<&'a str>,
    pub offset: usize,
}

fn group_key(group: &str, path: &str, call: &Outbound) -> String {
    let op = call
        .sql_verb
        .as_ref()
        .or(call.operation.as_ref())
        .or(call.method.as_ref());
    match group {
        "category" => format!("{:?}", call.category).to_ascii_lowercase(),
        "client" => call.client.clone(),
        "host" => call.host.as_deref().unwrap_or("(unknown)").to_owned(),
        "target" => call.target.as_deref().unwrap_or("(unknown)").to_owned(),
        "operation" => op.map_or("(unknown)", String::as_str).to_owned(),
        "directory" => path.rsplit_once('/').map_or(".", |p| p.0).to_owned(),
        _ => match call.category {
            Category::Http => call
                .host
                .clone()
                .unwrap_or_else(|| format!("{} (unknown host)", call.client)),
            _ => call.target.as_ref().map_or_else(
                || call.client.clone(),
                |name| format!("{} / {name}", call.client),
            ),
        },
    }
}

pub(crate) fn report(
    g: &Graph,
    anchor: Option<usize>,
    limit: usize,
    filter: &Inventory<'_>,
) -> anyhow::Result<Value> {
    if let Some(group) = filter.group_by {
        anyhow::ensure!(
            matches!(
                group,
                "system" | "category" | "client" | "host" | "target" | "operation" | "directory"
            ),
            "unknown external grouping {group}"
        );
    }
    let dir = filter.directory.unwrap_or("").replace('\\', "/");
    let dir = dir.strip_prefix("./").unwrap_or(&dir).trim_end_matches('/');
    anyhow::ensure!(
        !dir.starts_with('/') && !dir.split('/').any(|s| s == "..") && !dir.contains(':'),
        "directory must be workspace-relative"
    );
    let reach = anchor.map(|id| Reachable::walk(g, id));
    let mut clients = BTreeMap::new();
    let mut categories = BTreeMap::new();
    let mut hosts = BTreeMap::new();
    let mut resolutions = BTreeMap::new();
    let mut sites = Vec::new();
    for site in &g.endpoints {
        let Some(call) = &site.outbound else { continue };
        if filter.category.is_some_and(|c| c != call.category)
            || filter.client.is_some_and(|s| s != call.client)
            || filter.host.is_some_and(|s| {
                call.host
                    .as_ref()
                    .is_none_or(|h| !h.eq_ignore_ascii_case(s))
            })
            || filter
                .target
                .is_some_and(|s| call.target.as_deref() != Some(s))
            || filter.operation.is_some_and(|s| {
                ![&call.operation, &call.method, &call.sql_verb]
                    .into_iter()
                    .flatten()
                    .any(|op| op.eq_ignore_ascii_case(s))
            })
            || (!matches!(dir, "" | ".")
                && !site
                    .path
                    .strip_prefix(dir)
                    .is_some_and(|s| s.starts_with('/')))
        {
            continue;
        }
        let id = site.owner.as_ref().and_then(|key| g.keys.get(key)).copied();
        let depth = if let Some(reach) = &reach {
            let Some(&(depth, _)) = id.and_then(|i| reach.parents.get(&i)) else {
                continue;
            };
            depth
        } else {
            0
        };
        *clients.entry(&call.client).or_insert(0usize) += 1;
        *categories.entry(call.category).or_insert(0usize) += 1;
        *resolutions.entry(&call.resolution).or_insert(0usize) += 1;
        if let Some(host) = &call.host {
            *hosts.entry(host).or_insert(0usize) += 1;
        }
        sites.push((depth, site, call, id));
    }
    sites.sort_by_key(|(depth, site, _, _)| (*depth, &site.path, site.site.start));
    let total = sites.len();
    let limited = reach.as_ref().is_some_and(|r| r.truncated);
    let host_count = hosts.len();
    let mut hosts = hosts.into_iter().collect::<Vec<_>>();
    hosts.sort_by_key(|(name, count)| (std::cmp::Reverse(*count), *name));
    let hosts = hosts.into_iter().take(limit).collect::<BTreeMap<_, _>>();
    let protocol = (categories.keys().all(|&c| c == Category::Http)
        && filter.category.is_none_or(|c| c == Category::Http))
    .then_some("http");
    let mut result = json!({"method":"external","protocol":protocol,"category":filter.category,"categories":categories,"anchor":anchor.map(|id|&g.symbols[id].key),
        "total":total,"clients":clients,"hosts":hosts,"host_count":host_count,"resolutions":resolutions,"offset":filter.offset,
        "traversal_truncated":limited,"max_hops":anchor.map(|_|HOPS),
        "rule":"Static candidates only. Execution and service identity are unverified. Grouping uses labels, not confirmed identities. With a symbol, via shows one shortest resolved CALLS path."});
    let row = |index: usize| {
        let (_, site, call, id) = sites[index];
        let mut item = json!(call);
        item["path"] = json!(site.path);
        item["site"] = json!(site.site);
        item["owner"] = json!(site.owner);
        if let (Some(reach), Some(id)) = (&reach, id) {
            item["via"] = json!(reach.path(g, id));
        }
        item
    };
    let page_total = if let Some(group) = filter.group_by {
        let mut counts = BTreeMap::new();
        for (i, (_, site, call, _)) in sites.iter().enumerate() {
            counts
                .entry(group_key(group, &site.path, call))
                .or_insert((i, 0usize))
                .1 += 1;
        }
        let mut groups = counts.into_iter().collect::<Vec<_>>();
        groups.sort_by_key(|(_, (_, count))| std::cmp::Reverse(*count));
        result["group_count"] = json!(groups.len());
        result["group_by"] = json!(group);
        result["groups"] = json!(
            groups
                .iter()
                .skip(filter.offset)
                .take(limit)
                .map(|(key, (first, n))| { json!({"key":key,"total":n,"example":row(*first)}) })
                .collect::<Vec<_>>()
        );
        groups.len()
    } else {
        result["calls"] = json!(
            (0..total)
                .skip(filter.offset)
                .take(limit)
                .map(row)
                .collect::<Vec<_>>()
        );
        total
    };
    let next = filter.offset.saturating_add(limit);
    result["next_offset"] = json!((next < page_total).then_some(next));
    result["truncated"] = json!(limited || next < page_total);
    Ok(result)
}
