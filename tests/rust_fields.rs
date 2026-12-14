use codebase_graph::{Workspace, rust};
use serde_json::json;
use std::fs;
use tempfile::tempdir;

#[test]
fn trace_uses_declared_field_type_and_original_call_site() {
    let source = r#"impl Reader { fn read(&mut self) { self.inner.render(); } }
struct Reader { inner: Output }
struct Output;
impl Output { fn render(&self) {} }
struct Other;
impl Other { fn render(&self) {} }"#;
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("lib.rs"), source).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let request =
        serde_json::from_value(json!({"op":"trace","from":"Reader.read","to":"Output.render"}))
            .unwrap();
    let result = ws.reader().unwrap().query(&request, None).unwrap();
    let edge = &result["path"][0];
    assert_eq!(edge["from"], "lib.rs#Reader.read", "{result}");
    assert_eq!(edge["to"], "lib.rs#Output.render");
    let site = &edge["site"];
    let range = site["start"].as_u64().unwrap() as usize..site["end"].as_u64().unwrap() as usize;
    assert_eq!(&source[range], "self.inner.render");
}

#[test]
fn scoped_paths_and_trait_methods_are_not_inherent_field_calls() {
    let source = r#"struct Reader { inner: Output }
        struct Output;
        impl Output { fn render(&self) {} }
        impl Print for Output { fn print(&self) {} }
        impl Reader { fn read(&self) { self::inner::render(); self.inner.print(); } }"#;
    let unit = rust::extract("lib.rs", source).unwrap();
    assert!(!unit.errors);
    let calls: Vec<_> = unit
        .uses
        .iter()
        .filter(|u| u.kind == "CALLS")
        .map(|u| u.target.as_str())
        .collect();
    assert_eq!(calls, ["self.inner.render", "self.inner.print"]);
}

#[test]
fn unsupported_receivers_and_ambiguous_declarations_keep_the_expression() {
    for (declarations, receiver) in [
        ("struct Reader { inner: Unknown }", "self.inner"),
        ("struct Reader { inner: Box<Output> }", "self.inner"),
        (
            "struct Reader { inner: Alias } type Alias = Output;",
            "self.inner",
        ),
        (
            "struct Reader { inner: Output, inner: Unknown }",
            "self.inner",
        ),
        (
            "struct Reader { inner: Output } struct Output;",
            "self.inner",
        ),
        (
            "struct Reader { inner: Output } impl Output { fn render(&self) {} }",
            "self.inner",
        ),
        ("struct Reader { inner: Output }", "other.inner"),
        ("struct Reader { inner: Output }", "self.inner.inner"),
    ] {
        let source = format!(
            "{declarations} struct Output; impl Output {{ fn render(&self) {{}} }}
            impl Reader {{ fn read(&self) {{ {receiver}.render(); }} }}"
        );
        let unit = rust::extract("lib.rs", &source).unwrap();
        assert!(!unit.errors, "{source}");
        assert_eq!(
            unit.uses[0].target,
            format!("{receiver}.render"),
            "{source}"
        );
    }
}
