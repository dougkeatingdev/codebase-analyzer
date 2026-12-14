# Finding calls to external systems

Use `analyze external` for an inventory of HTTP, database, queue and cloud SDK sites. Use `analyze contracts` to look for a matching HTTP handler or event consumer. Neither operation contacts a destination. An indexed operation can refer to an internal service, a local database, a third party or a mock.

## Following a request

In the [example](../examples/integrations), start at `frontend.ts#submitShipment`. These are arguments to the MCP tool `analyze`. The CLI accepts the method and optional symbol as positional arguments.

| Arguments | What the result establishes |
| --- | --- |
| `{"method":"external","symbol":"frontend.ts#submitShipment"}` | The function calls native fetch at `/shipments` and an Axios instance at `https://events.example.test/v1/submitted`. |
| `{"method":"contracts","symbol":"frontend.ts#submitShipment"}` | The group for `POST /shipments` includes a Python handler. Check the actual host, mount prefix and deployment before treating it as the receiver. |
| `{"method":"external","symbol":"service.py#create_shipment"}` | The handler calls an imported helper. The `via` witness gives the source span of that call. The helper uses HTTPX to request `https://carrier.example.test/api/pickups/{}`. |
| `{"method":"external"}` | Five sites across four files, with three literal targets, one template and one dynamic target. Three distinct host names are visible. |

These counts are regression expectations for a small fixture. They do not measure recall on production repositories. The tests also exercise shadows, ambiguous imports, unknown options, cycles, removal of stale sites, redaction and an actual stdio MCP request.

## Filtering a service inventory

Build [examples/services](../examples/services) and run `codegraph --root examples/services analyze external`. The nine expected sites include three HTTP calls and two sites in each other category. Each row carries its own `category`. The summary's `categories` and `clients` count sites before the row limit. The legacy `protocol` field is `http` for HTTP-only results and null for mixed or non-HTTP results. Use the row category for branching.

| CLI filter | Evidence from the example |
| --- | --- |
| `--category http` | An HTTPX client injected into `Billing`, an Axios client injected into `NotificationService` and a Rust function taking a borrowed reqwest client |
| `--category database` | psycopg `execute` and pg `query`. The report omits SQL and connection information. |
| `--category queue` | A Kafka producer sending to `orders.created` and an AWS SQS command sending to `notifications` |
| `--category cloud` | Boto3 `put_object` and the Rust SDK's `head_bucket` against the bucket name `order-archive` |

The MCP tool `analyze` accepts `{"method":"external","symbol":"orders.py#process","category":"cloud"}`. Its `via` list shows the call from `process` to `record`. AWS operations are grouped by function. SQS belongs to `queue`, DynamoDB to `database` and S3 to `cloud`. SDK calls are counted once, even when the underlying transport uses HTTP.

### Group and page results

Use `analyze external --host billing.example.test --operation POST` to narrow HTTP sites. The `--client` and `--target` filters match the exact reported strings. Host and operation filters ignore case. Operations include HTTP methods, SDK methods and recognized SQL verbs. Use `--directory src/jobs` to restrict the source path to that directory and its descendants. All filters apply together before totals and pagination.

Use `--group-by system` for a first pass. HTTP sites share a group by host, with a separate unknown-host group per client. Other sites group by client and resource where available. These labels can combine distinct deployments. Other grouping options are `category`, `client`, `host`, `operation`, `directory` and `target`. Each group has a count and an example site. Groups sort by decreasing count and then by key.

In MCP, call `analyze` with `{"method":"external","group_by":"client","limit":5}`. The response gives `total` sites and `group_count` groups. Repeat the request with `offset` set to `next_offset` and `view` set to the returned view. A null `next_offset` means you reached the end. The same paging works on individual calls. Restart paging after `stale_view`.

### Find callers or inspect changes

Run `impact --external orders.created --depth 4` or call MCP `impact` with `{"external":"orders.created","depth":4}`. The selector accepts an exact host (case-insensitive), URL, resource name or client. Starting from matching sites, reverse breadth-first search returns one shortest witnessed call path to a matching owner for each affected symbol. An entry point has no resolved incoming calls in this graph. Candidate tests are static callers. Neither observation establishes runtime coverage. The result includes up to 50 sites, 100 symbols and 10,000 inspected edges. Depth defaults to two and ranges from one to eight.

After publishing an edit, use `impact --diff` or MCP `impact` with `{"diff":true}`. Compare `external.changes` alongside declaration changes. The analyzer cancels identical operations within each file and owner, preserving multiplicity and ignoring line movement. A single remaining pair in a known owner is reported as changed. Multiple unmatched sites appear as removals and additions. Owners in files with parse errors on either side are skipped and marked incomplete. The first 50 changes include before and after evidence. Totals cover all compared sites.

