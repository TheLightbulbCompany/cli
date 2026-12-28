# Memory and MCP lane

Written 2026-12-28. Blood 0.0.25, macOS on Apple silicon only.

## What is here

| File | What | Rust source |
| --- | --- | --- |
| `embed.blood` | the potion-base-8M model: tokenizer, weights, vectors | `embed_model.rs`, and the parts of the `model2vec-rs` and `tokenizers` crates it uses |
| `unidata.blood` | generated character table for the tokenizer (`~/lab/blood-cli/genuni.py`) | the `tokenizers` crate's Unicode tables |
| `memory.blood` | signed entries, search, ranking, turns search, the page | `memory.rs`, `search_turns` and `excerpt` of `capture.rs` |
| `memory_ops.blood` | every `memory.*` socket operation | `daemon/ipc.rs` |
| `mcp.blood` | the stdio server and all nine tools | `mcp.rs`, `owner` of `agents/source.rs`, the used part of `rmcp` |
| `toolsjson.blood` | copy of `src/mcp/tools.json`; copy it again when that changes | |

Small edits elsewhere: `ops.blood` (sends `memory.*` on), `daemon.blood` (the model, an `Embed` job, a pass each minute), `capture.blood` (a new
turn starts a pass), `main.blood` (`mcp`).

## Suites

Passed/total. "Real" leaves out tests that also pass with `LIGHTBULB_TEST_BIN=/usr/bin/false`.

| Suite | Rust | Blood | Real | Note |
| --- | --- | --- | --- | --- |
| memory_tools | 13/13 | 13/13 | 13 | |
| mcp_tools | 34/34 | 34/34 | 33 | 9 of them need the network lane's code, which is in the build |
| hooks | 43/43 | 43/43 | 42 | was 34 |
| cli | 78/78 | 77/78 | 76 | was 65; `folder_off_hides_sessions_after_reload` fails on `lan = false` (network lane) |
| embed_model, the one test that starts the service | not run | 1/1 | 1 | ignored by default; run with a local copy of the model, nothing downloaded |
| memory_sync | 13/13 | 9/13 | not checked | network lane; the 4 failures are timeouts of a teammate the test plays itself |
| memory_store | 24 (29 with the model) | - | 0 | calls the Rust library only |
| embed_model (the rest), embed_model_load | 3 (4 with the model) | - | 0 | calls the Rust library only |

The Rust column for memory_tools, mcp_tools, hooks, cli and memory_sync is the earlier baseline in `STATUS.md`, not run again.

`blood test`: 42 of 42 for the whole package at the time. The `memory_store` cases are written again as Blood tests in `memory.blood`, except
two: the rebuild of an old search index, and search in a copied database.

## Compared with the Rust debug build, side by side

- **Vectors**: 328 texts (words, 150 strings of random Unicode, Chinese, Korean, Arabic, emoji, special tokens, one longer than the model reads):
  all 328 have the same bits.
- **Recall**: one state folder written by Rust (120 facts with replaced, contested and forgotten ones, 120 turns), opened by each. About 700
  answers (76 questions three ways, start pages, list, show, export, share, forget, refusals) are the same, with the model, with half the vectors
  missing, and without a model. Four `neighbours` answers differ in order: they tie on ids made during the run, and two Rust runs differ in the
  same four.
- **MCP**: 26 raw conversations (six versions asked for, bad input, calls before `initialize`, cancelled calls, hanging up with a call
  running, the newer way with no `initialize`) give the same answers. Keys inside an answer are sorted, so the bytes are not the same.

## For the network lane

Used by `memsync.blood` already: `Store.accept_memory`, `memory_since`, `memory_heads`, `saw_memory`, `mem_entry_of`, `MemEntry.value`.
`memory_changed(d)` runs after a remember, forget or share, and wakes the network loop. A teammate's entry gets its vector at the next pass, within a
minute, as in Rust.

## Missing or not tried

- The benchmark-only `as_of` option and `bench.*` operations are left out on purpose.
- The hint a tool gives after an update replaced the running program is written, but nothing tests it. It sees a new inode at its own path.
- The real model download, and any real agent talking to the server, were not tried.
- The model's config is read for `normalize` only, and any tokenizer other than this model's kind is refused.
- Windows: see `WINDOWS.md`.
