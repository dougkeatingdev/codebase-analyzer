use crate::checker::Bindings;
use crate::syntax::{Import, Span, Unit};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct File {
    pub path: String,
    pub hash: String,
    pub language: String,
    pub pending: bool,
    pub overlay: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Symbol {
    pub key: String,
    pub name: String,
    pub kind: String,
    pub file: usize,
    pub signature: String,
    pub signature_hash: String,
    pub body_hash: String,
    pub span: Span,
    pub name_span: Span,
    pub test: bool,
    pub exported: bool,
    pub docs: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Edge {
    pub src: usize,
    pub dst: usize,
    pub kind: String,
    pub site: Span,
    pub file: usize,
    pub evidence: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unresolved {
    pub owner: usize,
    pub target: String,
    pub kind: String,
    pub site: Span,
    pub candidates: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub owner: Option<String>,
    pub path: String,
    pub kind: String,
    pub contract: String,
    pub site: Span,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound: Option<crate::syntax::Outbound>,
}

#[derive(Debug, Default)]
pub struct Graph {
    pub files: Vec<File>,
    pub symbols: Vec<Symbol>,
    pub edges: Vec<Edge>,
    pub gaps: Vec<Unresolved>,
    pub endpoints: Vec<Endpoint>,
    pub keys: HashMap<String, usize>,
    pub names: HashMap<String, Vec<usize>>,
    pub forward: Adjacency,
    pub reverse: Adjacency,
}

#[derive(Debug, Default)]
pub struct Adjacency {
    offsets: Vec<usize>,
    indices: Vec<usize>,
}
impl Adjacency {
    /// Order each row in rounds across files and then symbols so the first
    /// page of a popular helper isn't dominated by one module or one caller.
    fn build(graph: &Graph, reverse: bool) -> Self {
        let mut rows = vec![Vec::new(); graph.symbols.len()];
        for (id, e) in graph.edges.iter().enumerate() {
            rows[if reverse { e.dst } else { e.src }].push(id);
        }
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut indices = Vec::with_capacity(graph.edges.len());
        for mut row in rows {
            offsets.push(indices.len());
            if row.len() > 1 {
                let mut per_symbol = HashMap::new();
                let mut per_file = HashMap::new();
                let mut ranked = Vec::with_capacity(row.len());
                for id in row.drain(..) {
                    let e = &graph.edges[id];
                    let other = if reverse { e.src } else { e.dst };
                    let f = graph.symbols[other].file;
                    let repeated = per_symbol.entry(other).or_insert(0usize);
                    let round = per_file.entry((f, *repeated)).or_insert(0usize);
                    let priority = match e.kind.as_str() {
                        "CALLS" | "IMPLEMENTS" => 0,
                        "DECLARES" => 2,
                        _ => 1,
                    };
                    ranked.push((priority, *repeated, *round, f, id));
                    *round += 1;
                    *repeated += 1;
                }
                ranked.sort_unstable();
                row.extend(ranked.into_iter().map(|x| x.4));
            }
            indices.extend(row);
        }
        offsets.push(indices.len());
        Self { offsets, indices }
    }
    pub fn row(&self, id: usize) -> &[usize] {
        &self.indices[self.offsets[id]..self.offsets[id + 1]]
    }
}

pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    blake3::hash(bytes.as_ref()).to_hex().to_string()
}

impl Graph {
    pub fn index(&mut self) {
        self.keys.clear();
        self.names.clear();
        for (i, s) in self.symbols.iter().enumerate() {
            self.keys.insert(s.key.clone(), i);
            self.names.entry(s.name.clone()).or_default().push(i);
            if !s.key.ends_with("#<module>")
                && let Some((_, short)) = s.name.rsplit_once('.')
            {
                self.names.entry(short.to_string()).or_default().push(i);
            }
        }
        self.forward = Adjacency::build(self, false);
        self.reverse = Adjacency::build(self, true);
    }
    pub fn path(&self, id: usize) -> &str {
        &self.files[self.symbols[id].file].path
    }
    pub fn candidates(&self, key: &str) -> Vec<usize> {
        if let Some(&id) = self.keys.get(key) {
            return vec![id];
        }
        self.names.get(key).cloned().unwrap_or_default()
    }
}

pub struct Input {
    pub meta: File,
    pub source: String,
    pub unit: Unit,
}

fn normalized(path: &Path) -> Option<String> {
    let mut result = Vec::new();
    for part in path.components() {
        match part {
            Component::Normal(p) => result.push(p.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop()?;
            }
            _ => return None,
        }
    }
    Some(result.join("/"))
}

struct Resolver<'a> {
    files: &'a [Input],
    paths: HashMap<&'a str, usize>,
    locals: Vec<HashMap<String, Vec<usize>>>,
    modules: Vec<usize>,
    graph: Graph,
    managed: HashMap<&'a str, HashMap<String, Vec<usize>>>,
}

fn managed(language: &str) -> bool {
    matches!(language, "java" | "csharp")
}

fn qualified(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        name.to_owned()
    } else {
        format!("{namespace}.{name}")
    }
}

