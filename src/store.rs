use crate::{
    checker,
    graph::{self, File, Graph, Input, digest},
    syntax::Unit,
};
use anyhow::{Context, Result, ensure};
use ignore::WalkBuilder;
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const PROFILE: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "/schema3/ts23-js25-rs24-py25-java23-cs23/binder13"
);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Revision {
    pub view: String,
    pub generation: u64,
    pub worktree: String,
    pub base_commit: Option<String>,
    pub profile: String,
    pub fingerprint: String,
    pub checker: bool,
    pub files: usize,
    pub symbols: usize,
    pub edges: usize,
    pub unresolved: usize,
    #[serde(default)]
    pub observations: usize,
    #[serde(default)]
    pub endpoints: usize,
    pub pending: Vec<String>,
    pub skipped: Vec<String>,
    pub overlays: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Build {
    #[serde(flatten)]
    pub revision: Revision,
    pub parsed: usize,
    pub reused: usize,
    pub published: bool,
}

#[derive(Clone)]
pub struct Workspace {
    pub root: PathBuf,
    db: PathBuf,
    pub compiler: Option<PathBuf>,
}
pub type Buffers = BTreeMap<String, String>;

pub fn language(path: &str) -> Option<&'static str> {
    match path.rsplit_once('.')?.1 {
        "ts" | "tsx" | "mts" | "cts" => Some("typescript"),
        "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
        "rs" => Some("rust"),
        "py" | "pyi" => Some("python"),
        "java" => Some("java"),
        "cs" | "csx" => Some("csharp"),
        _ => None,
    }
}
fn config(name: &str) -> bool {
    matches!(
        name,
        "package.json"
            | "package-lock.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "Cargo.toml"
            | "Cargo.lock"
            | "jsconfig.json"
            | "tsconfig.json"
    ) || name.starts_with("tsconfig.") && name.ends_with(".json")
}

