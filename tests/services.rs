use codebase_graph::{Reader, Request, Workspace};
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

fn query(reader: &mut Reader, args: Value) -> Value {
    reader
        .query(&serde_json::from_value(args).unwrap(), None)
        .unwrap()
}
fn report(reader: &mut Reader) -> Value {
    query(
        reader,
        json!({"op":"analyze","method":"external","limit":100}),
    )
}
fn sites(value: &Value) -> Vec<(&str, &str, Option<&str>)> {
    value["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["client"].as_str().unwrap(),
                s["operation"].as_str().unwrap(),
                s["target"].as_str(),
            )
        })
        .collect()
}

#[test]
fn mixed_services_follow_wrappers_filter_before_limit_and_update() {
    let dir = tempdir().unwrap();
    for name in ["orders.py", "notify.ts", "archive.rs"] {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/services")
            .join(name);
        fs::copy(src, dir.path().join(name)).unwrap();
    }
    let ws = Workspace::open(dir.path()).unwrap();
    let first = ws.build().unwrap();
    assert!(first.revision.pending.is_empty());
    let mut r = ws.reader().unwrap();
    let inventory = report(&mut r);
    assert_eq!(inventory["total"], 9, "{inventory}");
    assert_eq!(
        inventory["categories"],
        json!({"http":3,"database":2,"queue":2,"cloud":2})
    );
    assert_eq!(
        inventory["resolutions"],
        json!({"literal":6,"template":1,"omitted":2})
    );
    assert_eq!(inventory["host_count"], 3);
    assert!(!inventory.to_string().contains("123456789012"));
    let service = query(
        &mut r,
        json!({"op":"analyze","method":"external","symbol":"process"}),
    );
    assert_eq!(service["total"], 4, "{service}");
    for row in service["calls"].as_array().unwrap() {
        assert_eq!(row["via"][0]["from"], "orders.py#process");
        assert_eq!(row["via"][0]["to"], row["owner"]);
    }
    let queues = query(
        &mut r,
        json!({"op":"analyze","method":"external","category":"queue","limit":1}),
    );
    assert_eq!(queues["total"], 2);
    assert_eq!(queues["categories"], json!({"queue":2}));
    assert_eq!(queues["calls"].as_array().unwrap().len(), 1);
    assert_eq!(queues["calls"][0]["target"], "notifications");
    assert_eq!(queues["truncated"], true);
    let http = query(
        &mut r,
        json!({"op":"analyze","method":"external","category":"http","symbol":"process"}),
    );
    assert_eq!(http["protocol"], "http");
    assert_eq!(
        http["calls"][0]["target"],
        "https://billing.example.test/v1/capture/{}"
    );
    let contracts = query(&mut r, json!({"op":"analyze","method":"contracts"}));
    assert_eq!(contracts["total"], 2, "{contracts}");
    let invalid: Request =
        serde_json::from_value(json!({"op":"analyze","method":"gaps","category":"http"})).unwrap();
    assert!(r.query(&invalid, None).is_err());
    assert!(
        serde_json::from_value::<Request>(
            json!({"op":"analyze","method":"external","category":"anything"})
        )
        .is_err()
    );

    fs::write(dir.path().join("orders.py"), "def process(): pass\n").unwrap();
    let second = ws.build().unwrap();
    assert_eq!(second.reused, 2);
    assert_eq!(report(&mut r)["total"], 5);
    assert_eq!(
        query(
            &mut r,
            json!({"op":"analyze","method":"external","symbol":"process"})
        )["total"],
        0
    );
}

#[test]
fn javascript_requires_matching_clients_commands_and_methods() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("services.ts"),
        r#"