## Evidence and tradeoffs

A search for URL literals alone would miss `readCallback(url)` and include ordinary strings. A search for method names would also flag `cache.get(key)`. The extractors inspect the syntax of each call, look up its receiver and preserve the destination separately. A recognized client remains useful even if its target is unknown.

| Family | What Codegraph recognizes | Examples of evidence |
| --- | --- | --- |
| Java | JDK HTTP client, Spring RestTemplate, JDBC statements and KafkaTemplate | Typed receivers, selected request builders and literal URLs or topic names |
| C#/.NET | System.Net.Http.HttpClient and System or Microsoft Data.SqlClient.SqlCommand | Namespace imports, aliases, typed fields and parameters, selected HTTP and SQL execution methods |
| Browser and Node | Native [fetch](https://developer.mozilla.org/en-US/docs/Web/API/Window/fetch), `window.fetch`, `globalThis.fetch`, inline `new Request`, [Node HTTP and HTTPS](https://nodejs.org/api/http.html#httprequestoptions-callback) | Unshadowed names, or imported modules with a literal URL or simple host, path and port options |
| JS and TS packages | [Axios instances](https://axios-http.com/docs/instance), node-fetch and Undici fetch or request | ES imports, CommonJS bindings, aliases and simple `axios.create({baseURL})` calls |
| Python | [urllib.request.urlopen](https://docs.python.org/3/library/urllib.request.html#urllib.request.urlopen), [Requests](https://requests.readthedocs.io/en/latest/user/advanced/#session-objects), [HTTPX](https://www.python-httpx.org/advanced/clients/) and [aiohttp](https://docs.aiohttp.org/en/stable/client_reference.html#client-session) | Imports, aliases, session or client construction, simple assignments, context managers, selected literal base URLs and keyword arguments |
| Rust | [reqwest](https://docs.rs/reqwest/latest/reqwest/struct.Client.html#method.get) and [ureq](https://docs.rs/ureq/latest/ureq/) | Qualified functions, simple use aliases and `reqwest::Client::new()` receivers. A builder can be dropped before sending. |
| Inbound HTTP | Express-style named handlers and top-level [FastAPI](https://fastapi.tiangolo.com/tutorial/first-steps/) or [Flask](https://flask.palletsprojects.com/en/stable/quickstart/#routing) route decorators | Literal paths and methods. Python decorators require a recognized application, router or blueprint constructor. Prefixes and mounted paths are unknown. |
| Databases | JS [pg](https://node-postgres.com/features/pooling) and [mysql2](https://sidorares.github.io/node-mysql2/docs), Python [sqlite3](https://docs.python.org/3/library/sqlite3.html), [psycopg](https://www.psycopg.org/psycopg3/docs/basic/usage.html), psycopg2, [SQLAlchemy](https://docs.sqlalchemy.org/en/20/tutorial/dbapi_transactions.html) and [Redis](https://redis.readthedocs.io/en/stable/examples/connection_examples.html), Rust [rusqlite](https://docs.rs/rusqlite/latest/rusqlite/struct.Connection.html) and [SQLx](https://docs.rs/sqlx/latest/sqlx/query/struct.Query.html) | Recognized queries, statement executions and selected Redis commands. SQLite opening and statement preparation are separate operation sites. Local and in-memory databases can appear here. |
| Messaging | [KafkaJS](https://kafka.js.org/docs/producing), [amqplib](https://amqp-node.github.io/amqplib/channel_api.html), [kafka-python](https://kafka-python.readthedocs.io/en/master/apidoc/KafkaProducer.html), [Confluent Kafka](https://docs.confluent.io/platform/current/clients/confluent-kafka-python/html/index.html), [Pika](https://pika.readthedocs.io/en/stable/examples/blocking_publish_mandatory.html) and Redis publish | Recognized producers or channels. Targets can be a topic, routing key, queue or channel. Ordinary in-process event names remain separate contract hints. |
| AWS | Selected S3, SQS and DynamoDB operations in [Boto3](https://boto3.amazonaws.com/v1/documentation/api/latest/reference/services/s3/client/put_object.html), [JS SDK v3](https://docs.aws.amazon.com/sdk-for-javascript/v3/developer-guide/javascript_sqs_code_examples.html) and the [Rust SDK](https://docs.aws.amazon.com/sdk-for-rust/latest/dg/rust_s3_code_examples.html) | Service-specific clients and allowlisted operations. JS requires a command from the matching SDK package. Rust builders are candidates even if a send cannot be confirmed. |

### How configuration and injection affect results

The analyzer follows simple URL constants, aliases, selected config properties and client instances or zero-argument factories across JavaScript/TypeScript, Python and Rust modules. For example, a TypeScript module can export a config object, another can use its URL in `axios.create`, and a third can call the exported client. Read `provenance` for the file and binding names that supplied the value. Rust supports public URL constants and simple reqwest factories. Java and C# currently use source-local client evidence.

During each build the linker processes providers before their callers, including callers whose cached syntax was reused. It skips propagation within cyclic import groups and limits imported or exported facts to 512 per file and provenance chains to 16 origins. Unavailable providers and unsupported expressions can leave a destination dynamic or a client unrecognized. The linker never reads environment values or executes configuration code.

Typed parameters require recognizable imported or qualified types. Examples include an Axios `AxiosInstance`, a Python `httpx.AsyncClient` and a Rust `&reqwest::Client`. The analyzer also handles simple constructor assignments, TypeScript parameter properties and Rust struct fields. An untyped parameter named `client` alone provides no such evidence. Competing field assignments, shadowing, custom factories and dynamic configuration can leave a target unknown or a client undetected.

### Register a client

Put a tracked `codegraph.toml` at the analyzed workspace root, as in [the enterprise example](../examples/enterprise/codegraph.toml). A rule matches a module or namespace, a class and an exact method name. For instance, the following rule recognizes an imported Python `EventPublisher` and reads the topic from the first argument.

```toml
[[external_clients]]
module = "internal.messaging"
class = "EventPublisher"
method = "publish"
category = "queue"
client = "event-bus"
target_argument = 0
```

Specify the import path as written in source, including `::` in Rust. Java and C# use the package or namespace without the class. Supported patterns include named ES imports, typed or constructed instances and selected aliases. The analyzer checks the receiver before applying a rule. A method name alone is insufficient.

Choose `http`, `queue`, `database` or `cloud`. Optional `client` defaults to the module and class. For HTTP you may supply `http_method = "POST"`. Omit `target_argument` to record the operation without a target. Positions are zero-based from 0 to 63. Select only an argument intended to identify the resource. Database rules always omit the target. The configuration accepts up to 128 unique rules. An invalid configuration fails the build and preserves the last published view.

### Reading a row

- Each row includes the enclosing symbol, file and byte and line span of the URL argument or operation site. HTTP rows use `method` and `host`. Other rows use `operation` for the SDK or library operation. Counts represent source sites, with no estimate of execution frequency.
- Resource targets are restricted to simple identifiers, such as bucket and table names. For SQS URLs only the final queue name is retained. Built-in detectors omit connection strings, SQL text, Redis keys, object keys and message bodies. Selected SQL clients report an allowlisted `sql_verb` such as `SELECT` or `UPDATE` for a direct literal. A deliberately withheld database target has `resolution: "omitted"`. Resource names themselves can still be sensitive.
- `resolution` describes the target. A `literal` can be relative. A `template` retains static parts and replaces interpolations with `{}`. A `dynamic` target is null. The analyzer omits userinfo, query strings and fragments from reported outbound targets. Paths and host names can still be sensitive. The underlying workspace index and source excerpts contain original code.
- An exact HTTP contract needs a known method and a literal absolute URL or slash-prefixed path. A relative path and an absolute URL with the same path stay separate. Matching two sites never creates a `CALLS` edge. Route patterns, deployment rewrites, redirects and runtime configuration can change the receiver.
- Supplying a symbol follows only resolved `CALLS` edges. Breadth-first search records one shortest path per reachable owner, handles cycles and stops at six hops or 10,000 inspected edges. A direct site has an empty `via` list. Check `traversal_truncated` before relying on a zero count. The report returns up to `limit` calls and hosts, with a default of 20 and a maximum of 100. `total` and aggregate counts cover the explored scope before limiting rows.
- Cross-file configuration values, runtime dependency containers, generated SDKs, custom transports, complex control flow and monkey patches can be missed or misclassified. Imported names indicate likely provenance. A static candidate cannot establish whether network traffic occurred. Parse errors and unresolved wrappers further reduce coverage.

## Evaluating discovery

For the next evaluation, label both positive sites and plausible lookalikes in real projects. Score client detection, method accuracy, destination accuracy and wrapper reachability separately. Track how often a dynamic site becomes resolvable and how often that creates a wrong match. This separates useful coverage gains from increases in raw site counts.