fn head(root: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
fn safe_path(root: &Path, path: &str) -> Result<PathBuf> {
    let p = root.join(path).canonicalize()?;
    ensure!(p.starts_with(root), "source escaped worktree");
    Ok(p)
}

struct Inventory {
    rules: Vec<crate::link::Rule>,
    files: Vec<(File, String)>,
    skipped: Vec<String>,
    profile: String,
    fingerprint: String,
    base: Option<String>,
    tsconfig: String,
}
impl Workspace {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().canonicalize().context("opening worktree")?;
        ensure!(root.is_dir(), "expected a directory");
        let dir = root.join(".codegraph");
        if !dir.exists() {
            fs::create_dir_all(&dir)?
        }
        ensure!(
            dir.canonicalize()? == dir,
            "index directory must be local to the worktree"
        );
        // Keep source blobs and the cursor key out of git in every target workspace.
        match fs::File::create_new(dir.join(".gitignore")) {
            Ok(mut file) => std::io::Write::write_all(&mut file, b"*\n")?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let db = dir.join("graph.sqlite3");
        for name in [
            "graph.sqlite3",
            "graph.sqlite3-wal",
            "graph.sqlite3-shm",
            "graph.sqlite3-journal",
        ] {
            let path = dir.join(name);
            if fs::symlink_metadata(&path).is_ok() {
                ensure!(path.canonicalize()? == path, "unexpected index link")
            }
        }
        let ws = Self {
            root,
            db,
            compiler: None,
        };
        let c = ws.connect()?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.execute_batch(include_str!("schema.sql"))?;
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("randomness unavailable: {e}"))?;
        c.execute(
            "INSERT INTO workspace SELECT ?1,?2 WHERE NOT EXISTS (SELECT 1 FROM workspace)",
            params![ws.root.to_string_lossy(), secret],
        )?;
        let saved: String = c.query_row("SELECT root FROM workspace", [], |row| row.get(0))?;
        ensure!(
            saved == ws.root.to_string_lossy(),
            "index belongs to a different worktree"
        );
        Ok(ws)
    }
    pub(crate) fn connect(&self) -> Result<Connection> {
        let c = Connection::open(&self.db)?;
        c.busy_timeout(Duration::from_secs(5))?;
        Ok(c)
    }

    fn scan(&self, buffers: &Buffers) -> Result<Inventory> {
        let mut files = Vec::new();
        let mut skipped = Vec::new();
        let mut configs = BTreeMap::new();
        let mut rules = Vec::new();
        let mut tsconfig = String::new();
        let walker = WalkBuilder::new(&self.root)
            .require_git(false)
            .follow_links(false)
            .hidden(true)
            .filter_entry(|e| {
                e.depth() == 0
                    || !(matches!(
                        e.file_name().to_str(),
                        Some(
                            "node_modules"
                                | "target"
                                | "build"
                                | "dist"
                                | "coverage"
                                | "vendor"
                                | "out"
                                | "generated"
                                | "__pycache__"
                                | "site-packages"
                                | "venv"
                                | "obj"
                        )
                    ) || e.file_type().is_some_and(|t| t.is_dir())
                        && e.path().join("pyvenv.cfg").is_file())
            })
            .build();
        for entry in walker {
            let entry = match entry {
                Ok(x) => x,
                Err(e) => {
                    skipped.push(e.to_string());
                    continue;
                }
            };
            if entry.depth() == 0 || entry.file_type().is_some_and(|t| t.is_dir()) {
                continue;
            }
            let relative = entry.path().strip_prefix(&self.root)?;
            let Some(path) = relative.to_str().map(|s| s.replace('\\', "/")) else {
                skipped.push("non-UTF8 path".into());
                continue;
            };
            let name = entry.file_name().to_string_lossy();
            let is_rules = path == "codegraph.toml";
            let is_config = is_rules || config(&name);
            if language(&path).is_none() && !is_config {
                continue;
            }
            if !entry.file_type().is_some_and(|t| t.is_file())
                || name.ends_with(".min.js")
                || name.ends_with(".generated.ts")
                || name.ends_with(".g.cs")
                || name.ends_with(".generated.cs")
            {
                ensure!(!is_rules, "codegraph.toml must be a regular file");
                skipped.push(format!("excluded: {path}"));
                continue;
            }
            let overlay = buffers.get(&path);
            let source = if let Some(s) = overlay {
                s.clone()
            } else {
                let read = || -> Result<String> {
                    let p = safe_path(&self.root, &path)?;
                    ensure!(p.metadata()?.len() <= MAX_BYTES, "oversized");
                    Ok(fs::read_to_string(p)?)
                };
                match read() {
                    Ok(s) => s,
                    Err(e) => {
                        ensure!(!is_rules, "cannot read codegraph.toml: {e}");
                        skipped.push(format!("{path}: {e}"));
                        continue;
                    }
                }
            };
            if source.len() as u64 > MAX_BYTES || source.contains('\0') {
                ensure!(!is_rules, "invalid or oversized codegraph.toml");
                skipped.push(format!("binary or oversized: {path}"));
                continue;
            }
            let hash = digest(&source);
            if is_config {
                if is_rules {
                    rules = crate::link::parse_rules(&source)?;
                }
                if path == "tsconfig.json" {
                    tsconfig = source
                }
                configs.insert(path, hash);
                continue;
            }
            let lang = language(&path).unwrap();
            files.push((
                File {
                    path,
                    hash,
                    language: lang.into(),
                    pending: false,
                    overlay: overlay.is_some(),
                },
                source,
            ));
        }
        files.sort_by(|a, b| a.0.path.cmp(&b.0.path));
        skipped.sort();
        for path in buffers.keys() {
            ensure!(
                files.iter().any(|x| &x.0.path == path),
                "unavailable overlay path: {path}"
            );
        }
        let base = head(&self.root);
        let compiler = self
            .compiler
            .as_ref()
            .map(fs::read)
            .transpose()?
            .map(digest);
        let profile = digest(serde_json::to_vec(&(PROFILE, compiler, configs))?);
        let fingerprint = digest(serde_json::to_vec(&(
            &profile,
            &base,
            &skipped,
            files
                .iter()
                .map(|(m, _)| (&m.path, &m.hash, m.overlay))
                .collect::<Vec<_>>(),
        ))?);
        Ok(Inventory {
            rules,
            files,
            skipped,
            profile,
            fingerprint,
            base,
            tsconfig,
        })
    }

    pub fn build(&self) -> Result<Build> {
        self.publish(&Buffers::new())
    }
    pub fn publish(&self, buffers: &Buffers) -> Result<Build> {
        self.publish_with_run(buffers, None)
    }
    pub fn publish_with_run(
        &self,
        buffers: &Buffers,
        run: Option<&crate::evidence::Run>,
    ) -> Result<Build> {
        let mut c = self.connect()?;
        let prev = current(&c)?;
        let rev = prev.as_ref().map_or(1, |r| r.generation + 1);
        let inv = self.scan(buffers)?;
        if let Some(old) = &prev
            && old.fingerprint == inv.fingerprint
            && run.is_none()
        {
            return Ok(Build {
                revision: old.clone(),
                parsed: 0,
                reused: old.files,
                published: false,
            });
        }
        let mut cache = HashMap::new();
        if prev.as_ref().is_some_and(|old| old.profile == inv.profile) {
            let mut q = c.prepare("SELECT path,hash,unit FROM file WHERE rev=?")?;
            let mut rows = q.query([rev - 1])?;
            while let Some(row) = rows.next()? {
                cache.insert(
                    (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                    row.get::<_, String>(2)?,
                );
            }
        }
        let reused = inv
            .files
            .iter()
            .filter(|(m, _)| cache.contains_key(&(m.path.clone(), m.hash.clone())))
            .count();
        let files: Vec<Input> = inv
            .files
            .into_par_iter()
            .map(|(mut meta, source)| -> Result<_> {
                let unit: Unit =
                    if let Some(raw) = cache.get(&(meta.path.clone(), meta.hash.clone())) {
                        serde_json::from_str(raw)?
                    } else if meta.language == "rust" {
                        crate::rust::extract(&meta.path, &source)?
                    } else if meta.language == "python" {
                        crate::python::extract(&meta.path, &source)?
                    } else if meta.language == "java" {
                        crate::java::extract(&meta.path, &source)?
                    } else if meta.language == "csharp" {
                        crate::csharp::extract(&meta.path, &source)?
                    } else {
                        crate::typescript::extract(&meta.path, &source)?
                    };
                meta.pending = unit.errors;
                Ok(Input { meta, source, unit })
            })
            .collect::<Result<_>>()?;
        let bindings = match &self.compiler {
            Some(ts) => checker::check(ts, &files, &inv.tsconfig)?,
            None => Default::default(),
        };
        // Rebind all units even on a one-file edit. Imports, deletions and
        // previously unresolved lookups may change in unchanged files.
        let graph = graph::assemble_with_rules(&files, &bindings, &inv.rules);
        if let Some(run) = run {
            run.validate(&graph, &inv.fingerprint)?
        }
        let worktree = digest(self.root.to_string_lossy().as_bytes());
        let revision = Revision {
            view: format!("{}.{rev}.{}", &worktree[..12], &inv.fingerprint[..16]),
            generation: rev,
            worktree,
            base_commit: inv.base,
            profile: inv.profile,
            fingerprint: inv.fingerprint,
            checker: self.compiler.is_some(),
            files: files.len(),
            symbols: graph.symbols.len() - files.len(),
            edges: graph.edges.len(),
            unresolved: graph.gaps.len(),
            endpoints: graph.endpoints.len(),
            observations: run.map_or(0, |r| r.coverage.len()),
            pending: files
                .iter()
                .filter(|f| f.meta.pending)
                .map(|f| f.meta.path.clone())
                .collect(),
            skipped: inv.skipped,
            overlays: buffers.keys().cloned().collect(),
        };
        ensure!(
            self.scan(buffers)?.fingerprint == revision.fingerprint,
            "worktree changed during indexing; retry"
        );
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            current(&tx)?.map_or(0, |r| r.generation) == rev - 1,
            "late publisher: generation changed"
        );
        persist(&tx, &revision, &files, &graph)?;
        if let Some(run) = run {
            let mut stmt = tx.prepare("INSERT INTO observation VALUES(?,?,?,?)")?;
            for (id, hit) in run.coverage.iter().enumerate() {
                let data = serde_json::json!({"kind":"COVERS","run_id":run.run_id,"environment":run.environment,"coverage":hit});
                stmt.execute(params![rev, hit.target, id, data.to_string()])?;
            }
        }
        tx.commit()?;
        Ok(Build {
            revision,
            parsed: files.len() - reused,
            reused,
            published: true,
        })
    }

    pub fn drifted(&self, file: &File) -> bool {
        if file.overlay {
            return false;
        }
        safe_path(&self.root, &file.path)
            .and_then(|p| {
                ensure!(p.metadata()?.len() <= MAX_BYTES, "oversized");
                Ok(digest(fs::read(p)?))
            })
            .map_or(true, |hash| hash != file.hash)
    }
}

