//! Instrumented, local agent workbench for the matched repair trials.
//! Only run the grading script on trusted, reviewed changes.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn sources(root: &Path) -> Result<Vec<String>> {
    fn visit(root: &Path, p: &Path, out: &mut Vec<String>) -> Result<()> {
        for entry in fs::read_dir(p)? {
            let e = entry?;
            let path = e.path();
            let kind = e.file_type()?;
            if kind.is_dir()
                && !e.file_name().to_string_lossy().starts_with('.')
                && e.file_name() != "target"
            {
                visit(root, &path, out)?;
            } else if kind.is_file()
                && matches!(
                    path.extension().and_then(|x| x.to_str()),
                    Some("ts" | "rs" | "js")
                )
            {
                out.push(
                    path.strip_prefix(root)?
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
        Ok(())
    }
    let mut paths = vec![];
    visit(root, root, &mut paths)?;
    paths.sort();
    Ok(paths)
}

fn binary() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let name = format!("codegraph{}", env::consts::EXE_SUFFIX);
    let sibling = exe.with_file_name(&name);
    Ok(if sibling.exists() {
        sibling
    } else {
        exe.parent().unwrap().parent().unwrap().join(name)
    })
}

fn index(root: &Path) -> Result<()> {
    ensure!(
        Command::new(binary()?)
            .arg("-r")
            .arg(root)
            .arg("build")
            .stdout(Stdio::null())
            .status()?
            .success(),
        "index failed"
    );
    Ok(())
}

fn mcp(root: &Path, name: &str, args: Value) -> Result<Value> {
    let mut child = Command::new(binary()?)
        .arg("-r")
        .arg(root)
        .args(["mcp", "--snapshot"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut rpc = |id: i32, method: &str, params: Value| -> Result<Value> {
        let mut request = json!({"jsonrpc":"2.0","method":method,"params":params});
        if id != 0 {
            request["id"] = json!(id);
        }
        writeln!(input, "{request}")?;
        if id == 0 {
            return Ok(Value::Null);
        }
        for line in &mut lines {
            let mut reply: Value = serde_json::from_str(&line?)?;
            if reply["id"] != id {
                continue;
            }
            ensure!(reply.get("error").is_none(), "MCP error {}", reply["error"]);
            return Ok(reply["result"].take());
        }
        bail!("MCP closed without reply")
    };
    let response = (|| -> Result<Value> {
        rpc(
            1,
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"repair","version":"1"}}),
        )?;
        rpc(0, "notifications/initialized", json!({}))?;
        let mut result = rpc(2, "tools/call", json!({"name":name,"arguments":args}))?;
        ensure!(
            result.get("structuredContent").is_some(),
            "no structured result"
        );
        Ok(result["structuredContent"].take())
    })();
    drop(input);
    ensure!(child.wait()?.success(), "MCP process failed");
    response
}

fn events(dir: &Path) -> Result<Vec<Value>> {
    let log = dir.join("events.jsonl");
    if !log.exists() {
        return Ok(vec![]);
    }
    fs::read_to_string(log)?
        .lines()
        .map(|s| Ok(serde_json::from_str(s)?))
        .collect()
}

fn source_paths(v: &Value, paths: &mut BTreeSet<String>) {
    match v {
        Value::Object(map) => {
            if let Some(path) = v["path"].as_str()
                && v["text"].is_string()
            {
                paths.insert(path.to_string());
            }
            for child in map.values() {
                source_paths(child, paths);
            }
        }
        Value::Array(items) => {
            for item in items {
                source_paths(item, paths);
            }
        }
        _ => {}
    }
}

