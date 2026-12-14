use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const COMMIT_CAP: usize = 500;
const HALF_LIFE_SECONDS: f64 = 365.25 * 24.0 * 60.0 * 60.0;

/// Finds historically co-changed, source-like files for a workspace-relative file.
/// These associations describe repository history and do not establish causation.
pub fn history(root: &Path, path: &str, limit: usize) -> anyhow::Result<Value> {
    history_at(root, path, limit, "HEAD")
}
pub(crate) fn history_at(
    root: &Path,
    path: &str,
    limit: usize,
    commit: &str,
) -> anyhow::Result<Value> {
    ensure!(
        commit == "HEAD"
            || matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid commit ID"
    );
    let root = root.canonicalize().context("opening workspace root")?;
    ensure!(root.is_dir(), "workspace root is not a directory");
    let path = normalize_relative(path)?;
    ensure!(
        eligible(&path),
        "history only supports indexed source and configuration paths"
    );
    let target_path = root.join(&path);
    if target_path.exists() {
        let canonical = target_path.canonicalize()?;
        ensure!(
            canonical.starts_with(&root),
            "indexed path escaped workspace"
        );
        ensure!(canonical.is_file(), "indexed path is not a file");
    }

    let prefix = git_prefix(&root)?;
    let git_target = format!("{prefix}{path}");
    let output = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args([
            "log",
            "--no-merges",
            "--max-count=500",
            "--format=%H%x00%ct",
            "--name-only",
            "--no-renames",
            commit,
            "--",
        ])
        .arg(".")
        .output()
        .context("running local git history")?;
    ensure!(
        output.status.success(),
        "git history failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let raw = String::from_utf8(output.stdout).context("git history contains non-UTF-8 output")?;
    let commits = parse_log(&raw, &prefix);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let target_commits: Vec<(f64, &BTreeSet<String>)> = commits
        .iter()
        .filter(|c| c.paths.contains(&git_target))
        .map(|c| (weight(now, c.epoch), &c.paths))
        .collect();
    let target_weight: f64 = target_commits.iter().map(|(w, _)| w).sum();
    let mut joint: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    let mut marginal: BTreeMap<String, f64> = BTreeMap::new();
    for commit in &commits {
        let w = weight(now, commit.epoch);
        for candidate in &commit.paths {
            *marginal.entry(candidate.clone()).or_default() += w;
        }
    }
    for (w, paths) in &target_commits {
        for candidate in paths.iter().filter(|p| *p != &git_target) {
            let entry = joint.entry(candidate.clone()).or_default();
            entry.0 += 1;
            entry.1 += w;
        }
    }
    let total_commit_weight: f64 = commits.iter().map(|c| weight(now, c.epoch)).sum();
    let mut results = Vec::new();
    for (candidate, (support, joint_weight)) in joint {
        if !eligible_workspace_path(&candidate, &prefix) {
            continue;
        }
        let workspace_path = candidate.strip_prefix(&prefix).unwrap_or(&candidate);
        if workspace_path.is_empty() || workspace_path == path {
            continue;
        }
        let confidence = if target_weight > 0.0 {
            joint_weight / target_weight
        } else {
            0.0
        };
        let candidate_probability = if total_commit_weight > 0.0 {
            marginal.get(&candidate).copied().unwrap_or_default() / total_commit_weight
        } else {
            0.0
        };
        let lift = if candidate_probability > 0.0 {
            confidence / candidate_probability
        } else {
            0.0
        };
        results.push((confidence, support, workspace_path.to_string(), lift));
    }
    results.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    results.truncate(limit.min(100));

    let oldest = commits.last().map(|c| c.epoch);
    let newest = commits.first().map(|c| c.epoch);
    let associations: Vec<Value> = results.iter().map(|(confidence,support,candidate,lift)| json!({
        "path":candidate,"confidence":round(*confidence),"support":support,"lift":round(*lift)
    })).collect();
    Ok(json!({
        "path":path,
        "commit":commit,
        "method":"time-decayed conditional co-change",
        "half_life_days":365.25,
        "commits_examined":commits.len(),
        "horizon":{"from_epoch":oldest,"to_epoch":newest},
        "target_commits":target_commits.len(),
        "associations":associations,
        "warning":"Historical co-change is an association and does not establish causation."
    }))
}

fn round(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}
fn weight(now: i64, epoch: i64) -> f64 {
    let age = now.saturating_sub(epoch).max(0) as f64;
    2.0_f64.powf(-age / HALF_LIFE_SECONDS)
}

fn normalize_relative(path: &str) -> anyhow::Result<String> {
    ensure!(!path.is_empty(), "path must be workspace-relative");
    let p = Path::new(path);
    ensure!(!p.is_absolute(), "path must be workspace-relative");
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(part) => {
                let s = part.to_str().context("path is not UTF-8")?;
                ensure!(!s.is_empty(), "invalid path");
                parts.push(s.to_string());
            }
            Component::CurDir => {}
            _ => anyhow::bail!("path must not escape the workspace"),
        }
    }
    ensure!(!parts.is_empty(), "path must name a file");
    Ok(parts.join("/"))
}