impl Resolver<'_> {
    // One index per language. Package names, never the directory layout or a
    // globally unique short name, establish visibility across managed files.
    fn managed_lookup(&self, f: usize, name: &str) -> Vec<usize> {
        let input = &self.files[f];
        if input.unit.multiple_namespaces {
            return vec![];
        }
        let Some(index) = self.managed.get(input.meta.language.as_str()) else {
            return vec![];
        };
        let head = name.split('.').next().unwrap_or(name);
        let mut matches = Vec::new();
        let mut explicit = false;
        for im in input.unit.imports.iter().filter(|im| im.local == head) {
            explicit = true;
            let mut path = if im.imported == "*" {
                im.module.clone()
            } else {
                qualified(&im.module, &im.imported)
            };
            if let Some(tail) = name.strip_prefix(head).and_then(|t| t.strip_prefix('.')) {
                let member = if tail == head && input.meta.language == "csharp" {
                    path.rsplit('.').next().unwrap()
                } else {
                    tail
                };
                path = qualified(&path, member);
            }
            if let Some(ids) = index.get(&path) {
                matches.extend_from_slice(ids);
            }
        }
        if !explicit {
            if let Some(ids) = index.get(&qualified(&input.unit.namespace, name)) {
                return ids.clone();
            }
            if name.contains('.') {
                // Resolve the receiver type before looking up a method.
                // Otherwise a missing member can incorrectly fall through
                // to an unrelated imported type with the same short name.
                if index.contains_key(&qualified(&input.unit.namespace, head)) {
                    return vec![];
                }
                let mut imports = input.unit.imports.iter().filter(|im| {
                    im.local == "*" && index.contains_key(&qualified(&im.module, head))
                });
                if let Some(im) = imports.next() {
                    if imports.next().is_some() {
                        return vec![];
                    }
                    return index
                        .get(&qualified(&im.module, name))
                        .cloned()
                        .unwrap_or_default();
                }
                if let Some(ids) = index.get(name) {
                    return ids.clone();
                }
            }
            for im in input.unit.imports.iter().filter(|im| im.local == "*") {
                if let Some(ids) = index.get(&qualified(&im.module, name)) {
                    matches.extend_from_slice(ids);
                }
            }
        }
        matches.sort_unstable();
        matches.dedup();
        matches
    }
    // JavaScript suite labels are source owners, never callable bindings.
    fn bindings(&self, f: usize, name: &str) -> impl Iterator<Item = usize> + '_ {
        self.locals[f]
            .get(name)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&id| {
                matches!(
                    self.files[f].meta.language.as_str(),
                    "rust" | "python" | "java" | "csharp"
                ) || !self.graph.symbols[id].test
            })
    }
    fn python_module(&self, dir: &Path, spec: &str) -> Option<usize> {
        let name = spec.trim_start_matches('.');
        let dots = spec.len() - name.len();
        let mut roots = Vec::new();
        if dots > 0 {
            let mut root = dir;
            for _ in 1..dots {
                root = root.parent()?;
            }
            roots.push(root);
        } else {
            roots.extend([Path::new(""), Path::new("src")]);
            // Also support packages nested under e.g. services/backend/.
            let mut root = dir;
            while ["__init__.py", "__init__.pyi"].iter().any(|init| {
                normalized(&root.join(init)).is_some_and(|s| self.paths.contains_key(s.as_str()))
            }) {
                let Some(parent) = root.parent() else { break };
                root = parent;
            }
            // For a standalone script, its directory is also a possible
            // import root. Competing matches stay unresolved.
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        let mut found = None;
        for root in roots {
            let path = root.join(name.replace('.', "/"));
            let file = |path: &Path| {
                ["py", "pyi"].iter().find_map(|ext| {
                    self.paths
                        .get(normalized(&path.with_extension(ext))?.as_str())
                        .copied()
                })
            };
            let candidate = file(&path.join("__init__"))
                .or_else(|| if name.is_empty() { None } else { file(&path) });
            if let Some(id) = candidate {
                if found.is_some_and(|old| old != id) {
                    return None;
                }
                found = Some(id);
            }
        }
        found
    }

    // 'from pkg import mod' can bind an attribute or a submodule. Prefer a
    // declared attribute, including explicit aliases in the package initializer.
    fn imported_module<'a>(&self, f: usize, im: &'a Import) -> Option<(usize, &'a str)> {
        if self.files[f].meta.language == "rust"
            && im.imported != "*"
            && !im.module.is_empty()
            && let Some(id) = self.module(f, &format!("{}::{}", im.module, im.imported))
        {
            return Some((id, "*"));
        }
        let base = self.module(f, &im.module);
        if self.files[f].meta.language == "python"
            && im.imported != "*"
            && !base.is_some_and(|id| {
                self.locals[id].contains_key(&im.imported)
                    || self.files[id]
                        .unit
                        .imports
                        .iter()
                        .any(|i| (id != f || i.span != im.span) && i.local == im.imported)
            })
        {
            let sep = if im.module.ends_with('.') { "" } else { "." };
            if let Some(id) = self.module(f, &format!("{}{sep}{}", im.module, im.imported)) {
                return Some((id, "*"));
            }
        }
        Some((base?, im.imported.as_str()))
    }
    fn module(&self, f: usize, spec: &str) -> Option<usize> {
        if spec.is_empty() {
            return Some(f);
        }
        let path = Path::new(&self.files[f].meta.path);
        let dir = path.parent()?;
        if self.files[f].meta.language == "python" {
            return self.python_module(dir, spec);
        }
        if self.files[f].meta.language == "rust" {
            let mut base = dir.to_path_buf();
            let mut parts = spec.split("::").peekable();
            if parts.peek() == Some(&"crate") {
                parts.next();
                while !["lib.rs", "main.rs"].iter().any(|p| {
                    normalized(&base.join(p)).is_some_and(|x| self.paths.contains_key(x.as_str()))
                }) {
                    if !base.pop() {
                        break;
                    }
                }
            } else if !matches!(path.file_name()?.to_str()?, "main.rs" | "lib.rs" | "mod.rs") {
                base.push(path.file_stem()?);
            }
            for part in parts {
                match part {
                    "super" => {
                        base.pop();
                    }
                    "self" | "" => {}
                    p => base.push(p),
                }
            }
            return [
                base.with_extension("rs"),
                base.join("mod.rs"),
                base.join("lib.rs"),
                base.join("main.rs"),
            ]
            .iter()
            .find_map(|p| self.paths.get(normalized(p)?.as_str()).copied());
        }
        if !spec.starts_with('.') {
            return None;
        }
        let plain = normalized(&dir.join(spec))?;
        let stem = plain
            .strip_suffix(".js")
            .or_else(|| plain.strip_suffix(".mjs"))
            .or_else(|| plain.strip_suffix(".jsx"))
            .unwrap_or(&plain);
        let mut choices = vec![plain.clone()];
        for ext in ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "d.ts"] {
            choices.push(format!("{stem}.{ext}"));
            choices.push(format!("{plain}/index.{ext}"));
        }
        choices
            .iter()
            .find_map(|p| self.paths.get(p.as_str()).copied())
    }
    fn lookup(
        &self,
        f: usize,
        name: &str,
        export: bool,
        seen: &mut HashSet<(usize, String, bool)>,
    ) -> Vec<usize> {
        if seen.len() >= 64
            || !seen.insert((f, name.to_owned(), export))
            || self.files[f].unit.errors
        {
            return vec![];
        }
        let input = &self.files[f];
        let python = input.meta.language == "python";
        let mut ids = vec![];
        if name == "default" && export && !python {
            for d in input.unit.definitions.iter().filter(|d| d.default_export) {
                if let Some(matches) = self.locals[f].get(&d.name) {
                    ids.extend(matches)
                }
            }
        } else {
            ids.extend(self.bindings(f, name).filter(|&i| {
                !export || self.graph.symbols[i].exported || input.meta.language == "rust" || python
            }));
        }
        if !ids.is_empty() {
            return ids;
        }
        for im in &input.unit.imports {
            if !python
                && ((export && !im.reexport)
                    || (!export && im.reexport && input.meta.language != "rust"))
            {
                continue;
            }
            let suffix = if name == im.local {
                ""
            } else if let Some(tail) = name
                .strip_prefix(&im.local)
                .and_then(|s| s.strip_prefix('.'))
            {
                tail
            } else {
                continue;
            };
            if let Some((dest, member)) = self.imported_module(f, im) {
                let imported = match (member, suffix) {
                    ("*", "") => {
                        ids.push(self.modules[dest]);
                        continue;
                    }
                    ("*", tail) => tail.to_owned(),
                    (n, "") => n.to_owned(),
                    (n, tail) => format!("{n}.{tail}"),
                };
                ids.extend(self.lookup(dest, &imported, !im.module.is_empty(), seen));
            }
        }
        if ids.is_empty() && name != "default" {
            for im in &input.unit.imports {
                if im.local == "*"
                    && (export && im.reexport || input.meta.language == "rust")
                    && let Some(dest) = self.module(f, &im.module)
                {
                    ids.extend(self.lookup(dest, name, true, seen));
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn bind(&self, f: usize, owner: &str, target: &str) -> Vec<usize> {
        if self.files[f].meta.language == "python"
            && let Some(instance) = target.strip_prefix("<instance>.")
        {
            let Some((name, member)) = instance.split_once('.') else {
                return vec![];
            };
            let candidates = self.bind(f, owner, name);
            if let [id] = candidates.as_slice() {
                let class = &self.graph.symbols[*id];
                if class.kind == "class" {
                    return self
                        .bindings(class.file, &format!("{}.{member}", class.name))
                        .collect();
                }
            }
            return vec![];
        }
        // Each inline Rust module consumes one super before a path crosses
        // a file boundary. A method or function is not a module.
        if self.files[f].meta.language == "rust" && target.starts_with("super.") {
            let mut scope = owner;
            let mut rest = target;
            while let Some(tail) = rest.strip_prefix("super.") {
                while !scope.is_empty()
                    && !self
                        .bindings(f, scope)
                        .any(|i| self.graph.symbols[i].kind == "module")
                {
                    scope = scope.rsplit_once('.').map_or("", |v| v.0);
                }
                if scope.is_empty() {
                    break;
                }
                scope = scope.rsplit_once('.').map_or("", |v| v.0);
                rest = tail;
            }
            if rest != target {
                if scope.is_empty() {
                    return self.bind(f, "", rest);
                }
                return self.bindings(f, &format!("{scope}.{rest}")).collect();
            }
        }
        let mut target = target.to_string();
        let python = self.files[f].meta.language == "python";
        if !python
            && let Some(rest) = target
                .strip_prefix("this.")
                .or_else(|| target.strip_prefix("self."))
                .or_else(|| target.strip_prefix("Self."))
            && let Some((class, _)) = owner.rsplit_once('.')
        {
            target = format!("{class}.{rest}");
        }
        let mut scope = owner;
        while !scope.is_empty() {
            // A Python method does not capture its enclosing class namespace.
            if !(python
                && self
                    .bindings(f, scope)
                    .any(|id| self.graph.symbols[id].kind == "class"))
            {
                let ids: Vec<_> = self.bindings(f, &format!("{scope}.{target}")).collect();
                if !ids.is_empty() {
                    return ids;
                }
            }
            scope = scope.rsplit_once('.').map(|v| v.0).unwrap_or("");
        }
        if self.files[f].meta.language == "rust" {
            // An associated function leaves two components after the module
            // path (crate::wire::Frame::parse). Only use a real module and
            // a declared local type. Do not guess from the last name alone.
            if let Some((module, name)) = target.rsplit_once('.') {
                if let Some(dest) = self.module(f, &module.replace('.', "::")) {
                    return self.lookup(dest, name, true, &mut HashSet::new());
                }
                if let Some((prefix, ty)) = module.rsplit_once('.')
                    && let Some(dest) = self.module(f, &prefix.replace('.', "::"))
                    && let Some([type_id]) = self.locals[dest].get(ty).map(Vec::as_slice)
                    && matches!(
                        self.graph.symbols[*type_id].kind.as_str(),
                        "struct" | "enum" | "union"
                    )
                {
                    return self.lookup(dest, &format!("{ty}.{name}"), true, &mut HashSet::new());
                }
            }
        }
        if managed(&self.files[f].meta.language) {
            if let Some(ids) = self.locals[f].get(&target) {
                return ids.clone();
            }
            return self.managed_lookup(f, &target);
        }
        self.lookup(f, &target, false, &mut HashSet::new())
    }
}

mod linking;

pub fn assemble(files: &[Input], checker: &Bindings) -> Graph {
    assemble_with_rules(files, checker, &[])
}

pub(crate) fn assemble_with_rules(
    files: &[Input],
    checker: &Bindings,
    rules: &[crate::link::Rule],
) -> Graph {
    let mut r = Resolver {
        files,
        paths: files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.meta.path.as_str(), i))
            .collect(),
        locals: vec![HashMap::new(); files.len()],
        modules: vec![],
        graph: Graph::default(),
        managed: HashMap::new(),
    };
    let mut declarations = HashMap::new();
    let mut used = HashSet::new();
    for (f, input) in files.iter().enumerate() {
        let path = &input.meta.path;
        let module = r.graph.symbols.len();
        r.modules.push(module);
        r.graph.files.push(input.meta.clone());
        r.graph.symbols.push(Symbol {
            key: format!("{path}#<module>"),
            name: path.clone(),
            kind: "module".into(),
            file: f,
            signature: String::new(),
            signature_hash: String::new(),
            body_hash: input.meta.hash.clone(),
            span: Span {
                start: 0,
                end: input.source.len(),
                line: 1,
                end_line: input.source.lines().count().max(1),
            },
            name_span: Span::default(),
            test: false,
            exported: false,
            docs: String::new(),
        });
        used.insert(format!("{path}#<module>"));
        for d in &input.unit.definitions {
            let id = r.graph.symbols.len();
            let mut key = format!("{path}#{}", d.name);
            let mut n = 1;
            while !used.insert(key.clone()) {
                n += 1;
                key = format!("{path}#{}~{n}", d.name)
            }
            r.locals[f].entry(d.name.clone()).or_default().push(id);
            if managed(&input.meta.language)
                && !input.unit.errors
                && !input.unit.multiple_namespaces
            {
                r.managed
                    .entry(&input.meta.language)
                    .or_default()
                    .entry(qualified(&input.unit.namespace, &d.name))
                    .or_default()
                    .push(id);
            }
            declarations.insert((f, d.name_span.start), id);
            let body = &input.source[d.span.start..d.span.end];
            r.graph.symbols.push(Symbol {
                key,
                name: d.name.clone(),
                kind: d.kind.clone(),
                file: f,
                signature: d.signature.clone(),
                signature_hash: digest(&d.signature),
                body_hash: digest(body),
                span: d.span,
                name_span: d.name_span,
                test: d.test,
                exported: d.exported || d.default_export,
                docs: d.docs.clone(),
            });
            r.graph.edges.push(Edge {
                src: module,
                dst: id,
                kind: "DECLARES".into(),
                site: d.name_span,
                file: f,
                evidence: "syntax".into(),
            });
        }
    }
    let linked = linking::resolve(&r, rules);
    for (f, input) in files.iter().enumerate() {
        let module = r.modules[f];
        if !input.unit.errors {
            for item in linked[f].as_ref().unwrap_or(&input.unit.boundaries) {
                if let Some(ty) = input.unit.external_receivers.get(&item.span.start)
                    && item
                        .outbound
                        .as_ref()
                        .is_some_and(|o| o.provenance.is_empty())
                    && !r.managed_lookup(f, ty).is_empty()
                {
                    // A workspace type wins over an SDK wildcard import.
                    continue;
                }
                if input.meta.language == "python"
                    && let Some(call) = &item.outbound
                    && !call
                        .provenance
                        .iter()
                        .any(|s| s.starts_with("codegraph.toml#"))
                    && r.module(f, call.client.split('.').next().unwrap())
                        .is_some()
                {
                    // A workspace module can mask a third-party distribution.
                    continue;
                }
                let ids = if item.owner.is_empty() {
                    vec![module]
                } else if item.outbound.is_some() {
                    r.locals[f]
                        .get(&item.owner)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|&i| {
                            let s = r.graph.symbols[i].span;
                            s.start <= item.span.start && s.end >= item.span.end
                        })
                        .collect()
                } else {
                    r.bind(f, "", &item.owner)
                };
                let owner = match ids.as_slice() {
                    [id] => Some(r.graph.symbols[*id].key.clone()),
                    _ => None,
                };
                r.graph.endpoints.push(Endpoint {
                    owner,
                    path: input.meta.path.clone(),
                    kind: item.kind.clone(),
                    contract: item.contract.clone(),
                    site: item.span,
                    outbound: item.outbound.clone(),
                });
            }
        }
        let mut imported = HashSet::new();
        for im in &input.unit.imports {
            if im.module.is_empty() {
                continue;
            }
            if managed(&input.meta.language) {
                // A using or wildcard import can cover many files. Attribute
                // those file edges only after a use is uniquely resolved.
                let key = if im.imported == "*" {
                    im.module.clone()
                } else {
                    qualified(&im.module, &im.imported)
                };
                if let Some([id]) = r
                    .managed
                    .get(input.meta.language.as_str())
                    .and_then(|idx| idx.get(&key))
                    .map(Vec::as_slice)
                {
                    let dest = r.graph.symbols[*id].file;
                    if dest != f && imported.insert(dest) {
                        r.graph.edges.push(Edge {
                            src: module,
                            dst: r.modules[dest],
                            kind: "IMPORTS".into(),
                            file: f,
                            site: im.span,
                            evidence: "module".into(),
                        });
                    }
                    r.graph.edges.push(Edge {
                        src: module,
                        dst: *id,
                        kind: "REFERENCES".into(),
                        file: f,
                        site: im.span,
                        evidence: "import".into(),
                    });
                } else if im.local != "*" {
                    r.graph.gaps.push(Unresolved {
                        owner: module,
                        target: key,
                        kind: "IMPORTS".into(),
                        site: im.span,
                        candidates: vec![],
                    });
                }
                continue;
            }
            if let Some((dest, member)) = r.imported_module(f, im) {
                r.graph.edges.push(Edge {
                    src: module,
                    dst: r.modules[dest],
                    kind: "IMPORTS".into(),
                    site: im.span,
                    file: f,
                    evidence: "module".into(),
                });
                let candidates = r.lookup(dest, member, true, &mut HashSet::new());
                if let [dst] = candidates.as_slice() {
                    r.graph.edges.push(Edge {
                        src: module,
                        dst: *dst,
                        kind: "REFERENCES".into(),
                        site: im.span,
                        file: f,
                        evidence: if im.reexport { "reexport" } else { "import" }.into(),
                    });
                }
            } else {
                r.graph.gaps.push(Unresolved {
                    owner: module,
                    target: im.module.clone(),
                    kind: "IMPORTS".into(),
                    site: im.span,
                    candidates: vec![],
                });
            }
        }
        for u in &input.unit.uses {
            let owner = r.locals[f]
                .get(&u.owner)
                .and_then(|v| {
                    if u.kind == "IMPLEMENTS" && v.len() == 1 {
                        return Some(v[0]);
                    }
                    v.iter()
                        .copied()
                        .filter(|i| {
                            let span = r.graph.symbols[*i].span;
                            span.start <= u.span.start && span.end >= u.span.end
                        })
                        .min_by_key(|i| {
                            let s = r.graph.symbols[*i].span;
                            s.end - s.start
                        })
                })
                .unwrap_or(module);
            let mut evidence =
                if input.meta.language == "python" && u.target.starts_with("<instance>.") {
                    "constructor"
                } else {
                    "syntax"
                };
            // An explicit negative from the checker supersedes syntax guesses.
            let candidates = if input.unit.errors {
                vec![]
            } else if u.kind == "CALLS"
                && let Some(binding) = checker.get(&(f, u.span.start))
            {
                evidence = "typescript";
                binding
                    .as_ref()
                    .filter(|(dest, _)| !files[*dest].unit.errors)
                    .and_then(|k| declarations.get(k))
                    .copied()
                    .into_iter()
                    .collect()
            } else {
                r.bind(f, &u.owner, &u.target)
            };
            if let [dst] = candidates.as_slice() {
                let dest = r.graph.symbols[*dst].file;
                if managed(&input.meta.language)
                    && dest != f
                    && !imported.contains(&dest)
                    && let Some(im) = input
                        .unit
                        .imports
                        .iter()
                        .find(|i| i.local == "*" && i.module == files[dest].unit.namespace)
                {
                    r.graph.edges.push(Edge {
                        src: module,
                        dst: r.modules[dest],
                        kind: "IMPORTS".into(),
                        file: f,
                        site: im.span,
                        evidence: "module".into(),
                    });
                    imported.insert(dest);
                }
                r.graph.edges.push(Edge {
                    src: owner,
                    dst: *dst,
                    kind: u.kind.clone(),
                    site: u.span,
                    file: f,
                    evidence: evidence.into(),
                });
            } else {
                r.graph.gaps.push(Unresolved {
                    owner,
                    target: if input.meta.language == "python" && u.target.starts_with("<import@") {
                        u.target
                            .split_once(">.")
                            .map_or_else(|| u.target.clone(), |(_, name)| name.into())
                    } else {
                        u.target.clone()
                    },
                    kind: u.kind.clone(),
                    site: u.span,
                    candidates,
                });
            }
        }
    }
    r.graph.index();
    r.graph
}
