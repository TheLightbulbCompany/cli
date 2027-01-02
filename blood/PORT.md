# Lightbulb CLI in Blood: port rules (read first)

Goal (the owner's words): "build a version of the lightbulb cli, memory aspects, every aspect
completely in blood lang and test it in a new worktree". This worktree is that worktree.
The Rust in `../src` is the spec. Port behaviour exactly: same commands, flags, output text,
exit codes, JSON socket protocol (`../docs/socket.md`), `state.db` schema, config, hook and MCP
behaviour. A test version: nothing is released, pushed or installed.

## Layout
- One Blood package in `blood/` (this folder), one file per concern, named after the Rust module.
- Start from the working hook slice in `~/lab/blood-cli/lightbulb-blood/` (copy it in).
- Blood reference: `~/.blood/default/share/skill/` (SKILL.md, references/, std.sig, pkg.sig),
  `~/.blood/bin/blood guide <topic>`, package sources in `~/lab/blood-cli/ref/blood/pkg/`.

## Decisions
- macOS first. Windows and Linux are ported too and tested on GitHub's machines: `WINDOWS.md`, `../.github/workflows/blood-linux.yml`.
- Linux: `build-linux.sh` makes one static program for each processor (musl, any x86-64 or ARM64, SQLite built in), so it runs
  wherever the Rust releases do; `linux-runs.sh` tries that.
- SQLite: on a Mac the system `libsqlite3` through FFI (has FTS5; Blood's `bsqlite` does not).
- Networking: iroh stays a dependency, as in the Rust CLI. `iroh-shim/` is a small Rust static library with a C interface
  over it; frames, roster, admission and every other rule are in Blood. Same protocol as the Rust CLI. (Owner, 2026-12-28;
  before that it was an own transport over TCP.)
- Lazy and small: stdlib and Blood packages first, no speculative abstraction.

- The program is `bloodline` (owner, 2026-12-29); the Rust one stays `lightbulb`, and so does everything a team or a computer
  already has: `~/.lightbulb/connect`, the Keychain entry, the launchd job (Spark's `lightbulb` writes its own again otherwise), the protocol and invites, `LIGHTBULB_*`, `/tmp/lightbulb-<uid>` and the
  pipe names, `~/lightbulb-work`. `setup` takes over from `lightbulb` and keeps that command: `../tests/upgrade.rs`.
  In the tests `named()` (`../tests/common/name.rs`) gives a text as the program under test says it.

## Testing
The Rust suite in `../tests` is the acceptance test: it drives the real program from outside.
Point it at the Blood binary with `LIGHTBULB_TEST_BIN=/path` (patch `tests/*` so
`env!("CARGO_BIN_EXE_lightbulb")` is only the fallback). Use
`CARGO_TARGET_DIR=~/lab/blood-cli/target-tests`, `-j 4`. Record what passes with the Rust binary
first (baseline), then report the Blood binary against it, per file, with real numbers.
Never weaken or delete a test to make it pass; list what cannot pass and why.
Tests that only exercise the Rust library (no spawned program) are not evidence about Blood.

## Safety (the owner's real Lightbulb is running on this Mac)
- Only ever run with a temp `LIGHTBULB_CONNECT_HOME` and temp `HOME`, and
  `LIGHTBULB_CONNECT_NO_LAUNCHCTL=1`. Never touch `~/.lightbulb`, `~/.claude`, `~/.codex`,
  `~/.cursor`, the login Keychain, or launchd. The Blood binary keeps its identity key in a
  file while `mode.blood` says `DEBUG` (as the Rust debug build does). One made by `release.sh` uses the Keychain:
  never run it against a temp home.
- A `hook` or CLI run that finds no service may start one: make sure it is in a temp home, and
  stop only processes you started, by pid.
- Never run a release Rust `lightbulb` against a temp home (it adds Keychain entries).
- No git push, no PR, no commit to any other branch. 16 GB shared machine, ~15 GB disk free:
  at most one cargo and one blood build at a time per agent; delete your own temp files.