fn eligible(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    crate::store::language(path).is_some()
        || matches!(
            name,
            "package.json"
                | "package-lock.json"
                | "yarn.lock"
                | "pnpm-lock.yaml"
                | "Cargo.toml"
                | "Cargo.lock"
                | "jsconfig.json"
                | "tsconfig.json"
        )
        || (name.starts_with("tsconfig.") && name.ends_with(".json"))
}

fn eligible_workspace_path(git_path: &str, prefix: &str) -> bool {
    let Some(path) = git_path.strip_prefix(prefix) else {
        return false;
    };
    !path.is_empty() && eligible(path)
}

fn git_prefix(root: &Path) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-prefix"])
        .output()
        .context("finding git workspace prefix")?;
    ensure!(out.status.success(), "path is not inside a git worktree");
    let prefix = String::from_utf8(out.stdout)?.trim().replace('\\', "/");
    Ok(prefix)
}

#[derive(Default)]
struct Commit {
    epoch: i64,
    paths: BTreeSet<String>,
}

fn parse_log(raw: &str, prefix: &str) -> Vec<Commit> {
    let mut commits: Vec<Commit> = Vec::new();
    for line in raw.lines() {
        if let Some((hash, rest)) = line.split_once('\0')
            && hash.len() >= 40
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            if commits.len() == COMMIT_CAP {
                break;
            }
            let epoch = rest.trim().parse().unwrap_or_default();
            commits.push(Commit {
                epoch,
                paths: BTreeSet::new(),
            });
            continue;
        }
        let file = line.trim_end_matches('\r');
        if let Some(commit) = commits.last_mut() {
            let file = file.strip_prefix(prefix).unwrap_or(file);
            if !file.is_empty() && eligible(file) {
                commit.paths.insert(format!("{prefix}{file}"));
            }
        }
    }
    commits
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};
    use tempfile::tempdir;

    fn git(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fn commit(root: &Path, files: &[(&str, &str)], date: &str, message: &str) {
        for (path, body) in files {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, body).unwrap();
        }
        git(root, &["add", "."]);
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(root).args(["commit", "-m", message]);
        cmd.env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn reports_deterministic_workspace_scoped_cochange() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        commit(
            root,
            &[
                ("packages/app/main.ts", "export const x = 1;"),
                ("packages/app/price rules.ts", "export const y = 1;"),
            ],
            "2024-01-01T00:00:00Z",
            "initial",
        );
        commit(
            root,
            &[
                ("packages/app/main.ts", "export const x = 2;"),
                ("packages/app/price rules.ts", "export const y = 2;"),
                ("secrets.env", "PASSWORD=never-return-this"),
            ],
            "2024-02-01T00:00:00Z",
            "together",
        );
        commit(
            root,
            &[("packages/app/main.ts", "export const x = 3;")],
            "2024-03-01T00:00:00Z",
            "alone",
        );
        let value = history(&root.join("packages/app"), "main.ts", 10).unwrap();
        assert_eq!(value["commits_examined"], 3);
        assert_eq!(value["target_commits"], 3);
        let pairs = value["associations"].as_array().unwrap();
        assert_eq!(pairs[0]["path"], "price rules.ts");
        assert_eq!(pairs[0]["support"], 2);
        assert!(value.to_string().contains("does not establish causation"));
        assert!(!value.to_string().contains("secrets.env"));
        assert!(!value.to_string().contains("PASSWORD"));
    }

    #[test]
    fn rejects_escaping_and_non_source_paths() {
        assert!(normalize_relative("../secret.ts").is_err());
        assert!(!eligible("passwords.env"));
    }
}
