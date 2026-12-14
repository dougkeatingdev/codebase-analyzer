use codebase_graph::{Reader, Workspace};
use serde_json::{Value, json};
use std::fs;
use tempfile::{TempDir, tempdir};

fn index(files: &[(&str, &str)]) -> (TempDir, Reader) {
    let dir = tempdir().unwrap();
    for (name, source) in files {
        fs::write(dir.path().join(name), source).unwrap();
    }
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    (dir, ws.reader().unwrap())
}
fn ask(reader: &mut Reader, request: Value) -> Value {
    reader
        .query(&serde_json::from_value(request).unwrap(), None)
        .unwrap()
}

#[test]
fn prose_finds_embedded_identifiers_at_their_own_lines_and_respects_rebuilds() {
    let src = format!(
        "fn receive() {{\n{}    fail(Error::MalformedPacket);\n}}",
        "    poll();\n".repeat(32)
    );
    let (dir, mut reader) = index(&[
        ("wire.rs", &src),
        ("other.rs", "fn classify() { flag(MALFORMED_PACKET); }"),
    ]);
    let query = "reports malformed packet during upload";
    let search = json!({"op":"search","query":query,"path":"wire.rs"});
    let hit = ask(&mut reader, search.clone());
    assert_eq!(hit["results"][0]["key"], "wire.rs#receive", "{hit}");
    assert_eq!(hit["results"].as_array().unwrap().len(), 1);
    let ctx = ask(
        &mut reader,
        json!({"op":"context","task":"bug","tokens":1200,"query":query}),
    );
    let item = ctx["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["matched_by"] == "body_identifier")
        .unwrap();
    let text = item["source"]["text"].as_str().unwrap();
    assert!(
        text.contains("MalformedPacket") || text.contains("MALFORMED_PACKET"),
        "{ctx}"
    );
    fs::write(dir.path().join("wire.rs"), "fn receive() {}").unwrap();
    Workspace::open(dir.path()).unwrap().build().unwrap();
    assert_eq!(ask(&mut reader, search)["status"], "no_match");
}

#[test]
fn auto_uses_graph_structure_and_respects_overrides() {
    let (_dir, mut reader) = index(&[(
        "hub.ts",
        r#"
function a() {} function b() {} function c() {}
function distribute() { a(); b(); c(); }
function repeat() { a(); a(); a(); }
function verified() { a(); b(); c(); }
test("handles all", ()=>verified());
"#,
    )]);
    let request =
        |query: &str, task: &str| json!({"op":"context","query":query,"task":task,"tokens":1200});
    assert_eq!(
        ask(&mut reader, request("distribute", "bug"))["strategy"],
        "page_rank"
    );
    for q in ["repeat", "verified", "distribute to workers"] {
        assert_eq!(ask(&mut reader, request(q, "bug"))["strategy"], "local");
    }
    assert_eq!(
        ask(&mut reader, request("distribute", "feature"))["strategy"],
        "full"
    );
    reader.strategy = codebase_graph::ContextStrategy::Traversal;
    assert_eq!(
        ask(&mut reader, request("distribute", "bug"))["strategy"],
        "traversal"
    );
}

#[test]
fn associated_functions_follow_explicit_modules_and_keep_the_caller_site() {
    let (_dir, mut reader) = index(&[
        (
            "lib.rs",
            "mod wire; mod ui; struct Data; impl Data {fn decode() {}}",
        ),
        ("wire.rs", "pub struct Data; impl Data {pub fn decode() {}}"),
        (
            "ui.rs",
            "fn load() {crate::wire::Data::decode();}\nfn other(){crate::Data::decode();}\nfn missing(){crate::absent::Data::decode();}",
        ),
    ]);
    let trace = |from: &str, to: &str| json!({"op":"trace","from":from,"to":to});
    let answer = ask(&mut reader, trace("load", "wire.rs#Data.decode"));
    assert_eq!(answer["path"][0]["path"], "ui.rs", "{answer}");
    assert_eq!(
        ask(&mut reader, trace("other", "lib.rs#Data.decode"))["path"][0]["site"]["line"],
        2
    );
    for from in ["missing", "other"] {
        assert_eq!(
            ask(&mut reader, trace(from, "wire.rs#Data.decode"))["status"],
            "no_match"
        );
    }
}

#[test]
fn assertion_paths_cross_inline_modules_and_grouped_imports() {
    let lib = r#"mod tax;
use crate::{tax::calculate as amount, tax::rate};
pub fn total() -> i32 { amount() * rate() }
mod nested {
    fn total() -> i32 { 0 }
    mod tests {
        #[test] fn charges() {
            assert_eq!(super::super::total(), 8);
        }
        #[test] fn zero() { assert_eq!(super::total(), 0); }
    }
}"#;
    let (_dir, mut reader) = index(&[
        ("lib.rs", lib),
        (
            "tax.rs",
            "pub fn calculate() -> i32 {4}\npub fn rate() -> i32 {2}",
        ),
    ]);
    for target in ["calculate", "rate"] {
        let path = ask(
            &mut reader,
            json!({"op":"trace","from":"charges","to":target}),
        );
        assert_eq!(path["path"][0]["to"], "lib.rs#total", "{path}");
        assert_eq!(path["path"][1]["to"], format!("tax.rs#{target}"));
        let site = &path["path"][0]["site"];
        assert_eq!(site["line"], 8);
        let range =
            site["start"].as_u64().unwrap() as usize..site["end"].as_u64().unwrap() as usize;
        assert_eq!(&lib[range], "super::super::total");
    }
    let impact = ask(&mut reader, json!({"op":"impact","symbol":"lib.rs#total"}));
    assert_eq!(impact["candidate_tests"].as_array().unwrap().len(), 1);
    assert!(
        impact["candidate_tests"]
            .to_string()
            .contains("tests.charges")
    );
    let nested = ask(
        &mut reader,
        json!({"op":"trace","from":"zero","to":"nested.total"}),
    );
    assert_eq!(nested["path"][0]["to"], "lib.rs#nested.total");
}

