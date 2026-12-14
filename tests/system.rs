use codebase_graph::{Reader, Workspace};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};
use tempfile::{TempDir, tempdir};

fn fixture() -> (TempDir, Workspace) {
    let dir = tempdir().unwrap();
    for entry in fs::read_dir("examples/orders").unwrap() {
        let entry = entry.unwrap();
        if entry.path().extension().is_some_and(|ext| ext == "ts") {
            fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
        }
    }
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}
fn query(reader: &mut Reader, args: Value) -> Value {
    reader
        .query(&serde_json::from_value(args).unwrap(), None)
        .unwrap()
}
const KEY: &str = "discount.ts#applyDiscount";

#[test]
fn discounts_distinguish_homonyms_and_witness_every_hop() {
    let (_dir, ws) = fixture();
    let first = ws.build().unwrap();
    assert_eq!(first.revision.symbols, 6);
    assert!(!ws.build().unwrap().published);
    let mut reader = ws.reader().unwrap();
    let ambiguous = query(&mut reader, json!({"op":"impact","symbol":"applyDiscount"}));
    assert_eq!(ambiguous["status"], "ambiguous");
    let impact = query(&mut reader, json!({"op":"impact","symbol":KEY}));
    assert_eq!(impact["callers"].as_array().unwrap().len(), 2);
    assert_eq!(impact["candidate_tests"].as_array().unwrap().len(), 2);
    assert!(!impact.to_string().contains("shipping"));
    let trace = query(
        &mut reader,
        json!({"op":"trace","from":"rounding","to":KEY}),
    );
    assert_eq!(trace["path"][0]["site"]["line"], 5);
    assert_eq!(trace["path"][1]["site"]["line"], 4);
    assert_eq!(trace["path"][1]["evidence"], "syntax");
    let short = query(
        &mut reader,
        json!({"op":"trace","from":"rounding","to":KEY,"hops":1}),
    );
    assert_eq!(short["status"], "no_match");
    let loc = query(
        &mut reader,
        json!({"op":"search","path":"orders.ts","line":4,"column":10}),
    );
    assert_eq!(loc["results"][0]["key"], KEY);
    let text = query(
        &mut reader,
        json!({"op":"search","query":"promotional discount"}),
    );
    assert_eq!(text["results"][0]["key"], KEY);
    let expanded = query(
        &mut reader,
        json!({"op":"expand","handle":impact["handles"]["source"]}),
    );
    assert!(
        expanded["excerpt"]["text"]
            .as_str()
            .unwrap()
            .contains("Math.round")
    );
    let tampered = format!("{}1", impact["handles"]["source"].as_str().unwrap());
    assert_eq!(
        query(&mut reader, json!({"op":"expand","handle":tampered}))["status"],
        "invalid_handle"
    );
}

#[test]
fn optional_checker_resolves_alias_utf8_and_interface_dispatch() {
    let compiler = Path::new("node_modules/typescript/lib/typescript.js");
    if !compiler.exists() {
        eprintln!("npm ci --ignore-scripts to enable compiler fixture");
        return;
    }
    let (dir, mut ws) = fixture();
    ws.compiler = Some(compiler.to_owned());
    fs::write(dir.path().join("ports.ts"),"// € 🍎\ninterface Port { send(): void; }\nclass Adapter implements Port { send() {} }\nfunction start(port: Port) { port.send(); }").unwrap();
    ws.build().unwrap();
    let mut reader = ws.reader().unwrap();
    let traced = query(
        &mut reader,
        json!({"op":"trace","from":"rounding","to":KEY}),
    );
    assert_eq!(traced["path"][1]["evidence"], "typescript", "{traced}");
    let ports = query(
        &mut reader,
        json!({"op":"trace","from":"start","to":"Port.send"}),
    );
    assert_eq!(ports["path"][0]["evidence"], "typescript", "{ports}");
    let wrong = query(
        &mut reader,
        json!({"op":"trace","from":"start","to":"Adapter.send"}),
    );
    assert_eq!(wrong["status"], "no_match");
    let adapter = query(
        &mut reader,
        json!({"op":"trace","from":"Adapter","to":"Port","relations":"IMPLEMENTS"}),
    );
    assert_eq!(adapter["hops"], 1, "{adapter}");
}

