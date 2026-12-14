use serde::{Deserialize, Serialize};
use tree_sitter::Node;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub line: usize,
    pub end_line: usize,
}

impl From<Node<'_>> for Span {
    fn from(n: Node<'_>) -> Self {
        Self {
            start: n.start_byte(),
            end: n.end_byte(),
            line: n.start_position().row + 1,
            end_line: n.end_position().row + 1,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Unit {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub namespace: String,
    #[serde(default)]
    pub multiple_namespaces: bool,
    /// Receiver spelling at each managed SDK call, for workspace shadow checks.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub external_receivers: std::collections::BTreeMap<usize, String>,
    pub definitions: Vec<Def>,
    pub imports: Vec<Import>,
    pub uses: Vec<Usage>,
    #[serde(default)]
    pub boundaries: Vec<Boundary>,
    pub errors: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Boundary {
    pub owner: String,
    pub kind: String,
    pub contract: String,
    pub span: Span,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound: Option<Outbound>,
}

#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    clap::ValueEnum,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    #[default]
    Http,
    Database,
    Queue,
    Cloud,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outbound {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_verb: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<String>,
    // Older snapshots contain only HTTP requests.
    #[serde(default)]
    pub category: Category,
    pub client: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    pub method: Option<String>,
    pub target: Option<String>,
    pub host: Option<String>,
    pub resolution: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Def {
    /// File-local qualified name. Nested names use a dot, e.g. Cart.checkout.
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub span: Span,
    pub name_span: Span,
    pub exported: bool,
    pub default_export: bool,
    pub test: bool,
    pub docs: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Import {
    /// Module specifier, or empty for a local re-export.
    pub module: String,
    /// Original name ("default", "*" or empty for a side-effect import).
    pub imported: String,
    /// Local binding or exported alias, "*" for export *.
    pub local: String,
    pub reexport: bool,
    pub span: Span,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Qualified definition name of the caller, empty at module scope.
    pub owner: String,
    /// Local target expression, e.g. net or pricing.net. Never infer global bindings.
    pub target: String,
    /// CALLS, REFERENCES, IMPLEMENTS, READS or WRITES.
    pub kind: String,
    pub span: Span,
}
