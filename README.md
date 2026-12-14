# Codegraph

Codegraph is a local Rust code analyzer and stdio MCP server for coding agents. It indexes Java, C#/.NET, Python, TypeScript, TSX, JavaScript, JSX and Rust. Its answers include source locations, a worktree view and the evidence behind each dependency.

## Quick start

Use Rust 1.90 or newer, Cargo, Git and a C/C++ build toolchain for the bundled SQLite and Tree-sitter grammars. The optional TypeScript checker also needs Node.js and npm.

```sh
git clone https://github.com/dougkeatingdev/codebase-analyzer.git
cd codebase-analyzer
cargo install --locked --path .
codegraph --root examples/orders build
codegraph --root examples/orders impact "discount.ts#applyDiscount"
```

To analyze your own repository, replace `examples/orders` with its path. Codegraph writes a local `.codegraph/` index containing source text. Keep it out of version control. See [MCP setup](#use-with-a-coding-agent) to connect an agent or [external systems](docs/external-systems.md) to trace service dependencies.

### Try the discount example

To run directly from the checkout on Windows, use PowerShell.

```powershell
cargo build --locked --release
$cg = ".\target\release\codegraph.exe"
& $cg --root examples/orders build
& $cg --root examples/orders search applyDiscount
& $cg --root examples/orders impact "discount.ts#applyDiscount"
& $cg --root examples/orders trace rounding "discount.ts#applyDiscount"
& $cg --root examples/orders context "discount.ts#applyDiscount" --task bug --tokens 2000
```

On Linux and macOS use `./target/release/codegraph`. All commands use the current directory unless you pass `--root` or `-r`.

Search finds two functions named `applyDiscount`. The key in `discount.ts` leads to calls from `checkout` and `quote` in `orders.ts` at lines 4 and 7. Their callers include the test cases at lines 5 and 9 of `orders.test.ts`. The function in `shipping.ts` is unrelated. Try `impact applyDiscount` to see the ambiguity response.

### Optional TypeScript bindings

The default resolver follows local names, relative imports, aliases and re-exports. To use the TypeScript checker, install the pinned dependency **in the analyzer checkout** and supply its trusted path at build or server startup.

```powershell
npm ci --ignore-scripts --no-audit --no-fund
$ts = (Resolve-Path node_modules/typescript/lib/typescript.js).Path
& $cg --root examples/orders --typescript $ts build
& $cg --root examples/orders trace rounding "discount.ts#applyDiscount"
```

Node.js runs the bundled checker bridge with a 2 GiB heap limit. The checker sees staged files and compiler options from the root `tsconfig.json`. Its virtual filesystem excludes external libraries and automatic type acquisition. It does not run project builds or plugins. A compiler-resolved call carries `evidence: "typescript"`. An interface call stays bound to its declared member. Syntax-only resolution, external packages, dynamic dispatch, generated code, macros, complex scopes and multi-project TypeScript configurations can leave gaps. Rust resolution is syntactic and does not perform type inference.

The indexer recognizes named JavaScript and TypeScript tests inside nested `describe` callbacks. Rust extraction follows calls in standard assertions and `matches!`, including guards, and handles grouped imports and inline `super::` paths. It does not expand custom macros or distinguish every shadowed macro. Skipped tests can appear as static candidates. Rebuild existing snapshots once to refresh the stored parse units.

### Python

Tree-sitter indexes `.py` and `.pyi` files without importing the project or starting Python. Codegraph extracts decorated and async functions, nested functions, classes, methods, module constants, docstrings and pytest or unittest test candidates. Search, context, impact, trace, diff, coverage and statement slices use the same workspace as the other languages. Rebuild an existing index once to pick up Python and the new HTTP evidence.

Import resolution considers package initializers, relative imports, aliases, simple local imports, package re-exports, the workspace root, `src/` and the containing package root or script directory. A `.py` implementation takes precedence over an adjacent stub. Ambiguous search roots and wildcard names remain unresolved. Codegraph follows `self`, `cls` and simple instances of a verified class. It does not execute decorators, inspect installed packages, reproduce custom import hooks or infer arbitrary receiver types. Hidden directories, `venv`, directories with `pyvenv.cfg`, `site-packages` and `__pycache__` are excluded.

### Java and C#/.NET

Run `build` once after upgrading. The [enterprise fixture](examples/enterprise) uses the same namespace and class names in two languages. The following queries trace a Java HTTP call and a C# message publisher back to their respective tests.

```powershell
& $cg --root examples/enterprise build
& $cg --root examples/enterprise analyze external --group-by client
& $cg --root examples/enterprise impact --external inventory.example.test
& $cg --root examples/enterprise impact --external orders.billed
& $cg --root examples/enterprise trace "OrdersTests.cs#OrdersTests.RefreshesOrders" "Orders.cs#Orders.Refresh"
```

Tree-sitter extracts types, methods, constructors, imports, inheritance or implementation references, test markers and calls from `.java`, `.cs` and `.csx`. Lookup uses separate language indexes, package or namespace names, imports, aliases and simple receiver types. JUnit, xUnit, MSTest and NUnit markers identify test candidates. Local statement slices are available in both languages. Codegraph skips `obj`, `*.g.cs` and `*.generated.cs`.

Resolution is source-based. It does not load assemblies, run project builds, invoke Roslyn or javac, or model dependency injection at runtime. Overloads, multiple namespaces in one C# file, implicit usings, generated types, partial classes and virtual dispatch can leave gaps. The example contains source fixtures for analysis and omits the applications' dependencies.

### Find external calls

Try the [mixed-language example](examples/integrations). The analyzer reads the files without running the application or sending requests.

```powershell
& $cg --root examples/integrations build
& $cg --root examples/integrations analyze external
& $cg --root examples/integrations analyze contracts "frontend.ts#submitShipment"
& $cg --root examples/integrations analyze external "service.py#create_shipment"
```

The inventory has five candidate requests. The contract report pairs the frontend's `POST /shipments` with a FastAPI handler. The last command follows that handler's call to `carrier.py#reserve` and reports the HTTPX target `https://carrier.example.test/api/pickups/{}`. The braces mark an interpolation. The MCP equivalent is `analyze` with `{"method":"external","symbol":"service.py#create_shipment"}`.

For databases, queues and cloud SDKs, try the [services example](examples/services). Codegraph follows simple same-file URL constants, typed client parameters and constructor fields. Check the sites and call chain before relying on an inferred destination.

```powershell
& $cg --root examples/services build
& $cg --root examples/services analyze external
& $cg --root examples/services analyze external "orders.py#process" --category queue
& $cg --root examples/services analyze external --category database
& $cg --root examples/services analyze external --category cloud
& $cg --root examples/services analyze external --group-by system --limit 5
& $cg --root examples/services impact --external orders.created --depth 4
```

In MCP, use `analyze` with `{"method":"external","symbol":"orders.py#process","category":"queue"}`. This follows the call to `record` and finds the Kafka topic `orders.created`. Omit `category` to see all four categories. Use `http` for an HTTP-only report. The [discovery guide](docs/external-systems.md) lists supported clients, redaction and limits.

## Use with a coding agent

Configure a stdio server with one fixed worktree root. Replace `/absolute/path/to/project` with the directory to analyze. If the client cannot find `codegraph` on its PATH, use the absolute path to the executable.

```json
{
  "mcpServers": {
    "codegraph": {
      "command": "codegraph",
      "args": ["--root", "/absolute/path/to/project", "mcp"]
    }
  }
}
```

For a client using Codex-style TOML the equivalent entry is

```toml
[mcp_servers.codegraph]
command = "codegraph"
args = ["--root", "/absolute/path/to/project", "mcp"]
```

The [Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk) serves eight read-only [MCP tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools). The process indexes on startup and watches for edits. Add `--typescript` and the absolute compiler path for checker-backed indexing. To use a separately managed index, launch `mcp --snapshot` and run `watch` or `build` independently. Choose one writer per root and use a consistent compiler setting. The server reads stdin, reserves stdout for protocol messages and writes diagnostics to stderr. No HTTP listener or API key is needed.

Use `codegraph schema` to inspect machine-readable tool schemas. The CLI prints the compact JSON object that MCP returns as structured content and text. The server accepts no per-call worktree override.

| Tool | Example MCP arguments | What to inspect |
|---|---|---|
| `status` | `{}` | Published view, Git commit, fingerprint, pending files, skipped inputs and counts |
| `search` | `{"query":"discount rounding","path":"src/","limit":10}` | Exact keys, signatures, ranges and search reasons. An empty query gives a map |
| `context` | `{"query":"discount.ts#applyDiscount","task":"bug","tokens":1200}` | Ranked excerpts for a key, issue description or literal error. Tasks are `feature` (default), `bug` and `refactor` |
| `impact` | `{"symbol":"discount.ts#applyDiscount","depth":2}` | Callers, other consumers, candidate tests, observations and follow-up handles |
| `trace` | `{"from":"rounding","to":"discount.ts#applyDiscount","hops":6}` | Shortest directed path with one site per hop |
| `expand` | `{"handle":"<handle returned by a previous tool>"}` | Source, incoming or outgoing sites, and a signed `next` page when available |
| `analyze` | `{"method":"cycles","relations":"IMPORTS"}` | Structural, historical or evidence reports |
| `slice` | `{"path":"orders.ts","line":4,"direction":"backward"}` | Local statement dependencies in the enclosing function |

For cursor navigation use `search --path orders.ts --line 4 --column 10`. Lines and UTF-8 byte columns are one-based. The `start` and `end` offsets in a span are zero-based bytes with the end excluded. Keys use `path#qualified.name` and file nodes use `path#<module>`. Duplicate declarations receive file-local suffixes. Always use returned keys when ambiguity matters.

### Freshness and limits

- Pin a follow-up with `--view` on the CLI or `view` in the tool arguments. A different active revision returns `stale_view`. Source and adjacency handles expire after 30 minutes, are signed with a worktree-local secret and bind the section, view and offset. The local account controlling the index is the trust boundary.
- `impact --diff` or `{"diff":true}` compares the previous and current published snapshots. It reports declaration changes and walks incoming links on both sides. The separate `external` section tracks added, removed and changed operations, including changes to resolved destinations and literal SQL verbs. Each section returns up to 50 changes. Renames generally appear as removal and addition.
- `build --buffers edits.json` accepts a JSON map of existing indexed paths to unsaved source. The next disk build clears overlays. Use `mcp --snapshot` to query a manually published overlay without overwriting it.
- Watchers coalesce notifications for 75 ms and reconcile every 30 seconds. If native notifications are unavailable, polling runs every two seconds. Changes to source bytes after publication suppress stale excerpts and produce a partial answer. Rebuild manually when using one-shot CLI reads.
- Default impact and context exploration is two hops, 24 sites per node, 100 visited nodes and 400 examined edges. Impact accepts depth 1–8. Trace defaults to six hops with a maximum of 16, 1,000 nodes and 4,000 edges. Trace and analytics accept comma-separated `CALLS`, `READS`, `WRITES`, `REFERENCES`, `IMPLEMENTS`, `IMPORTS` and `DECLARES`. The default is `CALLS`.
- Check `status`, `incomplete`, `truncated`, `drift` and `analyze gaps`. Missing or ambiguous evidence cannot establish that a change is safe. All payloads have a 256 KiB ceiling. Context budgets of 256–16,000 tokens apply to the serialized result using `o200k_base`, before MCP framing or client formatting.

## Graph analysis

| Command after `codegraph --root PATH` | Method and interpretation |
|---|---|
| `analyze cycles` | Iterative Kosaraju SCCs, self-recursion and condensation counts |
| `analyze dominators ENTRY` | Dominator chains in the directed graph reachable from the entry |
| `analyze communities` | Seeded Leiden at resolutions 0.5, 1 and 2, weighted by site multiplicity |
| `analyze centrality` | Global PageRank and rustworkx betweenness, switching to a 32-source Brandes estimate above 2,000 nodes or 100,000 distinct undirected edges |
| `analyze min_cut` | rustworkx Stoer–Wagner cut for up to 2,000 nodes. Disconnected graphs can have a zero cut |
| `analyze similarity KEY` | Jaccard overlap of structural neighborhoods |
| `analyze links KEY` | Common-neighbor scores for missing direct links |
| `analyze history KEY` | Up to 500 non-merge Git commits at the snapshot commit. Co-change support, decayed conditional frequency and lift with a one-year half-life |
| `analyze external [KEY] [--category http\|database\|queue\|cloud]` | Static client sites, operations and targets. An optional starting symbol follows resolved calls through wrappers. Filter by host, client, operation, directory or target. Use `--group-by` and `--offset` to explore larger inventories |
| `impact --external TARGET` | Walk callers from an exact host, URL, resource or client to candidate tests and entry points |
| `analyze contracts [KEY]` | Candidate matches for Express-style named handlers, FastAPI or Flask decorators, literal HTTP requests and event producers or consumers. No call edge is invented |
| `analyze gaps [KEY]` | Unresolved text, sites and possible targets |
| `slice PATH LINE --direction forward` | Approximate intra-function def-use and control dependencies. Use `backward` to investigate inputs |

Community, centrality, cut, similarity and link reports project dependencies onto an undirected graph. The simple projection drops loops and collapses duplicates. Leiden retains their weights. Structural reports expose their caps, including 100,000 nodes or 500,000 sites for community, centrality and neighborhood analyses. These are hypotheses to verify against code. Slicing is syntax-based and bounded to 80 statements. It does not model all side effects, interprocedural flow or path feasibility.

### Import observed coverage

Use the `fingerprint` returned by `build` for the exact source inventory on which a test run was performed. Convert your run to this JSON format and pass the file to `build --coverage run.json` with the same root and compiler options.

```json
{
  "fingerprint": "<fingerprint from build>",
  "run_id": "local-run-17",
  "environment": "node-test",
  "coverage": [
    {"test":"orders.test.ts#rounding","target":"discount.ts#applyDiscount","line":3,"end_line":3}
  ]
}
```

The indexer validates the fingerprint, test identity and covered line range before publishing. It stores `COVERS` observations separately from static facts. A new run replaces the prior run and a changed inventory drops previous coverage. Coverage provenance depends on the supplied report. No tests execute during indexing.

## How it works

1. `store.rs` inventories the worktree, respects ignore files and skips hidden, dependency and generated directories. Files over 2 MiB, binary content and unsupported languages are excluded. Only use trusted worktrees. The embedded index under `.codegraph/` contains source text, including untracked files. Keep it private.
2. Language workers extract definitions and distinct use sites with Tree-sitter in parallel. Unchanged parse units are reused when the analysis profile matches. The resolver conservatively rebinds the whole inventory to account for changed re-exports, removed declarations and previously missing targets. Files with syntax errors retain outlines with pending bindings.
3. SQLite in WAL mode publishes metadata, source blobs, occurrences, both edge indexes, observations and FTS5 rows together after checking the staged inventory and prior generation. The current and preceding generations are retained for diff analysis. A warm reader caches forward and reverse compressed sparse row adjacency by generation. A new CLI process pays the load cost again.
4. Exact keys take precedence. Issue queries combine BM25, source literals and identifiers spelled out in prose. Up to three matches can share a file. Excerpts focus on the matching line. Bug queries automatically choose between short weighted paths and Personalized PageRank. Feature and refactor queries use weighted Personalized PageRank, a rooted prize-collecting Steiner heuristic and greedy selection with diminishing file and role rewards per token. Repeated excerpt lines are suppressed.
5. The CLI and the MCP handler share the Rust `Request` and `Reader` API. A background writer can stage updates while queries use the current generation. The stdio gateway serializes graph reads through one warm reader. Cancellation releases queued requests, though a running blocking computation can finish in the background.

## Choosing context for a fix

Start with `task: "bug"` and 1,200 tokens. A `via` field identifies a specific edge. If an exact API has no direct test in the inspected callers, an unambiguous name can suggest a test with `matched_by: "test_name"`. This creates no dependency in `impact` or `trace`. Check observed coverage separately. Budgets below 800 omit the continuation handle to leave room for source. Use `search` on the returned key to get a handle.

The response reports the selected `strategy`. Bug queries use `local` for issue descriptions and most exact lookups. For an exact non-test symbol with at least three distinct direct callees and no directly visible test caller, `page_rank` helps prioritize competing helpers. The decision inspects up to 24 sites in each direction. Feature and refactor queries use `full`. Rust library callers can set `Reader::strategy` to compare alternatives.

Rebuild existing indexes to refresh the new identifier index and Rust bindings. A phrase like “malformed packet” can now match `MalformedPacket` or `MALFORMED_PACKET` inside a function. The `body_identifier` label denotes a lexical hint, which can also occur in a comment or string. Indexing inspects up to 128 compound names starting within the first 16 KiB of each non-test function or method. Rust resolution now handles qualified associated functions and direct `self.field.method()` calls when the field has an explicit, uniquely declared local struct type. Generic receivers and type aliases can remain unresolved.

See the [agent trials and updated retrieval results](benchmarks/agent-repairs.md) for measured repair quality, time, tool use and token costs. The [original comparison](benchmarks/retrieval.md) documents the earlier fixed ranking strategies and labels.

## Verification

```sh
npm ci --ignore-scripts --no-audit --no-fund
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets --release
cargo run --locked --release --example benchmark -- 1000
cargo run --locked --release --example evaluate
cargo run --locked --release --example evaluate -- --holdout
```

The compiler integration test runs when the pinned TypeScript package is installed. The suite exercises the worked example, source drift, concurrent snapshots, aliases, evidence validation, graph methods, pagination and a live stdio MCP client. The benchmark creates a temporary project and checks counts before reporting timings.

The [recorded Windows x64 run](benchmarks/synthetic-windows-x64.json) used 1,000 modules plus a shared utility. It indexed 50,001 symbols and 200,000 calls in 3.67 seconds. The largest SCC contained 50,000 symbols. The first 24 impact callers represented 24 files. Seven warm in-process samples gave median times of 0.046 ms for exact search, 0.39 ms for one-hop shared-utility impact and 54.4 ms for an issue context request. These samples exclude process startup and MCP transport. They do not measure repair success or production performance on real repositories.