#[test]
fn nested_suite_calls_have_real_owners_and_labels_do_not_bind() {
    let src = r#"function submit() {}
describe("cart", () => {
  describe("checkout", () => {
    it("works", () => submit());
  });
});
test("submit", () => submit());
test("phantom", () => {});
function unrelated() { phantom(); }"#;
    let (_dir, mut reader) = index(&[("cases.ts", src)]);
    let result = ask(
        &mut reader,
        json!({"op":"impact","symbol":"cases.ts#submit"}),
    );
    assert_eq!(
        result["candidate_tests"].as_array().unwrap().len(),
        2,
        "{result}"
    );
    let trace = ask(
        &mut reader,
        json!({"op":"trace","from":"cart.checkout.works","to":"cases.ts#submit"}),
    );
    assert_eq!(trace["path"][0]["site"]["line"], 4);
    let unrelated = ask(
        &mut reader,
        json!({"op":"trace","from":"unrelated","to":"phantom"}),
    );
    assert_eq!(unrelated["status"], "no_match");
}

#[test]
fn issue_mentions_keep_implementation_and_regression_in_one_file() {
    let src = r#"/// Reject an expired credential.
    /// Returns the cached user's ID.
    #[inline]
    pub fn check_session() -> u32 { 1 }
    #[test] fn check_session_expiration() {assert_eq!(check_session(), 1);}
    #[test] fn check_session_refresh() {assert_eq!(check_session(), 1);}"#;
    let (_dir, mut reader) = index(&[("lib.rs", src)]);
    let answer = ask(
        &mut reader,
        json!({"op":"context","query":"check session expiration","task":"bug","tokens":600}),
    );
    let items = answer["evidence"].as_array().unwrap();
    assert_eq!(items[0]["key"], "lib.rs#check_session", "{answer}");
    assert!(items.iter().any(|v| v["key"]=="lib.rs#check_session_expiration" && v["role"]=="candidate_test"),"{answer}");
    let search = ask(
        &mut reader,
        json!({"op":"search","query":"credential expired"}),
    );
    assert_eq!(search["results"][0]["key"], "lib.rs#check_session");
}

#[test]
fn name_matches_do_not_create_impact_or_trace_edges() {
    let src = r#"pub fn encode_record() {}
    #[test] fn encode_record_empty() { custom_assert!(encode_record()); }"#;
    let (_dir, mut reader) = index(&[("lib.rs", src)]);
    let result = ask(
        &mut reader,
        json!({"op":"context","task":"bug","query":"encode_record","tokens":600}),
    );
    let item = &result["evidence"][1];
    assert_eq!(item["key"], "lib.rs#encode_record_empty", "{result}");
    assert_eq!(item["matched_by"], "test_name");
    assert!(item.get("via").is_none());
    let impact = ask(&mut reader, json!({"op":"impact","symbol":"encode_record"}));
    assert_eq!(impact["candidate_tests"], json!([]));
    let trace = ask(
        &mut reader,
        json!({"op":"trace","from":"encode_record_empty","to":"encode_record"}),
    );
    assert_eq!(trace["status"], "no_match");
}

#[test]
fn exact_keys_do_not_pick_up_tests_for_a_different_homonym() {
    let (_dir, mut reader) = index(&[
        ("a.rs", "fn encode() {}"),
        (
            "b.rs",
            "fn encode() {} #[test] fn encode_empty() { encode(); }",
        ),
    ]);
    let result = ask(
        &mut reader,
        json!({"op":"context","task":"bug","query":"a.rs#encode","tokens":1200}),
    );
    assert!(!result.to_string().contains("b.rs"), "{result}");
}

#[test]
fn late_error_literal_is_in_the_budgeted_excerpt() {
    let src = format!(
        "function process() {{\n{}  throw new Error('quota exhausted for tenant');\n}}",
        "  // λ validation step\n".repeat(40)
    );
    let (dir, mut reader) = index(&[("service.ts", &src)]);
    let request =
        json!({"op":"context","query":"quota exhausted for tenant","task":"bug","tokens":512});
    let answer = ask(&mut reader, request.clone());
    let source = &answer["evidence"][0]["source"];
    assert!(
        source["text"]
            .as_str()
            .unwrap()
            .contains("quota exhausted for tenant"),
        "{answer}"
    );
    assert!(source["line"].as_u64().unwrap() <= 42 && source["end_line"].as_u64().unwrap() >= 42);
    assert!(
        tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&answer.to_string())
            .len()
            <= 512
    );
    fs::write(dir.path().join("service.ts"), "function process() {}").unwrap();
    let stale = ask(&mut reader, request);
    assert_eq!(stale["status"], "partial");
    assert!(stale["evidence"][0].get("source").is_none());
}
