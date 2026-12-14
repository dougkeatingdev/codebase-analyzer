use codebase_graph::{Reader, Workspace};
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

fn query(r: &mut Reader, v: Value) -> Value {
    r.query(&serde_json::from_value(v).unwrap(), None).unwrap()
}

#[test]
fn discover_clients_and_keep_contracts_distinct_from_calls() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("client.ts"),
        r#"import ax from 'axios';
const api=ax.create({baseURL:'https://API.example.test:8443/v1/'});
export function submit(id, url) {
    fetch('/orders?token=SECRET', {method:'POST'});
    api.post('/orders', id);
    window.fetch('https://user:SECRET@EXAMPLE.test:8443/account?token=SECRET#SECRET');
    globalThis.fetch(url);
    fetch("data:text/plain,SECRET");
    fetch('/orders', opts);
    fetch('/health');
}
function local(fetch, api) { fetch('/ignored'); api.get('/ignored'); }
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("routes.py"),
        r#"from fastapi import FastAPI as App
from flask import Blueprint
from requests import get as load
app = App()
bp = Blueprint("foo", __name__)
@app.post("/orders")
async def place():
    load("https://remote.test/orders")
@bp.route("/health", methods=["GET","HEAD"])
def status(): pass
@cache.get("/ignored")
def unrelated(): pass
"#,
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    let report = query(&mut r, json!({"op":"analyze","method":"external"}));
    assert_eq!(report["total"], 7, "{report}");
    assert_eq!(report["clients"], json!({"fetch":5,"axios":1,"requests":1}));
    assert_eq!(report["resolutions"], json!({"literal":6,"dynamic":1}));
    assert_eq!(
        report["calls"][1]["target"],
        "https://api.example.test:8443/v1/orders"
    );
    assert_eq!(
        report["calls"][2]["target"],
        "https://example.test:8443/account"
    );
    assert_eq!(report["calls"][3]["target"], Value::Null);
    assert_eq!(report["calls"][4]["method"], Value::Null);
    assert_eq!(report["hosts"]["remote.test"], 1);
    assert!(!report.to_string().contains("SECRET"));
    assert!(!report.to_string().contains("ignored"));
    let contracts = query(&mut r, json!({"op":"analyze","method":"contracts"}));
    assert!(!contracts.to_string().contains("SECRET"));
    assert!(!contracts.to_string().contains("ignored"));
    let groups = contracts["contracts"].as_array().unwrap();
    for (key, n) in [
        ("POST /orders", 2),
        ("GET /health", 2),
        ("HEAD /health", 1),
        ("POST https://api.example.test:8443/v1/orders", 1),
    ] {
        let group = groups
            .iter()
            .find(|g| g["contract"] == key)
            .unwrap_or_else(|| panic!("{key} {contracts}"));
        assert_eq!(group["total"], n, "{group}");
    }
    let handler = query(
        &mut r,
        json!({"op":"analyze","method":"contracts","symbol":"place"}),
    );
    assert_eq!(handler["total"], 2, "{handler}");
    assert_eq!(
        query(&mut r, json!({"op":"trace","from":"submit","to":"place"}))["status"],
        "no_match"
    );
}

