//! Compare retrieval algorithms on the same indexed sources and token budgets.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use codebase_graph::{ContextStrategy, Request, Workspace};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Parser)]
struct Options {
    /// Include a saved array of {query, tokens, answer} MCP structured responses.
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Print evidence keys for each task on stderr.
    #[arg(long)]
    details: bool,
    /// Evaluate the separate 12 tasks reserved for validation.
    #[arg(long)]
    holdout: bool,
}
#[derive(Deserialize)]
struct Task {
    project: String,
    query: String,
    keys: Vec<String>,
}

#[derive(Default)]
struct Metrics {
    cases: usize,
    first: usize,
    found: usize,
    source: usize,
    recall: f64,
    precision: f64,
    tests: usize,
    tests_found: usize,
    tokens: usize,
}
impl Metrics {
    fn record(
        &mut self,
        task: &Task,
        tests: &BTreeSet<&str>,
        budget: usize,
        answer: &Value,
    ) -> Result<Vec<String>> {
        let used = tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&answer.to_string())
            .len();
        ensure!(used <= budget, "over budget for {}", task.query);
        let evidence = answer["evidence"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let keys: Vec<_> = evidence
            .iter()
            .map(|v| v["key"].as_str().unwrap().to_owned())
            .collect();
        let actual: BTreeSet<_> = keys.iter().collect();
        ensure!(
            actual.len() == keys.len(),
            "duplicate evidence for {}",
            task.query
        );
        let hits = task.keys.iter().filter(|k| actual.contains(k)).count();
        self.cases += 1;
        self.first += usize::from(keys.first() == task.keys.first());
        self.found += usize::from(actual.contains(&task.keys[0]));
        self.source += usize::from(evidence.iter().any(|v| {
            v["key"] == task.keys[0]
                && v["source"]["text"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
        }));
        self.recall += hits as f64 / task.keys.len() as f64;
        self.precision += hits as f64 / keys.len().max(1) as f64;
        self.tests += tests.len();
        self.tests_found += keys.iter().filter(|k| tests.contains(k.as_str())).count();
        self.tokens += used;
        Ok(keys)
    }
    fn report(&self) -> Value {
        let mean = |x: f64| (1000. * x / self.cases as f64).round() / 1000.;
        json!({"cases":self.cases,"primary_first":self.first,"primary_found":self.found,"primary_with_source":self.source,
            "mean_recall":mean(self.recall),"mean_precision":mean(self.precision),"labeled_tests":self.tests,
            "tests_found":self.tests_found,"mean_tokens":mean(self.tokens as f64)})
    }
}

fn packages() -> Result<BTreeMap<String, PathBuf>> {
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--offline", "--locked", "--format-version", "1"])
        .output()?;
    ensure!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let data: Value = serde_json::from_slice(&out.stdout)?;
    let mut paths = BTreeMap::new();
    for package in data["packages"].as_array().unwrap() {
        let key = format!(
            "{}-{}",
            package["name"].as_str().unwrap(),
            package["version"].as_str().unwrap()
        );
        paths.insert(
            key,
            Path::new(package["manifest_path"].as_str().unwrap())
                .parent()
                .unwrap()
                .to_owned(),
        );
    }
    Ok(paths)
}

// Never create an index or modify the package cache.
fn copy_sources(src: &Path, dest: &Path, extension: &str) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        if ty.is_file() && path.extension().is_some_and(|x| x == extension) {
            fs::copy(path, target)?;
        } else if ty.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            copy_sources(&path, &target, extension)?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    use ContextStrategy::*;
    let options = Options::parse();
    let tasks: Vec<Task> = serde_json::from_str(if options.holdout {
        include_str!("../benchmarks/retrieval-holdout.json")
    } else {
        include_str!("../benchmarks/retrieval-tasks.json")
    })?;
    let baseline: Option<Vec<Value>> = options
        .baseline
        .map(|path| Ok::<_, anyhow::Error>(serde_json::from_slice(&fs::read(path)?)?))
        .transpose()?;
    let packages = packages()?;
    let mut groups = BTreeMap::<(usize, String), Metrics>::new();
    let mut seen = BTreeSet::new();
    for project in tasks
        .iter()
        .map(|t| t.project.as_str())
        .collect::<BTreeSet<_>>()
    {
        let dir = tempfile::tempdir()?;
        if project == "orders" {
            copy_sources(Path::new("examples/orders"), dir.path(), "ts")?;
        } else {
            let root = packages
                .get(project)
                .with_context(|| format!("{project} absent from Cargo.lock"))?;
            for name in ["src", "tests"] {
                if root.join(name).is_dir() {
                    copy_sources(&root.join(name), &dir.path().join(name), "rs")?;
                }
            }
        }
        let ws = Workspace::open(dir.path())?;
        ws.build()?;
        let mut reader = ws.reader()?;
        for task in tasks.iter().filter(|t| t.project == project) {
            ensure!(
                seen.insert(&task.query) && !task.keys.is_empty(),
                "invalid task {}",
                task.query
            );
            let mut tests = BTreeSet::new();
            for key in &task.keys {
                let answer = reader.query(
                    &Request::Search {
                        query: key.clone(),
                        path: None,
                        line: None,
                        column: None,
                        limit: 1,
                    },
                    None,
                )?;
                let symbol = &answer["results"][0];
                ensure!(symbol["key"] == *key, "missing label {project}/{key}");
                if symbol["test"] == true {
                    tests.insert(key.as_str());
                }
            }
            for tokens in [600, 1200, 2000] {
                let request = Request::Context {
                    query: task.query.clone(),
                    task: "bug".into(),
                    tokens,
                };
                let mut score = |name: String, value: &Value| -> Result<()> {
                    let keys = groups
                        .entry((tokens, name.clone()))
                        .or_default()
                        .record(task, &tests, tokens, value)?;
                    if options.details {
                        eprintln!("{}", json!([tokens, name, task.query, keys]));
                    }
                    Ok(())
                };
                if let Some(rows) = &baseline {
                    let row = rows
                        .iter()
                        .find(|r| r["query"] == task.query && r["tokens"] == tokens)
                        .context("missing baseline answer")?;
                    score("Original".into(), &row["answer"])?;
                }
                for strategy in [
                    Auto, Lexical, Traversal, Local, PageRank, Connected, Diverse, Full,
                ] {
                    reader.strategy = strategy;
                    score(format!("{strategy:?}"), &reader.query(&request, None)?)?;
                }
            }
        }
    }
    let mut report = json!({});
    for ((tokens, name), metrics) in groups {
        report[tokens.to_string()][name] = metrics.report();
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
