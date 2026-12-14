# Agent repairs and automatic ranking

**Use graph-first navigation when the implementation or a reusable helper is hard to locate.** For a small, familiar file, a direct read can be cheaper. In this pilot the graph-first agents took fewer actions overall, and one found a reusable parser helper that two other agents missed. Every agent passed the original tests.

## Agent trials

Each of 18 independent runs used GPT-6.3 Astra with low reasoning effort and a fresh copy of one of three seeded bugs. One round used the preceding release executable and another used the updated server. Each round ran each task once under each condition. The prompts used the same symptoms and allowed up to 12 workbench actions. Agents could list, search, read and edit files. The optional group could also query MCP. The graph-first group had to start with MCP and could use file tools afterward. No source hints, other agents' solutions or grading probes were included in the assignments.

| Round and condition | Repairs passing all 8 checks | Actions | MCP calls | Elapsed seconds¹ | Tool tokens² |
| --- | ---: | ---: | ---: | ---: | ---: |
| [Previous](repair-pilot.json) · files only | 3/3 | 13 | 0 | 35.7 | 1,941 |
| Previous · optional MCP | 3/3 | 12 | 0 | 33.2 | 1,983 |
| Previous · graph first | 3/3 | 9 | 3 | 28.8 | 2,134 |
| [Updated](repair-pilot2.json) · files only | 3/3 | 13 | 0 | 40.3 | 2,811 |
| Updated · optional MCP | 3/3 | 13 | 0 | 40.3 | 2,677 |
| Updated · graph first | 3/3 | 11 | 3 | 32.8 | 2,267 |

¹ Each row sums individual task intervals from the first workbench request through `finish`. The interval includes the agent's decisions between actions and process launches. Pre-indexing, initial reasoning, grading and final replies are excluded. Runs sometimes overlapped. These are small samples with variable scheduling.

² `o200k_base` counts the action argument array in compact JSON and the workbench response text. The final `finish` marker, runner path, agent prompt, reasoning, provider framing and repeated model context are excluded. The agent interface did not expose total model usage. Each MCP query used a real stdio handshake and `tools/call` against a prebuilt index. The workbench returned the structured result once.

- **Navigation.** Across both rounds, graph-first took 20 actions versus 26 with files only. The optional agents used no MCP calls. Mere availability did not change their tool choice in this small sample.
- **Cost.** Graph-first used more tool tokens in the first round and fewer in the second. On the updated server the Unicode task used 643 versus 1,140 tokens, while the small TypeScript task used 665 versus 186. The agents chose their own queries and reading ranges, so the difference between rounds cannot be attributed solely to the server.
- **File reads.** No explicit read or returned MCP source excerpt fell outside the task's predeclared relevant files. The proxy counts a file once per response and excludes text-search hits. It cannot tell whether every line was necessary.
- **Correctness.** Each trial passed three reproduction cases and five controls, giving zero measured regressions across 90 control checks. The tasks were deliberately seeded in pinned `strsim` and `ignore` source and the orders example. This pilot does not establish an improvement in general repair success.

### What the original checks missed

The second-round files-only and optional agents both wrote custom code to preserve an escaped space after trimming whitespace. The graph-first agent retrieved and reused `trim_trailing_unescaped_spaces`. After reviewing those edits I separately tested whether a tab or nonbreaking space at the end of a filename remained significant. The original library passed all four checks. The seeded bug failed all four.

The [supplemental audit](repair-whitespace-audit.json) found that the two custom fixes retained all four failures. Both graph-first repairs and all three first-round repairs passed. These are residual defects in the seeded behavior. The original scores above are unchanged because the audit was designed after seeing the patches.

## Retrieval changes

The updated index maps multiword prose to compound identifiers in function bodies. Matching names help distinguish an implementation from general error formatters. The graph now follows explicitly qualified Rust associated functions and simple same-file struct fields. Late supporting excerpts can shrink to three lines around the witness to fit a tight budget.

For bug queries, `Auto` selects local weighted paths for prose and most exact names. It chooses Personalized PageRank for exact non-test symbols with at least three distinct callees and no test caller among the inspected sites. This heuristic addresses ties among competing helpers. The reader examines up to 24 sites in each direction. Feature and refactor requests keep the full pipeline because these cases cover bug reports only.

| Tasks | Tokens | Previous local recall | Updated local recall | Automatic recall | Automatic precision |
| --- | ---: | ---: | ---: | ---: | ---: |
| [40 development](auto-development.json) | 600 | 80.5% | 83.9% | 85.5% | 76.3% |
| Development | 1,200 | 98.8% | 98.8% | 98.8% | 51.5% |
| Development | 2,000 | 100% | 100% | 100% | 36.2% |
| [12 regression](auto-regression.json) | 600 | 54.2% | 59.7% | 59.7% | 66.7% |
| Regression | 1,200 | 65.3% | 73.6% | 76.4% | 44.9% |
| Regression | 2,000 | 68.1% | 76.4% | 76.4% | 29.3% |

Previous results come from the [first experiment](retrieval.md). The 12 previously held-out tasks informed these changes. They no longer provide an independent estimate of performance on unseen projects. Automatic retrieval supplied source for all 12 primary symbols at 1,200 tokens, up from 10. This includes BLAKE3's `Hash.from_hex` and Serde JSON's `parse_escape`. The updated local and automatic columns isolate the effect of switching strategies. On the 12 cases at 1,200 tokens the switch recovered one extra key in Rayon's parallel merge sort.

The [synthetic run](auto-windows-x64.json) indexed 50,001 symbols and 200,000 calls in 3.80 seconds. The median warm exact-symbol bug query took 5.33 ms across seven runs. The measurements exclude agent and MCP overhead.

## Repeat the trial

Use the repository root, Python 3, Node.js, the pinned TypeScript package and the Rust toolchain. Fetch the locked Cargo packages before going offline. Choose a new alphanumeric suite name each time. Generated workspaces and raw action logs under `tmp/repairs` contain source code.

```powershell
cargo fetch --locked
npm ci --ignore-scripts --no-audit --no-fund
cargo build --offline --release --locked --bin codegraph --example repair
$runner = ".\target\release\examples\repair.exe"
python benchmarks/repair_fixtures.py selftest
python benchmarks/repair_fixtures.py prepare run01
python benchmarks/repair_fixtures.py prompts run01 $runner
```

The last command prebuilds the MCP indexes and emits a JSON map of assignments. Give each value to a separate, context-free Astra 6.3 Low agent with PowerShell access in this workspace, one agent per trial. The harness records actions and enforces mode restrictions within the workbench. It does not sandbox unrelated shell commands. Review each edit and the event log before grading. The following commands compile and execute the candidate code locally.

```powershell
python benchmarks/repair_fixtures.py report run01 $runner
python benchmarks/repair_fixtures.py audit run01
cargo run --release --locked --offline --example evaluate
cargo run --release --locked --offline --example evaluate -- --holdout
```

The report uses the SHA-256 of the server executable available at grading time. Keep the same executable for indexing, running and grading. The audit groups identical Gitignore source trees and runs one probe per distinct implementation. The reference and seeded versions run alongside the repairs.