#[test]
fn python_wrappers_keep_shortest_witness_and_dynamic_targets() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("api.py"),"from net import send as dispatch\ndef run(item):\n    indirect(item)\n    dispatch(item)\ndef indirect(item):\n    run(item)\n    dispatch(item)\n").unwrap();
    fs::write(
        dir.path().join("net.py"),
        r#"from httpx import AsyncClient
import aiohttp, requests
from urllib.request import urlopen
async def send(item):
    async with AsyncClient(base_url="https://api.test/v2") as api:
        await api.get(f"/items/{item.secret}?token={item.token}")
    async with aiohttp.ClientSession('https://api.test/v3/') as session:
        await session.post('/checkout')
        await session.delete('old')
    requests.request(verb,item.url)
    urlopen("https://api.test/jobs", data=b"hello")
    requests.get(f"https://{item.host}/users")
    with AsyncClient(base_url=CONFIG) as custom:
        custom.get('/no_invented_match')
def unrelated(): requests.get('https://other.test/')
"#,
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    let report = query(
        &mut r,
        json!({"op":"analyze","method":"external","symbol":"run"}),
    );
    assert_eq!(report["total"], 7, "{report}");
    assert_eq!(report["hosts"], json!({"api.test":4}));
    assert_eq!(
        report["resolutions"],
        json!({"literal":3,"dynamic":2,"template":2})
    );
    let rows = report["calls"].as_array().unwrap();
    for row in rows {
        assert_eq!(row["via"].as_array().unwrap().len(), 1);
        assert_eq!(row["via"][0]["from"], "api.py#run");
        assert_eq!(row["via"][0]["site"]["line"], 4);
        assert_eq!(row["owner"], "net.py#send");
        assert_eq!(row["via"][0]["to"], row["owner"]);
    }
    assert_eq!(rows[0]["target"], "https://api.test/v2/items/{}");
    assert_eq!(rows[1]["target"], "https://api.test/checkout");
    assert_eq!(rows[2]["target"], "https://api.test/v3/old");
    assert!(rows[3]["method"].is_null());
    assert_eq!(rows[4]["method"], "POST");
    assert!(rows[5]["host"].is_null());
    assert!(rows[6]["target"].is_null());
    assert!(!report.to_string().contains("secret"));
    let limited = query(
        &mut r,
        json!({"op":"analyze","method":"external","symbol":"send","limit":1}),
    );
    assert_eq!(limited["calls"].as_array().unwrap().len(), 1);
    assert_eq!(limited["total"], 7);
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["traversal_truncated"], false);
    assert_eq!(limited["calls"][0]["via"], json!([]));
    let contracts = query(
        &mut r,
        json!({"op":"analyze","method":"contracts","symbol":"send"}),
    );
    assert_eq!(contracts["total"], 3, "{contracts}");
    fs::write(dir.path().join("net.py"), "def send(item): pass\n").unwrap();
    ws.build().unwrap();
    assert_eq!(
        query(
            &mut r,
            json!({"op":"analyze","method":"external","symbol":"run"})
        )["total"],
        0
    );
}

#[test]
fn local_python_package_takes_precedence_over_library_heuristic() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("requests.py"), "def get(key): return key\n").unwrap();
    fs::write(
        dir.path().join("entry.py"),
        "import requests as r\ndef lookup(): return r.get('/local')\n",
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    assert_eq!(
        query(&mut r, json!({"op":"analyze","method":"external"}))["total"],
        0
    );
    assert_eq!(
        query(
            &mut r,
            json!({"op":"trace","from":"lookup","to":"requests.py#get"})
        )["hops"],
        1
    );
}

#[test]
fn mixed_language_example_in_a_nested_project() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("app");
    fs::create_dir(&root).unwrap();
    for name in ["service.py", "carrier.py", "frontend.ts", "audit.rs"] {
        fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("examples/integrations")
                .join(name),
            root.join(name),
        )
        .unwrap();
    }
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    let report = query(&mut r, json!({"op":"analyze","method":"external"}));
    assert_eq!(report["total"], 5, "{report}");
    assert_eq!(
        report["resolutions"],
        json!({"literal":3,"template":1,"dynamic":1})
    );
    assert_eq!(report["host_count"], 3);
    let carrier = query(
        &mut r,
        json!({"op":"analyze","method":"external","symbol":"create_shipment"}),
    );
    assert_eq!(
        carrier["calls"][0]["target"], "https://carrier.example.test/api/pickups/{}",
        "{carrier}"
    );
    assert_eq!(
        carrier["calls"][0]["via"][0]["to"],
        "app/carrier.py#reserve"
    );
    let routes = query(
        &mut r,
        json!({"op":"analyze","method":"contracts","symbol":"create_shipment"}),
    );
    assert_eq!(routes["contracts"][0]["total"], 2, "{routes}");
    assert_eq!(routes["contracts"][0]["contract"], "POST /shipments");
}

#[test]
fn deeper_wrappers_report_partial_reachability() {
    let dir = tempdir().unwrap();
    let mut source = String::new();
    for i in 0..7 {
        source.push_str(&format!("function step{i}() {{ step{}(); }}\n", i + 1));
    }
    source.push_str("function step7(){fetch('/bottom')}");
    fs::write(dir.path().join("chain.js"), source).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    let beyond = query(
        &mut r,
        json!({"op":"analyze","method":"external","symbol":"step0"}),
    );
    assert_eq!(beyond["total"], 0);
    assert_eq!(beyond["traversal_truncated"], true);
    let within = query(
        &mut r,
        json!({"op":"analyze","method":"external","symbol":"step1"}),
    );
    assert_eq!(within["calls"][0]["via"].as_array().unwrap().len(), 6);
    assert_eq!(within["truncated"], false);
}