#[test]
fn drift_overlays_deletion_and_rebinding_are_generation_scoped() {
    let (dir, ws) = fixture();
    let first = ws.build().unwrap();
    let mut reader = ws.reader().unwrap();
    let request = json!({"op":"impact","symbol":KEY});
    let handle = query(&mut reader, request.clone())["handles"]["source"].clone();
    fs::write(
        dir.path().join("discount.ts"),
        "export function applyDiscount(a: number) { return 999; }",
    )
    .unwrap();
    let drift = query(&mut reader, json!({"op":"expand","handle":handle}));
    assert_eq!(drift["status"], "partial");
    assert!(!drift.to_string().contains("999"));
    let second = ws.build().unwrap();
    assert_eq!((second.parsed, second.reused), (1, 4));
    assert_eq!(
        query(&mut reader, json!({"op":"expand","handle":handle}))["status"],
        "stale_view"
    );
    let stale = reader
        .query(
            &serde_json::from_value(request.clone()).unwrap(),
            Some(&first.revision.view),
        )
        .unwrap();
    assert_eq!(stale["status"], "stale_view");
    let diff = query(&mut reader, json!({"op":"impact","diff":true}));
    assert!(
        diff["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["key"] == KEY && c["change"] == "signature")
    );
    let buffers = BTreeMap::from([(
        "index.ts".into(),
        "export {applyDiscount as discounted} from './shipping'".into(),
    )]);
    ws.publish(&buffers).unwrap();
    assert_eq!(query(&mut reader, request.clone())["callers"], json!([]));
    assert_eq!(
        query(
            &mut reader,
            json!({"op":"impact","symbol":"shipping.ts#applyDiscount"})
        )["callers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    fs::remove_file(dir.path().join("shipping.ts")).unwrap();
    ws.build().unwrap();
    let diff = query(&mut reader, json!({"op":"impact","diff":true}));
    assert!(
        diff["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["key"] == "shipping.ts#applyDiscount" && c["change"] == "removed")
    );
    assert_eq!(diff["before"]["callers"].as_array().unwrap().len(), 2);
    assert_eq!(
        query(&mut reader, request)["callers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn bounded_context_is_serialized_within_budget() {
    let (_dir, ws) = fixture();
    ws.build().unwrap();
    let mut reader = ws.reader().unwrap();
    for tokens in [256, 512, 1000, 2000] {
        let ctx = query(
            &mut reader,
            json!({"op":"context","query":KEY,"tokens":tokens,"task":"bug"}),
        );
        let count = tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&ctx.to_string())
            .len();
        assert!(count <= tokens, "{count} > {tokens}");
        if tokens >= 512 {
            assert_eq!(ctx["evidence"][0]["key"], KEY, "{ctx}")
        }
        if tokens >= 1000 {
            assert!(
                ctx["evidence"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["role"] == "candidate_test")
            )
        }
        assert!(!ctx.to_string().contains("shipping"));
    }
}

#[test]
fn repeated_calls_are_paged_and_diverse() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("shared.ts"), "export function shared(){}").unwrap();
    for i in 0..30 {
        fs::write(dir.path().join(format!("m{i}.ts")),format!("import {{ shared }} from './shared'; export function work{i}(){{ shared(); shared(); }}")).unwrap();
    }
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut reader = ws.reader().unwrap();
    let impact = query(&mut reader, json!({"op":"impact","symbol":"shared"}));
    assert_eq!(impact["truncated"], true);
    assert_eq!(impact["callers"].as_array().unwrap().len(), 24);
    let mut handle = impact["handles"]["incoming"].clone();
    let mut sites = std::collections::HashSet::new();
    while !handle.is_null() {
        let page = query(&mut reader, json!({"op":"expand","handle":handle}));
        for edge in page["sites"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "CALLS")
        {
            assert!(sites.insert((
                edge["path"].to_string(),
                edge["site"]["start"].as_u64().unwrap()
            )));
        }
        handle = page["next"].clone();
    }
    assert_eq!(sites.len(), 60);
}

#[test]
fn ignore_invalid_sources_and_recover_from_pending() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(".gitignore"), "private.ts\n").unwrap();
    fs::write(dir.path().join("private.ts"), "function secret(){}").unwrap();
    fs::write(
        dir.path().join("x.ts"),
        "export function inc() { return 1; }",
    )
    .unwrap();
    fs::write(
        dir.path().join("y.ts"),
        "import * as x from './x'; function go() { x.inc() }",
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    assert_eq!(ws.build().unwrap().revision.files, 2);
    let mut reader = ws.reader().unwrap();
    let req = json!({"op":"trace","from":"go","to":"inc"});
    assert_eq!(query(&mut reader, req.clone())["hops"], 1);
    fs::write(
        dir.path().join("y.ts"),
        "import * as x from './x'; function go() { x.inc(); let = ; }",
    )
    .unwrap();
    assert_eq!(ws.build().unwrap().revision.pending, ["y.ts"]);
    assert_ne!(query(&mut reader, req)["status"], "ok");
}
