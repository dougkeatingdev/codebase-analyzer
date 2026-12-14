//! A recognized method must belong to an imported client. In particular,
//! "send" only identifies an AWS operation when the command matches too.
use super::{Binding, Context, children, literal};
use crate::external::{ServiceCall, aws_operation};
use crate::syntax::Category;
use tree_sitter::Node;

const S3: &str = "@aws-sdk/client-s3";
const SQS: &str = "@aws-sdk/client-sqs";
const DYNAMO: &str = "@aws-sdk/client-dynamodb";
const LIBRARIES: &[&str] = &[
    "pg",
    "mysql2",
    "mysql2/promise",
    "kafkajs",
    "amqplib",
    S3,
    SQS,
    DYNAMO,
];

enum Value<'a> {
    Module(&'static str),
    Export(&'static str, &'a str),
    Instance(&'static str, &'a str),
    Method(&'static str, &'a str, &'a str),
    Command(&'static str, &'a str, Option<Node<'a>>),
}

impl<'a> Value<'a> {
    fn module(name: &str) -> Option<Self> {
        LIBRARIES
            .iter()
            .find(|&&lib| lib == name)
            .map(|&lib| Self::Module(lib))
    }
    fn select(self, member: &'a str) -> Option<Self> {
        if member.is_empty() || member == "default" {
            return Some(self);
        }
        match self {
            Self::Module(lib) => Some(Self::Export(lib, member)),
            Self::Instance(lib, kind) => Some(Self::Method(lib, kind, member)),
            _ => None,
        }
    }
    fn construct(self, arg: Option<Node<'a>>) -> Option<Self> {
        let Self::Export(lib, name) = self else {
            return None;
        };
        match (lib, name) {
            ("pg", "Pool" | "Client")
            | ("kafkajs", "Kafka")
            | (S3, "S3Client")
            | (SQS, "SQSClient")
            | (DYNAMO, "DynamoDBClient") => Some(Self::Instance(lib, name)),
            (S3 | SQS | DYNAMO, command) => {
                Some(Self::Command(lib, command.strip_suffix("Command")?, arg))
            }
            _ => None,
        }
    }
    fn call(self) -> Option<Self> {
        match self {
            Self::Export(
                lib @ ("mysql2" | "mysql2/promise"),
                "createPool" | "createConnection",
            ) => Some(Self::Instance(lib, "connection")),
            Self::Export("amqplib", "connect") => Some(Self::Instance("amqplib", "connection")),
            Self::Method("amqplib", "connection", "createChannel" | "createConfirmChannel") => {
                Some(Self::Instance("amqplib", "channel"))
            }
            Self::Method("pg", "Pool", "connect") => Some(Self::Instance("pg", "Client")),
            Self::Method("kafkajs", "Kafka", kind @ ("producer" | "consumer")) => {
                Some(Self::Instance("kafkajs", kind))
            }
            _ => None,
        }
    }
}

impl<'a> Context<'a> {
    fn service_value(&self, node: Node<'a>, depth: usize) -> Option<Value<'a>> {
        if depth > 14 {
            return None;
        }
        let field = |key| node.child_by_field_name(key);
        let resolve = |n| self.service_value(n, depth + 1);
        match node.kind() {
            "identifier" | "type_identifier" if !self.changed(node, "") => {
                match self.bindings[&self.lookup(node)?] {
                    Binding::Import(lib, member) => Value::module(lib)?.select(member),
                    Binding::Value(val, member) if val.end_byte() <= node.start_byte() => {
                        resolve(val)?.select(member)
                    }
                    Binding::Parameter(ty) if ty.kind() == "type_identifier" => {
                        resolve(ty)?.construct(None)
                    }
                    _ => None,
                }
            }
            "member_expression" => {
                let obj = field("object")?;
                let name = self.text(field("property")?);
                if obj.kind() == "this" {
                    let (class, _) = Self::receiver(obj)?;
                    return resolve(self.fields.get(&(class, name)).copied().flatten()?);
                }
                if obj.kind() == "identifier" && self.changed(obj, name) {
                    return None;
                }
                resolve(obj)?.select(name)
            }
            "await_expression"
            | "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression" => resolve(children(node).next()?),
            "new_expression" => resolve(field("constructor")?)?
                .construct(field("arguments").and_then(|args| children(args).next())),
            "call_expression" => {
                let f = field("function")?;
                if self.text(f) == "require" && self.lookup(f).is_none() && !self.changed(f, "") {
                    return Value::module(&literal(
                        children(field("arguments")?).next()?,
                        self.src,
                    )?);
                }
                resolve(f)?.call()
            }
            _ => None,
        }
    }

    pub(super) fn service(&self, call: Node<'a>) -> Option<ServiceCall> {
        let Value::Method(client, kind, method) =
            self.service_value(call.child_by_field_name("function")?, 0)?
        else {
            return None;
        };
        let args = call.child_by_field_name("arguments")?;
        let arg = |index| children(args).nth(index);
        let prop = |obj, key| self.string(self.property(obj, key)?, 0);
        let (category, operation, resource) = match (client, kind, method) {
            ("pg", "Pool" | "Client", "query")
            | ("mysql2" | "mysql2/promise", "connection", "execute" | "query") => {
                (Category::Database, method, None)
            }
            ("kafkajs", "producer", "send") | ("kafkajs", "consumer", "subscribe") => (
                Category::Queue,
                method,
                arg(0).and_then(|obj| prop(obj, "topic")),
            ),
            ("amqplib", "channel", "publish" | "sendToQueue" | "consume" | "get") => (
                Category::Queue,
                method,
                arg(usize::from(method == "publish")).and_then(|n| self.string(n, 0)),
            ),
            (S3 | SQS | DYNAMO, _, "send") => {
                let Value::Command(package, op, options) = self.service_value(arg(0)?, 0)? else {
                    return None;
                };
                if package != client {
                    return None;
                }
                let (category, key) = aws_operation(client.strip_prefix("@aws-sdk/client-")?, op)?;
                (category, op, options.and_then(|obj| prop(obj, key)))
            }
            _ => return None,
        };
        Some(ServiceCall {
            sql_verb: match client {
                "pg" | "mysql2" | "mysql2/promise" => crate::external::sql_verb(call, self.src),
                _ => None,
            },
            client,
            category,
            operation: operation.into(),
            resource,
            site: call.into(),
        })
    }
}
