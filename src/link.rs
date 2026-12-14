//! Cross-module facts are derived from source syntax, never executed.
use crate::syntax::{Boundary, Category, Def, Span};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    external_clients: Vec<Rule>,
}

pub(crate) fn parse_rules(source: &str) -> Result<Vec<Rule>> {
    let Config { external_clients } = toml::from_str(source)
        .map_err(|err| anyhow::anyhow!("invalid codegraph.toml: {}", err.message()))?;
    ensure!(
        external_clients.len() <= 128,
        "codegraph.toml allows at most 128 external clients"
    );
    let mut seen = std::collections::HashSet::new();
    let ident = |name: &str| {
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
    };
    let label = |name: &str| {
        !name.is_empty()
            && name.len() <= 200
            && name
                .replace("::", ".")
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._$/@-".contains(&c))
    };
    for (i, r) in external_clients.iter().enumerate() {
        ensure!(
            label(&r.module)
                && ident(&r.class)
                && ident(&r.method)
                && r.client.as_deref().is_none_or(label)
                && r.target_argument.is_none_or(|a| a < 64)
                && r.http_method
                    .as_ref()
                    .is_none_or(|m| r.category == Category::Http
                        && m.len() <= 16
                        && !m.is_empty()
                        && m.bytes().all(|c| c.is_ascii_alphabetic())),
            "invalid external_clients entry {} in codegraph.toml",
            i + 1
        );
        ensure!(
            seen.insert((&r.module, &r.class, &r.method)),
            "duplicate external client rule in codegraph.toml"
        );
    }
    Ok(external_clients)
}

pub type Values = BTreeMap<String, Fact>;
pub(crate) fn safe_url(raw: &str) -> Option<String> {
    let (url, host) = crate::external::target(raw)?;
    ((host.is_some() || url.starts_with('/')) && !url.contains(['{', '}'])).then_some(url)
}
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Fact {
    pub value: Value,
    pub provenance: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub enum Value {
    Text(String),
    Client {
        client: String,
        base: Option<String>,
        factory: bool,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub module: String,
    pub class: String,
    pub method: String,
    pub category: Category,
    pub target_argument: Option<usize>,
    pub client: Option<String>,
    pub http_method: Option<String>,
}
impl Rule {
    pub(crate) fn boundary(
        &self,
        defs: &[Def],
        site: Span,
        target: Option<String>,
    ) -> Option<Boundary> {
        let target = target.filter(|_| self.category != Category::Database);
        let client = self
            .client
            .clone()
            .unwrap_or_else(|| format!("{}.{}", self.module, self.class));
        let mut result = if self.category == Category::Http {
            crate::external::boundaries(
                vec![crate::external::HttpCall {
                    client: "custom",
                    method: self.http_method.as_ref().map(|s| s.to_ascii_uppercase()),
                    url: target,
                    site,
                }],
                defs,
            )
            .pop()?
        } else {
            crate::external::services(
                vec![crate::external::ServiceCall {
                    sql_verb: None,
                    client: "custom",
                    category: self.category,
                    operation: self.method.clone(),
                    resource: target,
                    site,
                }],
                defs,
            )
            .pop()?
        };
        let outbound = result.outbound.as_mut()?;
        outbound.client = client;
        outbound.provenance.push(format!(
            "codegraph.toml#{}.{}.{}",
            self.module, self.class, self.method
        ));
        Some(result)
    }
}
