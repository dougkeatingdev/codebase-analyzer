use codebase_graph::{Reader, Workspace};
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

fn query(r: &mut Reader, args: Value) -> Value {
    r.query(&serde_json::from_value(args).unwrap(), None)
        .unwrap()
}
fn inventory(r: &mut Reader) -> Value {
    query(r, json!({"op":"analyze","method":"external"}))
}
fn diff(r: &mut Reader) -> Value {
    query(r, json!({"op":"impact","diff":true}))["external"].take()
}

#[test]
fn cyclic_and_ambiguous_sources_are_not_used_as_facts() {
    let dir = tempdir().unwrap();
    let write = |file: &str, src: &str| fs::write(dir.path().join(file), src).unwrap();
    write(
        "a.ts",
        "import { work } from './b'; export const URL='https://a.test/jobs'; work();",
    );
    write(
        "b.ts",
        "import { URL } from './a'; export function work(){ fetch(URL); }",
    );
    write("cfg.py", "URL='https://other.test/'\n");
    write(
        "worker.py",
        "import requests\nfrom cfg import URL\nfrom unknown import URL\ndef run(): requests.get(URL)\n",
    );
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let report = inventory(&mut ws.reader().unwrap());
    assert_eq!(report["total"], 2, "{report}");
    assert_eq!(report["resolutions"]["dynamic"], 2, "{report}");
}

#[test]
fn sql_verbs_never_come_from_bound_values_or_other_databases() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("store.rs"),
        r#"fn run() {
        sqlx::query("DELETE FROM private").bind("SELECT").execute(pool);
        rusqlite::Connection::open("UPDATE");
    }"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("cache.py"),
        "import redis\ncache=redis.Redis()\ncache.get('SELECT')\n",
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let report = inventory(&mut ws.reader().unwrap());
    assert_eq!(report["total"], 3, "{report}");
    let verbs: Vec<_> = report["calls"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["sql_verb"].as_str())
        .collect();
    assert_eq!(verbs, ["DELETE"]);
    assert!(!report.to_string().contains("private"));
}

#[test]
fn link_config_barrel_client_and_rebind_unedited_consumer() {
    let dir = tempdir().unwrap();
    let write = |file: &str, src: &str| fs::write(dir.path().join(file), src).unwrap();
    write(
        "settings.ts",
        "export const env = { url: 'https://api.one.test/v1' };",
    );
    write("barrel.ts", "export {env as config} from './settings';");
    write(
        "clients.ts",
        r#"import {config} from './barrel';
import axios from 'axios';
export function make(){ return axios.create({baseURL: config.url}) }"#,
    );
    write(
        "caller.ts",
        "import { make as api } from './clients'; export function load(){ api().get('/users?token=PRIVATE'); }",
    );
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut reader = ws.reader().unwrap();
    let first = inventory(&mut reader);
    assert_eq!(
        first["calls"][0]["target"], "https://api.one.test/v1/users",
        "{first}"
    );
    assert_eq!(
        first["calls"][0]["provenance"],
        json!([
            "settings.ts#env.url",
            "barrel.ts#config.url",
            "clients.ts#make"
        ])
    );
    write(
        "settings.ts",
        "export const env = { url: 'https://api.two.test/v2' };",
    );
    let build = ws.build().unwrap();
    assert_eq!(build.reused, 3);
    let changes = diff(&mut reader);
    assert_eq!(changes["changed"], 1, "{changes}");
    assert_eq!(
        changes["changes"][0]["after"]["target"],
        "https://api.two.test/v2/users"
    );
    assert!(!changes.to_string().contains("PRIVATE"));
    fs::remove_file(dir.path().join("clients.ts")).unwrap();
    ws.build().unwrap();
    assert_eq!(inventory(&mut reader)["total"], 0);
    assert_eq!(diff(&mut reader)["removed"], 1);
}

#[test]
fn python_and_rust_imports_and_reverse_witnesses() {
    let dir = tempdir().unwrap();
    let write = |file: &str, src: &str| fs::write(dir.path().join(file), src).unwrap();
    write("config.py", "URL = 'https://ONE.test/api'\n");
    write(
        "worker.py",
        r#"import config as cfg
import requests
def send():
    requests.post(cfg.URL + '/jobs')
def wrapper():
    send()
def shadow(cfg):
    requests.get(cfg.URL)
"#,
    );
    write(
        "test_jobs.py",
        "from worker import wrapper\ndef test_send(): wrapper()\n",
    );
    write(
        "config.rs",
        r#"pub const URL:&str="https://user:PRIVATE@two.test/submit?token=PRIVATE";
pub fn create()->reqwest::Client { reqwest::Client::new() }"#,
    );
    write(
        "lib.rs",
        r#"mod config;
use crate::config as cfg;
use crate::config::create as make;
fn send(){make().post(cfg::URL);}"#,
    );
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut reader = ws.reader().unwrap();
    let report = inventory(&mut reader);
    assert_eq!(report["total"], 3, "{report}");
    assert_eq!(
        report["calls"][0]["target"], "https://two.test/submit",
        "{report}"
    );
    assert_eq!(report["calls"][1]["target"], "https://one.test/api/jobs");
    assert_eq!(report["calls"][2]["resolution"], "dynamic");
    assert!(!report.to_string().contains("PRIVATE"));
    let reverse = query(&mut reader, json!({"op":"impact","external":"ONE.TEST"}));
    assert_eq!(
        reverse["candidate_tests"][0]["key"], "test_jobs.py#test_send",
        "{reverse}"
    );
    assert_eq!(reverse["entry_points"][0]["via"][1]["to"], "worker.py#send");
    assert_eq!(reverse["candidate_tests"][0]["distance"], 2);
    let unknown = query(&mut reader, json!({"op":"impact","external":"one.te"}));
    assert_eq!(unknown["status"], "no_match");
}