fn action(
    root: &Path,
    mode: &str,
    history: &[Value],
    args: &[String],
    paths: &mut BTreeSet<String>,
) -> Result<String> {
    let op = args[0].as_str();
    let arg = |n: usize| args.get(n).map(String::as_str).context("missing argument");
    ensure!(
        history.len() < 12 || op == "finish",
        "trial action limit reached"
    );
    if mode == "first"
        && !history
            .iter()
            .any(|e| e["args"][0] == "mcp" && e["ok"] == true)
    {
        ensure!(
            op == "mcp",
            "graph-first condition requires an MCP query first"
        );
    }
    if op == "mcp" {
        ensure!(mode != "plain", "MCP disabled");
        let mut params = json!({});
        for pair in args.iter().skip(2) {
            let (k, v) = pair.split_once('=').context("expected key=value")?;
            params[k] = match k {
                "tokens" | "limit" | "line" | "column" | "depth" | "hops" => {
                    json!(v.parse::<usize>()?)
                }
                "diff" => json!(v.parse::<bool>()?),
                _ => json!(v),
            };
        }
        // The trial uses a separate stdio session per query. Refresh once
        // after edits so follow-ups cannot silently navigate the old graph.
        if history
            .iter()
            .rev()
            .find(|e| e["ok"] == true && matches!(e["args"][0].as_str(), Some("edit" | "mcp")))
            .is_some_and(|e| e["args"][0] == "edit")
        {
            index(root)?;
        }
        let answer = mcp(root, arg(1)?, params)?;
        ensure!(
            answer["status"] != "pending" && answer["status"] != "error",
            "{answer}"
        );
        source_paths(&answer, paths);
        return Ok(answer.to_string());
    }
    if op == "finish" {
        return Ok("finished".into());
    }
    let files = sources(root)?;
    if op == "list" {
        return Ok(files.join("\n"));
    }
    if op == "find" {
        let needle = arg(1)?.to_lowercase();
        let mut hits = vec![];
        for path in files {
            if args.get(2).is_some_and(|filter| !path.contains(filter)) {
                continue;
            }
            let content = fs::read_to_string(root.join(&path))?;
            for (i, line) in content.lines().enumerate() {
                if line.to_lowercase().contains(&needle) {
                    hits.push(format!(
                        "{}:{}: {}",
                        path,
                        i + 1,
                        line.chars().take(240).collect::<String>()
                    ));
                    if hits.len() == 30 {
                        hits.push("... narrow the search".into());
                        return Ok(hits.join("\n"));
                    }
                }
            }
        }
        return Ok(if hits.is_empty() {
            "no match".into()
        } else {
            hits.join("\n")
        });
    }
    let key = arg(1)?;
    ensure!(
        files.iter().any(|path| path == key),
        "use a listed source path"
    );
    let path = root.join(key);
    let text = fs::read_to_string(&path)?;
    match op {
        "read" => {
            let start: usize = arg(2)?.parse()?;
            let end: usize = arg(3)?.parse()?;
            ensure!(
                start > 0 && end >= start && end - start < 100,
                "read 1..100 lines"
            );
            paths.insert(key.to_owned());
            Ok(text
                .lines()
                .enumerate()
                .skip(start - 1)
                .take(end - start + 1)
                .map(|(i, s)| format!("{}: {}", i + 1, s))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "edit" => {
            let (old, new) = (arg(2)?, arg(3)?);
            ensure!(
                args.len() == 4 && !old.is_empty() && text.matches(old).count() == 1,
                "expected one exact occurrence"
            );
            ensure!(old != new, "no change");
            fs::write(path, text.replacen(old, new, 1))?;
            Ok("edited".into())
        }
        _ => bail!("unknown operation"),
    }
}

fn summarize(dir: &Path, task: &Value) -> Result<Value> {
    let rows = events(dir)?;
    let first = rows.first().context("no actions")?;
    let last = rows.last().unwrap();
    ensure!(
        last["args"][0] == "finish" && last["ok"] == true,
        "incomplete run"
    );
    let count = |s: &str| tiktoken_rs::o200k_base_singleton().encode_ordinary(s).len();
    let mut inputs = 0;
    let mut outputs = 0;
    let mut files = BTreeSet::new();
    let mut off_target = 0;
    let mut operations = std::collections::BTreeMap::<String, usize>::new();
    for row in &rows[..rows.len() - 1] {
        let args = &row["args"];
        let op = args[0].as_str().unwrap();
        *operations.entry(op.into()).or_default() += 1;
        inputs += count(&args.to_string());
        outputs += count(row["response"].as_str().unwrap());
        for file in row["paths"].as_array().unwrap() {
            files.insert(file.as_str().unwrap());
            off_target += usize::from(!task["expected_files"].as_array().unwrap().contains(file));
        }
    }
    let elapsed = last["end"].as_u64().unwrap() - first["start"].as_u64().unwrap();
    Ok(
        json!({"actions":rows.len()-1,"operations":operations,"elapsed_ms":elapsed,
        "source_files":files,"off_target_source_reads":off_target,"request_tokens":inputs,
        "response_tokens":outputs,"tool_tokens":inputs+outputs,"errors":rows.iter().filter(|v|v["ok"]==false).count()}),
    )
}

fn main() -> Result<()> {
    let mut argv = env::args().skip(1);
    let suite = argv.next().context("repair SUITE TASK-MODE OP [args]")?;
    ensure!(
        !suite.is_empty() && suite.chars().all(|c| c.is_ascii_alphanumeric()),
        "invalid suite"
    );
    let trial = argv.next().context("missing trial")?;
    let (id, mode) = trial.rsplit_once('-').context("expected task-mode")?;
    ensure!(
        matches!(mode, "plain" | "optional" | "first")
            && Path::new(id)
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
        "invalid trial"
    );
    let suite = Path::new("tmp/repairs").join(suite);
    let tasks: Vec<Value> = serde_json::from_slice(&fs::read(suite.join("tasks.json"))?)?;
    let task = tasks
        .iter()
        .find(|t| t["task"] == id)
        .context("unknown task")?;
    let dir = suite.join(&trial);
    let root = dir.join("srcroot");
    let args: Vec<_> = argv.collect();
    let op = args.first().context("missing action")?.as_str();
    if op == "report" {
        println!("{}", summarize(&dir, task)?);
        return Ok(());
    }
    let history = events(&dir)?;
    ensure!(
        !history
            .iter()
            .any(|e| e["args"][0] == "finish" && e["ok"] == true),
        "already finished"
    );
    if op == "index" {
        ensure!(
            history.is_empty() && mode != "plain",
            "index only before an MCP trial"
        );
        return index(&root);
    }
    let mut paths = BTreeSet::new();
    let start = now();
    let result = action(&root, mode, &history, &args, &mut paths);
    let response = match &result {
        Ok(s) => s.clone(),
        Err(e) => format!("error: {e}"),
    };
    let event = json!({"args":args,"start":start,"end":now(),"ok":result.is_ok(),"response":response,"paths":paths});
    let mut log = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("events.jsonl"))?;
    writeln!(log, "{event}")?;
    println!("{response}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trial_modes_and_path_boundaries() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("app.ts"), "function first() {}").unwrap();
        let run = |mode: &str, args: &[&str]| {
            action(
                root.path(),
                mode,
                &[],
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &mut BTreeSet::new(),
            )
        };
        assert!(run("plain", &["mcp", "search", "query=x"]).is_err());
        assert!(run("first", &["list"]).is_err());
        assert!(run("optional", &["read", "../app.ts", "1", "3"]).is_err());
        assert!(run("plain", &["edit", "app.ts", "missing", "value"]).is_err());
        assert_eq!(
            run("optional", &["edit", "app.ts", "first", "second"]).unwrap(),
            "edited"
        );
        assert!(
            run("plain", &["find", "second"])
                .unwrap()
                .contains("app.ts:1")
        );
    }

    #[test]
    fn counted_actions_exclude_finish_and_deduplicate_graph_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = BTreeSet::new();
        source_paths(
            &json!({"evidence":[{"source":{"path":"other.rs","text":"a"}},{"source":{"path":"other.rs","text":"b"}}]}),
            &mut paths,
        );
        let event = json!({"args":["mcp","context"],"paths":paths,"start":100,"end":150,"response":"abc","ok":true});
        let end = json!({"args":["finish"],"start":200,"end":210,"ok":true});
        fs::write(dir.path().join("events.jsonl"), format!("{event}\n{end}\n")).unwrap();
        let report = summarize(dir.path(), &json!({"expected_files":["app.rs"]})).unwrap();
        assert_eq!(report["off_target_source_reads"], 1);
        assert_eq!(report["actions"], 1);
        assert_eq!(report["elapsed_ms"], 110);
        assert_eq!(report["response_tokens"], 1);
    }
}