import { S3Client as Store, PutObjectCommand as Upload } from '@aws-sdk/client-s3';
import { SendMessageCommand } from '@aws-sdk/client-sqs';
import * as db from '@aws-sdk/client-dynamodb';
import {Kafka} from 'kafkajs';
const amqp=require("amqplib");
const {Pool: PG} = require('pg');
const mysql = require("mysql2/promise");
const pool = new PG({connectionString:"SECRET"});
const storage = new Store({});
const archive = new Upload({Bucket: "files",Key:"SECRET",Body:"SECRET"});
const topic = 'bookings';
async function save() {
    const sql = await mysql.createConnection("SECRET");
    await sql.execute("SECRET");
    const conn = await pool.connect();
    conn.query("SECRET");
    await storage.send(archive);
    storage.send(new Upload({Bucket:config.bucket,Key:"SECRET"}));
    const table = new db.DynamoDBClient({});
    table.send(new db.PutItemCommand({TableName:"bookings-db",Item:"SECRET"}));
    const kafka = new Kafka({});
    const producer = kafka.producer();
    producer.send({topic, messages:[{value:"SECRET"}]});
    const consumer = kafka.consumer({});
    consumer.subscribe({topic:"audit"});
    const channel = await (await amqp.connect("SECRET")).createChannel();
    channel.publish("SECRET", "routing", "SECRET");
    channel.sendToQueue("queue", "SECRET");
    storage.send(new SendMessageCommand({QueueUrl:"https://x.test/123/fake"}));
    storage.send(unknown);
    mock.send(archive);
    mock.execute("SECRET");
}
function local(pool:any,storage:any){pool.query("SECRET");storage.send(archive);}
let client=new PG(); client=other; client.query("SECRET");
"#,
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    assert!(ws.build().unwrap().revision.pending.is_empty());
    let mut r = ws.reader().unwrap();
    let found = report(&mut r);
    assert_eq!(
        sites(&found),
        [
            ("mysql2/promise", "execute", None),
            ("pg", "query", None),
            ("@aws-sdk/client-s3", "PutObject", Some("files")),
            ("@aws-sdk/client-s3", "PutObject", None),
            ("@aws-sdk/client-dynamodb", "PutItem", Some("bookings-db")),
            ("kafkajs", "send", Some("bookings")),
            ("kafkajs", "subscribe", Some("audit")),
            ("amqplib", "publish", Some("routing")),
            ("amqplib", "sendToQueue", Some("queue")),
        ],
        "{found}"
    );
    assert!(!found.to_string().contains("SECRET"));
    assert_eq!(
        query(&mut r, json!({"op":"analyze","method":"contracts"}))["total"],
        0
    );
}

#[test]
fn python_imports_fields_contexts_redaction_and_shadowing() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("worker.py"),r#"import boto3 as aws
import redis, sqlite3, pika, psycopg2
from sqlalchemy import create_engine
from kafka import KafkaProducer as Producer
from confluent_kafka import Producer as OtherProducer

TASK_TOPIC = "tasks.created"
class Worker:
    def __init__(self, producer: Producer):
        self.p = producer
        self.bucket = aws.Session().client('s3')
    def run(self):
        self.p.send(TASK_TOPIC, "SECRET")
        self.bucket.upload_file("SECRET", "archives", "SECRET")
        self.bucket.put_object(Bucket=unknown, Key="SECRET")
        self.bucket.put_object(Bucket="https://SECRET", Key="SECRET")
        self.bucket.send_message(QueueUrl="SECRET")
def process():
    sqs=aws.client(service_name="sqs")
    sqs.send_message(QueueUrl="https://user:SECRET@host/123456789012/created.fifo?token=SECRET",MessageBody="SECRET")
    sqs.receive_message(QueueUrl=url)
    aws.client("dynamodb").query(TableName="users",KeyConditionExpression="SECRET")
    with sqlite3.connect("SECRET") as db:
        db.execute("SECRET")
    conn=psycopg2.connect("SECRET")
    with conn.cursor() as cur:
        cur.execute("SECRET")
    with create_engine("SECRET").begin() as conn:
        conn.execute("SECRET")
    store=redis.Redis.from_url("SECRET")
    store.set("SECRET","SECRET")
    store.publish("channel","SECRET")
    ch=pika.BlockingConnection().channel()
    ch.basic_publish(exchange="SECRET",routing_key="routing",body="SECRET")
    OtherProducer({}).produce("notify","SECRET")
    store=cache
    store.get("ignored")
    cache.execute("ignored")
    aws.client(name).put_object(Bucket="ignored")
def shadow(aws, Producer):
    aws.client("s3").put_object(Bucket="ignored")
    Producer().send("ignored", "SECRET")
"#).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    assert!(ws.build().unwrap().revision.pending.is_empty());
    let mut r = ws.reader().unwrap();
    let found = report(&mut r);
    assert_eq!(
        sites(&found),
        [
            ("kafka", "send", Some("tasks.created")),
            ("boto3.s3", "upload_file", Some("archives")),
            ("boto3.s3", "put_object", None),
            ("boto3.s3", "put_object", None),
            ("boto3.sqs", "send_message", Some("created.fifo")),
            ("boto3.sqs", "receive_message", None),
            ("boto3.dynamodb", "query", Some("users")),
            ("sqlite3", "execute", None),
            ("psycopg2", "execute", None),
            ("sqlalchemy", "execute", None),
            ("redis", "set", None),
            ("redis", "publish", Some("channel")),
            ("pika", "basic_publish", Some("routing")),
            ("confluent_kafka", "produce", Some("notify"))
        ],
        "{found}"
    );
    assert!(!found.to_string().contains("SECRET"));
    assert!(!found.to_string().contains("123456789012"));
    fs::write(dir.path().join("boto3.py"), "def client(name): pass\n").unwrap();
    ws.build().unwrap();
    assert!(
        sites(&report(&mut r))
            .iter()
            .all(|row| !row.0.starts_with("boto3"))
    );
}
