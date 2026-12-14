use codebase_graph::{Workspace, analytics, evidence::Run, slice};
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

#[test]
fn coverage_is_checked_atomic_and_distinct_from_static_suggestions() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("unit.ts");
    fs::write(
        &source,
        "function compute() { return 1; }\ntest('indirect', () => {});",
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let initial = ws.build().unwrap().revision;
    let mut run: Run = serde_json::from_value(
        json!({"run_id":"abc","environment":"ci","fingerprint":initial.fingerprint,
        "coverage":[{"test":"unit.ts#indirect","target":"unit.ts#compute","line":1,"end_line":1}]}),
    )
    .unwrap();
    let mut reader = ws.reader().unwrap();
    let req = serde_json::from_value(json!({"op":"impact","symbol":"compute"})).unwrap();
    ws.publish_with_run(&Default::default(), Some(&run))
        .unwrap();
    let impact = reader.query(&req, None).unwrap();
    assert_eq!(impact["candidate_tests"], json!([]));
    assert_eq!(impact["observations"][0]["run_id"], "abc");
    assert_eq!(impact["observations"][0]["kind"], "COVERS");
    run.coverage[0].end_line = 10;
    assert!(
        ws.publish_with_run(&Default::default(), Some(&run))
            .is_err()
    );
    assert_eq!(reader.query(&req, None).unwrap()["view"], impact["view"]);
    run.coverage[0].end_line = 1;
    fs::write(
        &source,
        "function compute() { return 2; }\ntest('indirect', () => {});",
    )
    .unwrap();
    assert!(
        ws.publish_with_run(&Default::default(), Some(&run))
            .is_err()
    );
    ws.build().unwrap();
    assert_eq!(reader.query(&req, None).unwrap()["observations"], json!([]));
}

#[test]
fn contract_matches_do_not_invent_calls() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("routes.ts"),
        "import {handler} from './service'; router.post('/v2/order', handler);",
    )
    .unwrap();
    fs::write(
        dir.path().join("service.ts"),
        "export function handler() { bus.emit('order.v2'); }",
    )
    .unwrap();
    fs::write(dir.path().join("client.ts"),"function send(){fetch('/v2/order',{method:'POST'});} function notify(){} bus.on('order.v2',notify);").unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    assert_eq!(ws.build().unwrap().revision.endpoints, 4);
    let mut reader = ws.reader().unwrap();
    let mut q = |v: Value| {
        reader
            .query(&serde_json::from_value(v).unwrap(), None)
            .unwrap()
    };
    let report = q(json!({"op":"analyze","method":"contracts","symbol":"handler"}));
    assert_eq!(report["total"], 2, "{report}");
    for c in report["contracts"].as_array().unwrap() {
        assert_eq!(c["total"], 2)
    }
    assert_eq!(
        q(json!({"op":"trace","from":"send","to":"handler"}))["status"],
        "no_match"
    );
}

#[test]
fn bottlenecks_min_cut_prediction_and_dominators() {
    let keys: Vec<_> = ["a", "b", "c", "d", "e", "f"]
        .into_iter()
        .map(String::from)
        .collect();
    let edges = [(0, 1), (1, 2), (1, 3), (2, 4), (3, 4), (4, 5)];
    let analyze = |method| analytics::analyze(method, &keys, &edges, Some(0), 20).unwrap();
    let d = analyze("dominators");
    assert_eq!(
        d["dominators"][5]["dominators"],
        json!(["f", "e", "b", "a"])
    );
    let c = analyze("centrality");
    assert!(matches!(
        c["betweenness"][0]["node"].as_str(),
        Some("b" | "e")
    ));
    let mass: f64 = c["pagerank"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["score"].as_f64().unwrap())
        .sum();
    assert!((mass - 1.).abs() < 1e-9);
    assert_eq!(analyze("min_cut")["weight"], 1);
    assert_eq!(analyze("links")["predictions"][0]["node"], "c");
}

#[test]
fn rust_aliases_traits_and_slices() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("lib.rs"),"mod engine;\nuse crate::engine::run as go;\n#[test]\nfn works(){ go(); }\ntrait Price { fn cost(&self); }\nstruct Cart;\nimpl Price for Cart { fn cost(&self){} }").unwrap();
    fs::write(dir.path().join("engine.rs"), "pub fn run(){}").unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    let mut q = |v: Value| r.query(&serde_json::from_value(v).unwrap(), None).unwrap();
    assert_eq!(
        q(json!({"op":"impact","symbol":"run"}))["candidate_tests"][0]["from"],
        "lib.rs#works"
    );
    let tr = q(json!({"op":"trace","from":"Cart","to":"Price","relations":"IMPLEMENTS"}));
    assert_eq!(tr["hops"], 1, "{tr}");
    let src = "fn run() -> i32 {\n let a = 1;\n let b = a * 2;\n let unrelated = 7;\n b + 1\n}";
    for (start, dir) in [(2, "forward"), (5, "backward")] {
        let got = slice::slice("lib.rs", src, start, dir).unwrap();
        assert_eq!(got["statements"].as_array().unwrap().len(), 3, "{got}");
        assert!(!got.to_string().contains("unrelated"));
    }
}