pub(crate) fn current(c: &Connection) -> Result<Option<Revision>> {
    let s: Option<String> = c
        .query_row(
            "SELECT metadata FROM revision ORDER BY generation DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(s.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

pub fn terms(s: &str) -> String {
    let mut out = String::new();
    let mut lower = false;
    for c in s.chars() {
        if !c.is_alphanumeric() {
            out.push(' ')
        } else {
            if lower && c.is_uppercase() {
                out.push(' ')
            }
            out.extend(c.to_lowercase());
        }
        lower = c.is_lowercase();
    }
    out
}

/// Bounded lexical hints for prose like "invalid header" in a function
/// containing InvalidHeader. They have no effect on dependency binding.
pub(crate) fn compounds(body: &str) -> impl Iterator<Item = (usize, String)> + '_ {
    let mut offset = 0;
    body.split_inclusive(|c: char| !c.is_alphanumeric() && c != '_')
        .map(move |part| {
            let start = offset;
            offset += part.len();
            (start, part)
        })
        .take_while(|(start, _)| *start < 16384)
        .filter_map(|(start, part)| {
            let name = part.trim_end_matches(|c: char| !c.is_alphanumeric());
            if !(5..=96).contains(&name.len())
                || !(name.contains('_')
                    || name
                        .as_bytes()
                        .windows(2)
                        .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase()))
            {
                return None;
            }
            Some((start, name.replace('_', "").to_lowercase()))
        })
        .take(128)
}

