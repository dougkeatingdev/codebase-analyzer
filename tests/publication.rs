use codebase_graph::{Request, Workspace};
use std::{
    collections::BTreeMap,
    fs,
    sync::{Arc, Barrier},
    thread,
};

#[test]
fn readers_never_mix_staged_bytes_with_published_edges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.ts");
    fs::write(&path, "function before(){} function run(){before()}").unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let start = Arc::new(Barrier::new(3));
    let spawn = || {
        let mut reader = ws.reader().unwrap();
        let start = start.clone();
        thread::spawn(move || {
            let req = Request::Context {
                query: "run".into(),
                tokens: 1500,
                task: "feature".into(),
            };
            // Initialize the shared tokenizer before racing the writer.
            reader.query(&req, None).unwrap();
            start.wait();
            for _ in 0..20 {
                let answer = reader.query(&req, None).unwrap();
                let generation = answer["view"]
                    .as_str()
                    .unwrap()
                    .split('.')
                    .nth(1)
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                let expected = if generation % 2 == 0 {
                    "after"
                } else {
                    "before"
                };
                let first = &answer["evidence"][0];
                assert!(
                    first["source"]["text"].as_str().unwrap().contains(expected),
                    "{answer}"
                );
                let key = format!("app.ts#{expected}");
                assert!(
                    answer["evidence"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|item| item["via"]["to"] == key),
                    "{answer}"
                );
            }
        })
    };
    let readers = [spawn(), spawn()];
    start.wait();
    for i in 0..6 {
        let name = if i % 2 == 0 { "after" } else { "before" };
        let buffer = format!("function {name}(){{}} function run(){{{name}()}}");
        let built = ws
            .publish(&BTreeMap::from([("app.ts".into(), buffer)]))
            .unwrap();
        assert_eq!(built.revision.generation, i + 2);
    }
    for job in readers {
        job.join().unwrap()
    }
}
