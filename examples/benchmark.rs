use anyhow::{Context, Result, ensure};
use codebase_graph::{Request, Workspace};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::Path,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const FUNCTIONS_PER_MODULE: usize = 50;
const RUNS: usize = 7;

fn write_fixture(root: &Path, modules: usize) -> Result<()> {
    fs::create_dir_all(root.join("modules"))?;
    fs::write(
        root.join("shared.ts"),
        "export function shared_util() { return 1; }\n",
    )?;
    for module in 0..modules {
        let next = (module + 1) % modules;
        let dir = root.join("modules").join(format!("module_{module:04}"));
        fs::create_dir_all(&dir)?;
        let mut source = format!(
            "import {{ fn_{next:04}_000 as next_module_fn }} from \"../module_{next:04}/index.ts\";\nimport {{ shared_util }} from \"../../shared.ts\";\n"
        );
        for function in 0..FUNCTIONS_PER_MODULE {
            let one = (function + 1) % FUNCTIONS_PER_MODULE;
            let two = (function + 2) % FUNCTIONS_PER_MODULE;
            source.push_str(&format!(
                "export function fn_{module:04}_{function:03}() {{ fn_{module:04}_{one:03}(); fn_{module:04}_{two:03}(); next_module_fn(); shared_util(); }}\n"
            ));
        }
        fs::write(dir.join("index.ts"), source)?;
    }
    Ok(())
}

fn percentile(samples: &[Duration], p: f64) -> f64 {
    let mut ms: Vec<_> = samples.iter().map(Duration::as_secs_f64).collect();
    ms.sort_by(f64::total_cmp);
    let at = ((ms.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(ms.len() - 1);
    ms[at] * 1_000.0
}

fn summary(samples: &[Duration]) -> Value {
    json!({
        "runs": samples.len(),
        "p50_ms": percentile(samples, 0.50),
        "p95_ms": percentile(samples, 0.95),
        "samples_ms": samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect::<Vec<_>>(),
    })
}

fn timed<T>(f: impl FnOnce() -> Result<T>) -> Result<(T, Duration)> {
    let start = Instant::now();
    let result = f()?;
    Ok((result, start.elapsed()))
}

fn main() -> Result<()> {
    let modules = env::args()
        .nth(1)
        .map(|s| {
            s.parse::<usize>()
                .context("module count must be an integer")
        })
        .transpose()?
        .unwrap_or(4);
    ensure!(
        (2..=1_000).contains(&modules),
        "module count must be in 2..=1000"
    );
    let root = tempdir()?;
    write_fixture(root.path(), modules)?;
    let ws = Workspace::open(root.path())?;
    let (build, build_time) = timed(|| ws.build())?;

    let expected_functions = modules * FUNCTIONS_PER_MODULE;
    // Build.symbols counts non-file symbols, excluding the internal module nodes.
    let expected_symbols = expected_functions + 1;
    ensure!(
        build.revision.symbols == expected_symbols,
        "symbol count mismatch: got {}, expected {}",
        build.revision.symbols,
        expected_symbols
    );

    let mut reader = ws.reader()?;
    let search = Request::Search {
        query: "fn_0000_000".into(),
        path: None,
        line: None,
        column: None,
        limit: 10,
    };
    let impact = Request::Impact {
        external: None,
        symbol: Some("shared_util".into()),
        diff: false,
        depth: 1,
    };
    let cycles = Request::Analyze {
        category: None,
        host: None,
        client: None,
        target: None,
        directory: None,
        operation: None,
        group_by: None,
        offset: 0,
        method: "cycles".into(),
        symbol: None,
        limit: 100,
        relations: "CALLS".into(),
    };
    let context = Request::Context {
        query: "shared utility callers".into(),
        tokens: 2_000,
        task: "feature".into(),
    };
    let bug_context = Request::Context {
        query: "shared_util".into(),
        tokens: 1200,
        task: "bug".into(),
    };

    // Populate the reader's graph cache and warm tokenization before sampling.
    reader.query(&search, None)?;
    reader.query(&impact, None)?;
    reader.query(&cycles, None)?;
    reader.query(&context, None)?;
    let sample = reader.query(&bug_context, None)?;
    ensure!(
        sample["evidence"][0]["key"]
            .as_str()
            .is_some_and(|key| key.ends_with("#shared_util")),
        "missing bug anchor"
    );

    let mut search_times = Vec::with_capacity(RUNS);
    let mut impact_times = Vec::with_capacity(RUNS);
    let mut context_times = Vec::with_capacity(RUNS);
    let mut bug_times = Vec::with_capacity(RUNS);
    let mut search_result = Value::Null;
    let mut impact_result = Value::Null;
    let mut cycles_result = Value::Null;
    let mut context_result = Value::Null;
    for _ in 0..RUNS {
        let (value, elapsed) = timed(|| reader.query(&search, None))?;
        search_result = value;
        search_times.push(elapsed);
        let (value, elapsed) = timed(|| reader.query(&impact, None))?;
        impact_result = value;
        impact_times.push(elapsed);
        let (value, _) = timed(|| reader.query(&cycles, None))?;
        cycles_result = value;
        let (value, elapsed) = timed(|| reader.query(&context, None))?;
        context_result = value;
        context_times.push(elapsed);
        let (_, elapsed) = timed(|| reader.query(&bug_context, None))?;
        bug_times.push(elapsed);
    }

    let expected_calls = expected_functions * 4;
    ensure!(
        cycles_result["sites"] == expected_calls,
        "CALLS count mismatch: got {}, expected {expected_calls}",
        cycles_result["sites"]
    );
    ensure!(
        cycles_result["largest_component"] == expected_functions,
        "largest SCC mismatch: got {}, expected {expected_functions}",
        cycles_result["largest_component"]
    );
    ensure!(
        cycles_result["recursive_component_count"] == 1,
        "expected exactly one recursive SCC"
    );
    let callers = impact_result["callers"]
        .as_array()
        .context("impact omitted callers")?;
    let distinct_caller_files = callers
        .iter()
        .filter_map(|row| row["path"].as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    ensure!(
        distinct_caller_files == modules.min(24),
        "impact caller-file diversity mismatch: got {distinct_caller_files}, expected {}",
        modules.min(24)
    );

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "fixture": {
                "modules": modules,
                "functions_per_module": FUNCTIONS_PER_MODULE,
                "expected_symbols": expected_symbols,
                "expected_calls": expected_calls,
            },
            "counts": {
                "symbols": build.revision.symbols,
                "calls": cycles_result["sites"],
                "sccs": cycles_result["component_count"],
                "recursive_sccs": cycles_result["recursive_component_count"],
                "largest_scc": cycles_result["largest_component"],
                "impact_callers": callers.len(),
                "distinct_impact_caller_files": distinct_caller_files,
            },
            "timings": {
                "build_ms": build_time.as_secs_f64() * 1000.0,
                "warm_search": summary(&search_times),
                "impact": summary(&impact_times),
                "context": summary(&context_times),
                "bug_context": summary(&bug_times),
            },
            "sample": {
                "search_status": search_result["status"],
                "impact_truncated": impact_result["truncated"],
                "context_status": context_result["status"],
            }
        }))?
    );
    Ok(())
}