fn persist(tx: &Transaction<'_>, r: &Revision, files: &[Input], g: &Graph) -> Result<()> {
    let rev = r.generation;
    for table in [
        "edge",
        "occurrence",
        "symbol",
        "file",
        "endpoint",
        "observation",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE rev<?"), [rev - 1])?;
    }
    tx.execute("DELETE FROM revision WHERE generation<?", [rev - 1])?;
    tx.execute("DELETE FROM search", [])?;
    tx.execute("INSERT INTO compound(compound) VALUES('delete-all')", [])?;
    tx.execute(
        "INSERT INTO revision VALUES(?,?,?)",
        params![rev, r.view, serde_json::to_string(r)?],
    )?;
    let mut blob = tx.prepare("INSERT OR IGNORE INTO blob VALUES(?,?)")?;
    let mut file = tx.prepare("INSERT INTO file VALUES(?,?,?,?,?,?)")?;
    for (id, f) in files.iter().enumerate() {
        blob.execute(params![f.meta.hash, f.source])?;
        file.execute(params![
            rev,
            id,
            f.meta.path,
            f.meta.hash,
            serde_json::to_string(&f.meta)?,
            serde_json::to_string(&f.unit)?
        ])?;
    }
    tx.execute(
        "DELETE FROM blob WHERE hash NOT IN (SELECT hash FROM file)",
        [],
    )?;
    let mut sym = tx.prepare("INSERT INTO symbol VALUES(?,?,?,?,?)")?;
    let mut compound = tx.prepare("INSERT INTO compound(rowid,terms) VALUES(?,?)")?;
    let mut fts = tx
        .prepare("INSERT INTO search(rowid,name,signature,path,docs,tokens) VALUES(?,?,?,?,?,?)")?;
    for (id, s) in g.symbols.iter().enumerate() {
        sym.execute(params![rev, id, s.key, s.file, serde_json::to_string(s)?])?;
        if !s.test && matches!(s.kind.as_str(), "function" | "method") {
            let body = &files[s.file].source[s.span.start..s.span.end];
            let names = compounds(body).map(|(_, name)| name).collect::<Vec<_>>();
            if !names.is_empty() {
                compound.execute(params![id as i64 + 1, names.join(" ")])?;
            }
        }
        fts.execute(params![
            id as i64 + 1,
            s.name,
            s.signature,
            g.path(id),
            s.docs,
            terms(&format!("{} {} {}", s.name, g.path(id), s.signature))
        ])?;
    }
    let mut site = tx.prepare("INSERT INTO occurrence VALUES(?,?,?,?,?,?,?,?)")?;
    let mut edge = tx.prepare("INSERT INTO edge VALUES(?,?,?,?,?,?,?,?)")?;
    for (i, e) in g.edges.iter().enumerate() {
        site.execute(params![
            rev,
            i,
            e.file,
            e.site.start,
            e.site.end,
            e.kind,
            e.dst,
            Option::<String>::None
        ])?;
        edge.execute(params![
            rev,
            e.src,
            e.kind,
            e.dst,
            i,
            e.file,
            e.evidence,
            serde_json::to_string(e)?
        ])?;
    }
    for (i, u) in g.gaps.iter().enumerate() {
        site.execute(params![
            rev,
            g.edges.len() + i,
            g.symbols[u.owner].file,
            u.site.start,
            u.site.end,
            u.kind,
            Option::<i64>::None,
            serde_json::to_string(u)?
        ])?;
    }
    let mut endpoint = tx.prepare("INSERT INTO endpoint VALUES(?,?,?)")?;
    for (i, e) in g.endpoints.iter().enumerate() {
        endpoint.execute(params![rev, i, serde_json::to_string(e)?])?;
    }
    Ok(())
}

pub(crate) fn load_graph(c: &Connection, rev: u64) -> Result<Graph> {
    fn rows<T: serde::de::DeserializeOwned>(c: &Connection, rev: u64, sql: &str) -> Result<Vec<T>> {
        let mut stmt = c.prepare(sql)?;
        let mut cursor = stmt.query([rev])?;
        let mut result = Vec::new();
        while let Some(row) = cursor.next()? {
            result.push(serde_json::from_str(row.get_ref(0)?.as_str()?)?)
        }
        Ok(result)
    }
    let mut g = Graph {
        files: rows(c, rev, "SELECT metadata FROM file WHERE rev=? ORDER BY id")?,
        symbols: rows(c, rev, "SELECT data FROM symbol WHERE rev=? ORDER BY id")?,
        edges: rows(c, rev, "SELECT data FROM edge WHERE rev=? ORDER BY site")?,
        endpoints: rows(
            c,
            rev,
            "SELECT data FROM endpoint WHERE rev=? ORDER BY site",
        )?,
        gaps: rows(
            c,
            rev,
            "SELECT unresolved FROM occurrence WHERE rev=? AND symbol_id IS NULL ORDER BY site",
        )?,
        ..Graph::default()
    };
    g.index();
    Ok(g)
}
