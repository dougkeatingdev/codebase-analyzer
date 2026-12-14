//! Optional empirical observations are scoped to a single source inventory.
//! Never infer runtime coverage from the static graph.
use crate::graph::Graph;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub fingerprint: String,
    pub run_id: String,
    pub environment: String,
    pub coverage: Vec<Coverage>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub test: String,
    pub target: String,
    pub line: usize,
    pub end_line: usize,
}

impl Run {
    pub(crate) fn validate(&self, g: &Graph, fingerprint: &str) -> Result<()> {
        ensure!(
            self.fingerprint == fingerprint,
            "coverage fingerprint does not match staged workspace"
        );
        ensure!(
            !self.run_id.trim().is_empty() && !self.environment.trim().is_empty(),
            "run ID and environment required"
        );
        for hit in &self.coverage {
            let test = &g.symbols[*g.keys.get(&hit.test).context("unknown test key")?];
            let target = &g.symbols[*g.keys.get(&hit.target).context("unknown coverage target")?];
            ensure!(
                test.test && !g.files[test.file].pending,
                "coverage requires a valid indexed test"
            );
            ensure!(
                !g.files[target.file].pending
                    && hit.line >= target.span.line
                    && hit.end_line <= target.span.end_line
                    && hit.end_line >= hit.line,
                "coverage range outside target"
            );
        }
        Ok(())
    }
}

pub(crate) fn contracts(g: &Graph, anchor: Option<usize>, limit: usize) -> Value {
    let mut grouped = BTreeMap::<&str, Vec<_>>::new();
    for site in &g.endpoints {
        if site.contract.is_empty() {
            continue;
        }
        grouped.entry(&site.contract).or_default().push(site)
    }
    if let Some(id) = anchor {
        grouped.retain(|_, sites| {
            sites
                .iter()
                .any(|s| s.owner.as_ref() == Some(&g.symbols[id].key))
        });
    }
    let total = grouped.len();
    let mut truncated = total > limit;
    let groups=grouped.into_iter().take(limit).map(|(contract,sites)|{
        truncated|=sites.len()>24;
        json!({"contract":contract,"total":sites.len(),"endpoints":sites.into_iter().take(24).collect::<Vec<_>>()})
    }).collect::<Vec<_>>();
    json!({"method":"contracts","contracts":groups,"total":total,"truncated":truncated,
        "rule":"Exact HTTP method and literal target (without query, fragment or userinfo), or event name. Relative paths and absolute URLs are separate. Mount, host and bus identity may be unknown. Matches are candidates only."})
}
