//! Library-specific Python operations on receivers resolved by the Python
//! visitor. SQL text, connection options and payloads never leave the AST.
use super::{Bindings, argument, literal, text, value_of};
use crate::external::{ServiceCall, aws_operation};
use crate::syntax::Category;
use tree_sitter::Node;

pub(super) fn supported(module: &str) -> bool {
    matches!(
        module,
        "psycopg"
            | "psycopg2"
            | "sqlite3"
            | "sqlalchemy"
            | "redis"
            | "kafka"
            | "confluent_kafka"
            | "pika"
            | "boto3"
    )
}

// Internal names preserve the root package so local-module shadow checks
// also apply to aliases, pooled connections and session-derived clients.
pub(super) fn instance(ctor: &str) -> Option<&'static str> {
    Some(match ctor {
        "psycopg.connect"
        | "psycopg.Connection"
        | "psycopg.Connection.connect"
        | "psycopg.AsyncConnection.connect"
        | "psycopg.AsyncConnection" => "psycopg.connection()",
        "psycopg2.connect" | "psycopg2.extensions.connection" => "psycopg2.connection()",
        "sqlite3.connect" | "sqlite3.Connection" => "sqlite3.connection()",
        "sqlite3.connection().cursor" | "sqlite3.Cursor" => "sqlite3.cursor()",
        "psycopg.connection().cursor" | "psycopg.Cursor" | "psycopg.AsyncCursor" => {
            "psycopg.cursor()"
        }
        "psycopg2.connection().cursor" | "psycopg2.extensions.cursor" => "psycopg2.cursor()",
        "sqlalchemy.create_engine"
        | "sqlalchemy.ext.asyncio.create_async_engine"
        | "sqlalchemy.engine.Engine" => "sqlalchemy.engine()",
        "sqlalchemy.engine().connect"
        | "sqlalchemy.engine().begin"
        | "sqlalchemy.engine.Connection"
        | "sqlalchemy.orm.Session"
        | "sqlalchemy.ext.asyncio.AsyncSession" => "sqlalchemy.connection()",
        "redis.Redis"
        | "redis.StrictRedis"
        | "redis.asyncio.Redis"
        | "redis.from_url"
        | "redis.Redis.from_url"
        | "redis.asyncio.from_url" => "redis()",
        "kafka.KafkaProducer" => "kafka.producer()",
        "confluent_kafka.Producer" => "confluent_kafka.producer()",
        "pika.BlockingConnection" => "pika.connection()",
        "pika.connection().channel" | "pika.channel.Channel" => "pika.channel()",
        "boto3.Session" | "boto3.session.Session" => "boto3.session()",
        _ => return None,
    })
}

pub(super) fn aws_client(ctor: &str, node: Node<'_>, source: &str) -> Option<&'static str> {
    if !matches!(ctor, "boto3.client" | "boto3.session().client") {
        return None;
    }
    let service = argument(node, source, Some(0), "service_name")?;
    match literal(service, source)?.as_str() {
        "s3" => Some("boto3.s3()"),
        "sqs" => Some("boto3.sqs()"),
        "dynamodb" => Some("boto3.dynamodb()"),
        _ => None,
    }
}

pub(super) fn detect(
    call: Node<'_>,
    source: &str,
    path: &str,
    names: &Bindings,
) -> Option<ServiceCall> {
    let (receiver, op) = path.rsplit_once('.')?;
    let arg = |pos, key| {
        let n = argument(call, source, pos, key)?;
        value_of(n, source, names, 0).or_else(|| names.get(text(n, source))?.resource.clone())
    };
    let (client, category, resource) = match (receiver, op) {
        (
            "sqlite3.connection()" | "sqlite3.cursor()",
            "execute" | "executemany" | "executescript",
        ) => ("sqlite3", Category::Database, None),
        ("psycopg.connection()" | "psycopg.cursor()", "execute" | "executemany" | "copy") => {
            ("psycopg", Category::Database, None)
        }
        ("psycopg2.cursor()", "execute" | "executemany" | "callproc" | "copy_expert") => {
            ("psycopg2", Category::Database, None)
        }
        (
            "sqlalchemy.connection()",
            "execute" | "exec_driver_sql" | "scalar" | "scalars" | "stream",
        ) => ("sqlalchemy", Category::Database, None),
        (
            "redis()",
            "get" | "set" | "delete" | "hget" | "hset" | "mget" | "mset" | "incr" | "exists"
            | "expire",
        ) => ("redis", Category::Database, None),
        ("redis()", "publish") => ("redis", Category::Queue, arg(Some(0), "channel")),
        ("kafka.producer()", "send") => ("kafka", Category::Queue, arg(Some(0), "topic")),
        ("confluent_kafka.producer()", "produce") => {
            ("confluent_kafka", Category::Queue, arg(Some(0), "topic"))
        }
        ("pika.channel()", "basic_publish") => {
            ("pika", Category::Queue, arg(Some(1), "routing_key"))
        }
        ("pika.channel()", "basic_consume" | "basic_get") => {
            ("pika", Category::Queue, arg(Some(0), "queue"))
        }
        ("boto3.s3()" | "boto3.sqs()" | "boto3.dynamodb()", _) => {
            let client = match receiver {
                "boto3.s3()" => "boto3.s3",
                "boto3.sqs()" => "boto3.sqs",
                _ => "boto3.dynamodb",
            };
            let (category, key) = aws_operation(client.strip_prefix("boto3.")?, op)?;
            let pos = match op {
                "upload_file" | "upload_fileobj" => Some(1),
                "download_file" | "download_fileobj" => Some(0),
                _ => None,
            };
            (client, category, arg(pos, key))
        }
        _ => return None,
    };
    Some(ServiceCall {
        sql_verb: match client {
            "sqlite3" | "psycopg" | "psycopg2" | "sqlalchemy" if op != "callproc" => {
                crate::external::sql_verb(call, source)
            }
            _ => None,
        },
        client,
        category,
        operation: op.into(),
        resource,
        site: call.into(),
    })
}
