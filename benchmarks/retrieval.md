# How useful is graph retrieval for bug reports?

This report describes the first ranking experiment. See [agent repairs and automatic ranking](agent-repairs.md) for the current results. The 12 validation tasks subsequently informed fixes and now serve as regression cases.

Start with `context` using `task: "bug"` and 1,200 tokens. This gives a coding agent the likely definition and room for a few supporting excerpts. Exact keys are the best choice when the symbol is known. Use `impact` for callers and `trace` to verify a path.

## Evidence at 1,200 tokens

The [development set](retrieval-tasks.json) has 35 tasks from five pinned Rust dependencies and five from the TypeScript orders example. I used its results to adjust the analyzer. I then froze the ranking and labeled [12 more tasks](retrieval-holdout.json) on three other dependencies, Rayon, Serde JSON and BLAKE3. Both sets include exact symbol queries and prose issue descriptions. All queries used the syntax-only index.

| Method | Development recall | Validation recall | Validation precision |
| --- | ---: | ---: | ---: |
| Original executable | 71.9% | 59.7% | 33.3% |
| Lexical search | 68.6% | 58.3% | 21.8% |
| Breadth-first traversal | 95.4% | 65.3% | 39.3% |
| Short weighted paths (bug default) | 98.8% | 65.3% | 39.3% |
| Personalized PageRank | 94.2% | 68.1% | 40.1% |
| PageRank with Steiner connectors | 93.3% | 68.1% | 40.1% |
| PageRank with greedy packing | 89.6% | 65.3% | 37.9% |
| PageRank with both | 88.7% | 68.1% | 39.6% |

The new default returned the primary symbol with source on **40/40 development tasks** and **10/12 validation tasks**. The original returned 27/40 and 9/12. The primary symbol came first on 32/40 and 8/12, up from 25/40 and 7/12. The new default found 25/26 and 4/4 labeled tests, respectively. Across the 12 validation tasks it found more labeled symbols than the original on two tasks, the same number on nine, and fewer on one.

**What changed the decision.** Both sets benefit from adding traversal to lexical search at this budget. Simple traversal is competitive. Short weighted paths performed well at 600 tokens and on the development set. They prioritize one nearby candidate test among equally scored neighbors, discount repeated tests and allow a strong graph path to boost a secondary search hit. PageRank found one additional labeled key on validation at 1,200 tokens. The connector and greedy stages showed no consistent gain in labeled recall over PageRank. Feature and refactor queries still use both stages. These tasks did not evaluate feature design, refactor planning, path coherence or the separate `analyze` tools.

**Where it missed.** On validation, “hex encoding decoding digest” retrieved BLAKE3's regression test but missed `Hash.from_hex`. “invalid escape at end of input” retrieved nearby regression tests but missed Serde JSON's `parse_escape`. Syntax-only links can stop at method calls on inferred receivers and calls wrapped in custom macros. Inspect `analyze gaps` before relying on negative results.

## Budget trade-offs

| Budget | Development recall, original → new | Validation recall, original → new | Validation primary with source, original → new |
| ---: | ---: | ---: | ---: |
| 600 | 56.9% → 80.5% | 34.7% → 54.2% | 7 → 10 |
| 1,200 | 71.9% → 98.8% | 59.7% → 65.3% | 9 → 10 |
| 2,000 | 77.3% → 100% | 62.5% → 68.1% | 9 → 10 |

Longer answers add more unlabeled results. At 2,000 tokens the new default had 36.2% development precision compared with the original's 44.7%. On validation, lexical search reached 69.4% recall at that budget with 15.8% precision. Short weighted paths reached 68.1% recall with 27.1% precision. See the complete [development results](retrieval-report.json) and [validation results](retrieval-holdout-report.json) for all methods and actual token use.

## Method and limits

- The first key in each task identifies the primary definition. Other keys represent manually chosen related definitions, callers or tests. Recall divides matched keys by labeled keys for each task. Precision divides matched keys by returned keys, with zero for an empty result. The tables average those fractions across tasks. A returned key counts once. The separate primary-source check requires a nonempty excerpt.
- The labels are selective. Unlabeled results may still help. A named test can be useful without establishing coverage. These small, mostly Rust samples measure retrieval. They cannot establish repair success or a universally superior algorithm.
- The original executable's MCP structured responses were captured on the same source versions and scored with the same labels and tokenizer. The original comparison includes changes to parsing, search and packing. Compare the other rows to study ranking choices on a shared index. Lexical search uses up to 20 matches. The graph variants share up to three seeds, two-hop exploration and the same evidence schema. They differ in ranking, witness selection and how they pack evidence.
- The reader counts compact JSON with `o200k_base`, including metadata and any handle. Signed handles and temporary worktree IDs vary between runs. This can move a borderline item across a token limit. The runner checks budgets, duplicate evidence keys and the existence of every labeled symbol.

## Reproduce

From the repository root, fetch the locked dependencies once. The runner uses offline Cargo metadata to find the packages, copies Rust files under `src` and `tests` into temporary directories, and indexes each project separately. It leaves the registry untouched.

```sh
cargo fetch --locked
cargo run --locked --offline --release --example evaluate
cargo run --locked --offline --release --example evaluate -- --holdout
cargo run --locked --offline --release --example benchmark -- 1000
```

Pass `--details` to write per-task evidence keys to stderr. The historical `Original` row in the recorded reports requires the original responses. To score another capture, pass `--baseline FILE` with a JSON array of `{"query": "...", "tokens": 1200, "answer": {...}}` records containing the structured result for each query and budget. Source excerpts from third-party projects are omitted from the checked-in reports.

On the 50,001-symbol synthetic fixture, the median warm 1,200-token bug query for `shared_util` took [24.0 ms with eager loading](context-eager-windows-x64.json) and [7.3 ms with on-demand loading](context-lazy-windows-x64.json) over seven samples each. On-demand packing stops after four consecutive candidates fail to fit. This bounds the effort spent filling a small remaining budget and may skip shorter items further down the list. The timings exclude process startup and MCP transport.
