use crate::graph::Input;
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    path::Path,
    process::{Command, Stdio},
};

/// (source file, callee byte offset) -> declaration file and name offset.
pub type Bindings = HashMap<(usize, usize), Option<(usize, usize)>>;

pub fn check(compiler: &Path, files: &[Input], config: &str) -> Result<Bindings> {
    let sources: Vec<_> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| matches!(f.meta.language.as_str(), "typescript" | "javascript"))
        .map(|(id, f)| (id, &f.meta.path, &f.source))
        .collect();
    if sources.is_empty() {
        return Ok(HashMap::new());
    }
    let mut child = Command::new("node")
        .args([
            "--max-old-space-size=2048",
            "-e",
            include_str!("checker.cjs"),
        ])
        .arg(std::path::absolute(compiler)?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting Node.js for TypeScript resolution")?;
    let write = serde_json::to_writer(
        child.stdin.take().unwrap(),
        &serde_json::json!({"files":sources,"config":config}),
    );
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "TypeScript resolution failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    write?;
    type Row = (usize, usize, Option<(usize, usize)>);
    let rows: Vec<Row> = serde_json::from_slice(&out.stdout)?;
    Ok(rows.into_iter().map(|(a, b, c)| ((a, b), c)).collect())
}
