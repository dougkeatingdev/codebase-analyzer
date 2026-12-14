use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

#[test]
fn stdio_handshake_schema_and_calls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("worker.py"),
        "import requests as req, boto3\nORIGIN = 'https://api.example.test'\ndef send():\n    req.post(ORIGIN + '/orders?key=private')\n    boto3.client('sqs').send_message(QueueUrl='https://sqs.example.test/123/jobs',MessageBody='private')\ndef place(): send()\n").unwrap();
    std::fs::write(
        dir.path().join("example.ts"),
        "function leaf() {} function parent() { leaf(); }",
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_codegraph"))
        .arg("--root")
        .arg(dir.path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |id: i64, method: &str, params: Value| -> Value {
        let mut req = json!({"jsonrpc":"2.0","method":method,"params":params});
        if id != 0 {
            req["id"] = json!(id)
        }
        writeln!(input, "{req}").unwrap();
        if id == 0 {
            return Value::Null;
        }
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id, "{response}");
        response
    };
    let init = rpc(
        1,
        "initialize",
        json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "codegraph", "{init}");
    rpc(0, "notifications/initialized", json!({}));
    let tools = rpc(2, "tools/list", json!({}));
    let list = tools["result"]["tools"].as_array().unwrap();
    assert_eq!(list.len(), 8);
    let analyze = list.iter().find(|t| t["name"] == "analyze").unwrap();
    assert!(
        analyze["inputSchema"]["properties"]["method"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("external"))
    );
    let calls = rpc(
        200,
        "tools/call",
        json!({"name":"analyze","arguments":{"method":"external","symbol":"worker.py#place"}}),
    );
    let site = &calls["result"]["structuredContent"]["calls"][0];
    assert_eq!(site["via"][0]["to"], "worker.py#send", "{calls}");
    assert_eq!(site["target"], "https://api.example.test/orders");
    assert!(!calls.to_string().contains("private"));
    assert_eq!(
        analyze["inputSchema"]["properties"]["category"]["enum"],
        json!(["http", "database", "queue", "cloud"])
    );
    let only_queue = rpc(
        201,
        "tools/call",
        json!({"name":"analyze","arguments":{"method":"external","category":"queue","symbol":"place","limit":1}}),
    );
    let report = &only_queue["result"]["structuredContent"];
    assert_eq!(report["total"], 1, "{only_queue}");
    assert_eq!(report["calls"][0]["operation"], "send_message");
    assert_eq!(report["calls"][0]["target"], "jobs");
    assert_eq!(report["calls"][0]["via"][0]["to"], "worker.py#send");
    assert!(!only_queue.to_string().contains("private"));
    let grouped = rpc(
        202,
        "tools/call",
        json!({"name":"analyze","arguments":{
        "method":"external","group_by":"host","host":"API.EXAMPLE.TEST","offset":0,
        "view":report["view"],"operation":"POST"}}),
    );
    let data = &grouped["result"]["structuredContent"];
    assert_eq!(data["groups"][0]["key"], "api.example.test", "{grouped}");
    assert_eq!(data["groups"][0]["total"], 1);
    let reverse = rpc(
        203,
        "tools/call",
        json!({"name":"impact","arguments":{"external":"jobs"}}),
    );
    assert_eq!(
        reverse["result"]["structuredContent"]["entry_points"][0]["key"], "worker.py#place",
        "{reverse}"
    );
    assert!(!reverse.to_string().contains("private"));
    assert!(
        list.iter()
            .all(|v| v["inputSchema"]["additionalProperties"] == false
                && v["annotations"]["readOnlyHint"] == true)
    );
    let call = rpc(
        3,
        "tools/call",
        json!({"name":"impact","arguments":{"symbol":"leaf"}}),
    );
    let data = &call["result"]["structuredContent"];
    assert_eq!(data["callers"][0]["from"], "example.ts#parent", "{call}");
    assert_eq!(
        serde_json::from_str::<Value>(call["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap(),
        *data
    );
    let bad = rpc(
        4,
        "tools/call",
        json!({"name":"search","arguments":{"root":".."}}),
    );
    assert!(
        bad["result"]["isError"] == true || bad["error"].is_object(),
        "{bad}"
    );
    let stale = rpc(
        5,
        "tools/call",
        json!({"name":"search","arguments":{"view":"unrelated"}}),
    );
    assert_eq!(stale["result"]["structuredContent"]["status"], "stale_view");
    let context = rpc(
        6,
        "tools/call",
        json!({"name":"context","arguments":{"query":"leaf","task":"bug","tokens":600,"view":data["view"]}}),
    );
    let result = &context["result"]["structuredContent"];
    assert_eq!(result["strategy"], "local");
    assert_eq!(result["evidence"][0]["key"], "example.ts#leaf", "{context}");
    assert_eq!(result["evidence"][1]["via"]["from"], "example.ts#parent");
    assert!(
        tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&result.to_string())
            .len()
            <= 600
    );
    std::fs::write(
        dir.path().join("example.ts"),
        "function leaf() {} function edited() { leaf(); }",
    )
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    for id in 7.. {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let reply = rpc(
            id,
            "tools/call",
            json!({"name":"impact","arguments":{"symbol":"leaf"}}),
        );
        let after = &reply["result"]["structuredContent"];
        if after["view"] != data["view"] {
            assert_eq!(after["callers"][0]["from"], "example.ts#edited", "{reply}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "watcher missed an edit"
        );
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}