#[test]
fn inventory_filters_grouping_pagination_and_sql_change() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::create_dir(dir.path().join("src2")).unwrap();
    fs::write(
        dir.path().join("src2/a.js"),
        "fetch('https://api.test/other')",
    )
    .unwrap();
    let file = dir.path().join("src/app.ts");
    let src = r#"import { Pool } from 'pg';
const db=new Pool();
function action(){
    fetch('https://api.test/one');
    fetch('https://api.test/two');
    fetch('https://b.test/path');
    db.query("SELECT PRIVATE FROM secret");
}"#;
    fs::write(&file, src).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    let mut q = json!({"op":"analyze","method":"external","directory":"src/","category":"http","client":"fetch","operation":"get","host":"API.TEST","limit":1});
    let a = query(&mut r, q.clone());
    assert_eq!(a["total"], 2, "{a}");
    assert_eq!(a["next_offset"], 1);
    q["offset"] = a["next_offset"].clone();
    let b = r
        .query(&serde_json::from_value(q).unwrap(), a["view"].as_str())
        .unwrap();
    assert_eq!(b["calls"][0]["target"], "https://api.test/two");
    assert!(b["next_offset"].is_null());
    let grouped = query(
        &mut r,
        json!({"op":"analyze","method":"external","group_by":"system","limit":1}),
    );
    assert_eq!(grouped["groups"][0]["key"], "api.test");
    assert_eq!(grouped["groups"][0]["total"], 3);
    assert_eq!(grouped["group_count"], 3);
    assert_eq!(grouped["next_offset"], 1);
    assert_eq!(
        query(
            &mut r,
            json!({"op":"analyze","method":"external","target":"https://api.test/one"})
        )["total"],
        1
    );
    let sql = query(
        &mut r,
        json!({"op":"analyze","method":"external","operation":"select"}),
    );
    assert_eq!(sql["total"], 1, "{sql}");
    fs::write(
        &file,
        format!(
            "\n{}",
            src.replace("SELECT PRIVATE FROM secret", "UPDATE secret SET id=42")
        ),
    )
    .unwrap();
    ws.build().unwrap();
    let change = diff(&mut r);
    assert_eq!(change["change_count"], 1, "{change}");
    assert_eq!(change["changes"][0]["before"]["sql_verb"], "SELECT");
    assert_eq!(change["changes"][0]["after"]["sql_verb"], "UPDATE");
    assert!(!change.to_string().contains("PRIVATE"));
    assert!(!change.to_string().contains("secret"));
}

#[test]
fn repository_rules_are_tracked_and_invalid_edits_cannot_publish() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("codegraph.toml");
    let rules = r#"[[external_clients]]
module="internal.messaging"
class="EventPublisher"
method="publish"
category="queue"
client="internal-bus"
target_argument=0
"#;
    fs::write(
        dir.path().join("worker.py"),
        r#"from internal.messaging import EventPublisher as Bus
def send(bus: Bus):
    bus.publish('orders.created', 'PRIVATE')
def other(bus):
    bus.publish('ignored', 'PRIVATE')
"#,
    )
    .unwrap();
    fs::write(dir.path().join("worker.ts"),"import { EventPublisher as E } from 'internal.messaging'; const bus = new E(); bus.publish('jobs','PRIVATE');").unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    assert_eq!(inventory(&mut r)["total"], 0);
    fs::write(&path, rules).unwrap();
    let build = ws.build().unwrap();
    let report = inventory(&mut r);
    assert_eq!(report["total"], 2, "{report}");
    assert_eq!(report["clients"]["internal-bus"], 2);
    assert_eq!(report["calls"][0]["target"], "orders.created");
    assert!(!report.to_string().contains("PRIVATE"));
    assert_eq!(diff(&mut r)["added"], 2);
    fs::write(&path, format!("{rules}{rules}")).unwrap();
    assert!(ws.build().is_err());
    assert_eq!(inventory(&mut r)["view"], build.revision.view);
    fs::write(&path, "").unwrap();
    ws.build().unwrap();
    assert_eq!(diff(&mut r)["removed"], 2);
}
