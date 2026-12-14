use codebase_graph::{Reader, Workspace};
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

fn query(r: &mut Reader, q: Value) -> Value {
    r.query(&serde_json::from_value(q).unwrap(), None).unwrap()
}

#[test]
fn workspace_types_shadow_sdk_imports_after_a_provider_is_added() {
    let dir = tempdir().unwrap();
    let write = |file: &str, src: &str| fs::write(dir.path().join(file), src).unwrap();
    write(
        "Worker.cs",
        r#"using System.Net.Http; namespace example;
        class Worker { void Run(HttpClient http, System.Net.Http.HttpClient second) {
            http.GetAsync("/local"); second.GetAsync("/remote");
        } }"#,
    );
    write(
        "Job.java",
        r#"package example; import org.springframework.web.client.*;
        class Job { void run(RestTemplate http) { http.getForObject("/local",String.class); } }"#,
    );
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    let all = json!({"op":"analyze","method":"external"});
    assert_eq!(query(&mut r, all.clone())["total"], 3);
    write(
        "Local.cs",
        "namespace example; public class HttpClient { public void GetAsync(string path){} }",
    );
    write(
        "Local.java",
        "package example; class RestTemplate { void getForObject(String url,Class ty){} }",
    );
    assert_eq!(ws.build().unwrap().reused, 2);
    let report = query(&mut r, all);
    assert_eq!(report["total"], 1, "{report}");
    assert_eq!(report["calls"][0]["target"], "/remote");
    let trace = query(
        &mut r,
        json!({"op":"trace","from":"Worker.Run","to":"HttpClient.GetAsync"}),
    );
    assert_eq!(trace["status"], "ok", "{trace}");
}

#[test]
fn managed_apps_index_callers_rules_and_slices() {
    let dir = tempdir().unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/enterprise");
    for file in [
        "Orders.cs",
        "OrdersTests.cs",
        "Orders.java",
        "OrdersTest.java",
        "codegraph.toml",
    ] {
        fs::copy(source.join(file), dir.path().join(file)).unwrap();
    }
    fs::write(dir.path().join("Skip.g.cs"), "partial class Generated {}").unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let build = ws.build().unwrap();
    assert_eq!(build.revision.files, 4);
    assert!(build.revision.pending.is_empty());
    let mut r = ws.reader().unwrap();
    let all = query(&mut r, json!({"op":"analyze","method":"external"}));
    assert_eq!(all["categories"], json!({"http":2,"queue":2}), "{all}");
    for (lang, service, caller, api, event) in [
        (
            "java",
            "Orders.java#Orders.refresh",
            "OrdersTest.java#OrdersTest.refreshesOrders",
            "inventory.example.test",
            "orders.ready",
        ),
        (
            "cs",
            "Orders.cs#Orders.Refresh",
            "OrdersTests.cs#OrdersTests.RefreshesOrders",
            "billing.example.test",
            "orders.billed",
        ),
    ] {
        let from_test = query(
            &mut r,
            json!({"op":"analyze","method":"external","symbol":caller}),
        );
        assert_eq!(from_test["total"], 2, "{from_test}");
        assert_eq!(from_test["calls"][0]["host"], api);
        assert_eq!(from_test["calls"][0]["via"][0]["to"], service);
        let reverse = query(&mut r, json!({"op":"impact","external":event}));
        assert_eq!(reverse["candidate_tests"][0]["key"], caller, "{reverse}");
        let path = format!("Orders.{lang}");
        let text = fs::read_to_string(dir.path().join(&path)).unwrap();
        let line = text
            .lines()
            .position(|s| s.contains("publisher.publish"))
            .unwrap()
            + 1;
        let slice = query(&mut r, json!({"op":"slice","path":path,"line":line}));
        assert_eq!(slice["statements"].as_array().unwrap().len(), 2, "{slice}");
        assert_eq!(slice["statements"][0]["line"], line - 1);
    }
}

#[test]
fn overloads_are_unresolved_and_namespace_ambiguity_never_crosses_languages() {
    let dir = tempdir().unwrap();
    let write = |file: &str, src: &str| fs::write(dir.path().join(file), src).unwrap();
    write(
        "A.java",
        "package a; public class A { public void Run(){} public void Run(int value){} }",
    );
    write(
        "B.java",
        "package test; import a.A; class B { void start(A a){ a.Run(); } }",
    );
    write(
        "A.cs",
        "namespace a; public class A { public void Run(){} }",
    );
    write(
        "Other.cs",
        "namespace other; public class A { public void Run(){} }",
    );
    write(
        "B.cs",
        "using Alias=a.A; namespace test; class B { void start(Alias a){ a.Run(); } }",
    );
    write(
        "Ambiguous.cs",
        "using a; using other; class Ambiguous { void start(A a){ a.Run(); } }",
    );
    let ws = Workspace::open(dir.path()).unwrap();
    let build = ws.build().unwrap();
    assert!(build.revision.pending.is_empty());
    let mut r = ws.reader().unwrap();
    for (from, to, expected) in [
        ("B.cs#B.start", "A.cs#A.Run", "ok"),
        ("B.java#B.start", "A.java#A.Run", "no_match"),
        ("B.java#B.start", "A.cs#A.Run", "no_match"),
        ("Ambiguous.cs#Ambiguous.start", "A.cs#A.Run", "no_match"),
    ] {
        let trace = query(&mut r, json!({"op":"trace","from":from,"to":to}));
        assert_eq!(trace["status"], expected, "{from} -> {to}\n{trace}");
    }
}
