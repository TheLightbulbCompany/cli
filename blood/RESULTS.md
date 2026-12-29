# Lightbulb CLI in Blood: results

2026-12-28, macOS 26.2 arm64, one Mac, Blood 0.0.25. An experiment: nothing was released or installed.
Program: `~/lab/blood-cli/bin/lightbulb-blood`. 14,700 lines of Blood, and 363 lines of Rust (`iroh-shim/`) that let Blood call iroh.
Compared with Rust 0.11.3.

**Blood and Rust computers now work together.** iroh stays a dependency, as in the Rust CLI; everything that was ours is in Blood. Blood's
own transport and the bridge the tests needed for it are gone.

## 2026-12-29: it is called `bloodline`, 0.12.0

| | Rust suites, Blood | Rust suites, Rust | `blood test` |
| --- | --- | --- | --- |
| Mac (arm64) | 534 of 534 | | 59 of 59 |
| Windows x64 (`windows-latest`) | 550 of 550, 5 of them only by itself | 550 of 550 | 59 of 59 |
| Windows ARM64 (`windows-11-arm`) | 550 of 550 | 550 of 550, 3 of them only by itself | 59 of 59 |

- Windows: run 52569779776. "Only by itself": it failed among the others and passed when it was run again alone.
- Four tests are new, `../tests/upgrade.rs`: a computer that Rust 0.11.3 set up gets `bloodline`. The other tests differ only where
  they say the program's name or version: they expect `lightbulb` of the Rust program and `bloodline` of this one.
- Mac: every suite passed with the final program, but not all in one run: six were run again after their names were corrected
  (push_codex, mcp_tools, platform, push_claude, team_cli, upgrade). memory_store failed once in a test of the Rust library that looks for `yyy` in a text with
  a random key, which had it; it passed after.
- `net-e2e.sh`, Rust 0.11.3 with `bloodline`: 31 of 31, both ways round.
- `bloodline.exe` is 11.1 MB for x64 and 9.8 MB for ARM64.

### After the security review, the same day

| | Rust suites, Blood | Rust suites, Rust | `blood test` |
| --- | --- | --- | --- |
| Mac (arm64) | 539 of 539 | | 63 of 63 |
| Windows x64 | 554 of 554 | 554 of 554 | 63 of 63 |
| Windows ARM64 | 554 of 554 | 554 of 554 | 63 of 63 |

- Windows: run 52590935411 (one `workers` test on x64 passed only when run again by itself), which also keeps the release build of each processor (`bloodline-windows-<arch>-release-unsigned`); the
  test build is `TEST-ONLY-...`.
- New: `../tests/named_agent.rs` (4; the Rust program has nothing to try there, so its 4 say nothing) and, on the Mac,
  the version check of an update.
- Mac: all in one run, with the final program.
- `net-e2e.sh`, Rust 0.11.3 with `bloodline`: 31 of 31, both ways round, and 35 of 35 through a relay.
- Fixed: dates and hop counts from a teammate that stopped the service; test settings in another case on Windows; a test build that could go out
  as the release; Ed25519 is now the Rust version's own library; one farewell at a time for a removed member; roster entries,
  repeated JSON keys and letters that the two programs read differently; the Mac's update looks at the version it got.
- Agents nobody knows: `../docs/any-agent.md`.

### Linux, the same day

| | Rust suites, Blood | Rust suites, Rust | `blood test` |
| --- | --- | --- | --- |
| Linux x86-64 (`ubuntu-24.04`) | 523 of 523 | 523 of 523 | 64 of 64 |
| Linux ARM64 (`ubuntu-24.04-arm`) | 523 of 523 | 523 of 523 | 64 of 64 |
| Mac (arm64) | 543 of 543 | | 64 of 64 |
| Windows x64 | 555 of 555 | 554 of 555 | 64 of 64 |
| Windows ARM64 | 555 of 555, 1 only by itself | 555 of 555, 1 only by itself | 64 of 64 |

- Linux: run 52603446865, none only by itself. It keeps the release build of each processor (`bloodline-linux-<arch>-release-unsigned`:
  11.1 MB, and 9.7 MB for ARM64). Windows: run 52603447173, the same code;
  the Rust program failed `a_late_stop_answer_still_nudges` there, and 3 of its passes on x64 were only by itself. Mac: the count now has
  the 3 tests of identity_ipc.
- The release program starts on Alpine 3, CentOS 7 and Debian 9. The service runs on the oldest x86-64 processor and on an ARM64 one
  without the newer instructions (both by qemu).
- New: a relay test behind an HTTP proxy, where only the proxy knows the relay's name (`../tests/relay.rs`). On Linux both programs pass it
  once more with every UDP packet dropped. And Rust 0.11.3's own `lightbulb update` to `bloodline` (`../tests/upgrade.rs`).
- Different on Linux, as in the Rust version: no background service (`daemon --install` says so), no approval dialog, no automatic update.
- Changed for Linux in the tests: `named_agent.rs` stops its service itself, and calls Linux's `script` its way.

What follows is from the day before, under the old name.

## Every suite: 530 of 530

The repo's own Rust tests, one final binary, no bridge. No assertion differs from the repo; the tests are changed only to start the program
that `LIGHTBULB_TEST_BIN` names. "Real" leaves out tests that also pass with `/usr/bin/false` as the program, so prove nothing about Blood.

| Suite | Blood | Real evidence | Note |
| --- | --- | --- | --- |
| sessions_ipc | 22/22 | 22 |  |
| mail_ipc | 10/10 | 10 |  |
| hooks | 43/43 | 42 |  |
| daemon_ipc | 7/7 | 6 |  |
| capture | 20/20 | 15 |  |
| cli | 78/78 | 77 |  |
| push_claude | 3/3 | 3 |  |
| push_codex | 4/4 | 4 |  |
| update | 8/8 | 8 |  |
| socket_owner | 6/6 | 6 |  |
| memory_tools | 13/13 | 13 |  |
| memory_store | 24/24 | 0 | tests the Rust library only |
| mcp_tools | 34/34 | 33 |  |
| workers | 62/62 | 61 |  |
| platform | 2/2 | 0 | reads the Rust source only |
| directory | 12/12 | 12 |  |
| memory_sync | 13/13 | 11 |  |
| envelope | 21/21 | 21 |  |
| holds | 18/18 | 9 |  |
| join | 39/39 | 38 |  |
| net_two | 19/19 | 19 | was 18: the test that accepts only iroh now passes |
| files_net | 10/10 | 10 |  |
| relay | 8/8 | 6 | was 2 |
| spark | 24/24 | 24 |  |
| team_cli | 14/14 | 14 |  |
| code | 4/4 | 4 | was 0 |
| dialog | 3/3 | 0 | tests the Rust library only |
| envelope_sig | 7/7 | 7 |  |
| pipe_node | 2/2 | 2 |  |
| **Total** | **530/530** | **477** | before iroh: 519, 466 |

- **mail_ipc**: a client that hung up just as mail came could lose it. A real bug: Rust looks again right before it takes the mail, Blood did
  not. Fixed; the test passed 25 of 25 after.
- **relay**: one test reaches the iroh project's public relays, as it does for Rust.
- **Not run**: identity_ipc (tests the Rust library's Keychain code), embed_model, embed_model_load, perf, bench_ops, service, daemon_windows.
- `blood test`: 52 of 52 in the shared folder, 7 of them from the Windows files another lane is writing there. `blood lint`, without those
  files: no errors, 51 warnings, 47 pieces of advice.

## Windows

GitHub's `windows-latest` (x64), run 52410492325, both programs on one machine: the Rust suites pass **546 of 546 with Blood and 546 of 546 with
Rust**, `blood test` 59 of 59. No test was changed for it. The first full run was 466 of 546; what was wrong, the count of each suite and what is
still untried are in `WINDOWS.md`. The Mac was run again with these fixes: 530 of 530, `blood test` 59 of 59; after the last one (a stopped OpenCode worker) only workers, capture and daemon_ipc, all passing. `lightbulb.exe` is 11.1 MB (SQLite is
in it there), `lightbulbw.exe` 0.4 MB.

## Real programs together

Two or three services in temp homes on this Mac. "Mixed" is the Rust debug build on one side and Blood on the other, both ways round.

| Script | Blood and Blood | Mixed, both ways | What |
| --- | --- | --- | --- |
| `net-e2e.sh` | 31/31 | 31/31, 31/31 | join by code and by line, send, reply, receipts, a 9 MB file, memory sync, offline and back, removal, leaving |
| `E2E_RELAY=1 net-e2e.sh` | 35/35 | 35/35, 35/35 | the same with no direct connection: iroh's own test relay carries everything, stops and comes back |
| `v6-e2e.sh` | 3/3 | 3/3, 3/3 | they know one IPv6 address and nothing else |
| `lan-e2e.sh` | 3/3 | 3/3, 3/3 | they forgot each other's addresses and meet by mDNS |
| `worker-e2e.sh` | 10/10 | not run | a worker while the service stops, dies and comes back |

`tips.py` compares what 104 mistyped command lines print: 103 are the same, "tip:" lines included. The other is `ask-person` (Windows'
hidden dialog command) with words after it: both refuse it with exit 2, in different words.

`final.sh` runs the suites again. `iroh-shim/build.sh` has to run before the first `blood build`; it needs the Rust compiler.

## Size, speed, memory

| | Rust 0.11.3 release | Rust, small build settings | Blood before, own transport | **Blood now, with iroh** |
| --- | --- | --- | --- | --- |
| Program | 30.5 MB | 12.7 MB | 4.2 MB | **6.8 MB** |
| Same, gzip -9 | 10.8 MB | 6.1 MB | 2.2 MB | **3.9 MB** |
| One hook run, middle of 150 | 6.4 ms | 6.3 ms | 3.9 ms | **5.1 ms** |
| One hook run, 90th percentile | 7.6 ms | 7.4 ms | 4.9 ms | **5.5 ms** |
| Peak memory of a hook run | 2.9 MB | 2.5 MB | 1.3 MB | **1.9 MB** |
| `version`, middle of 150 | 5.2 ms | 5.2 ms | 2.8 ms | **4.3 ms** |
| Idle service, memory footprint | 8.7 MB | not measured | 3.1 MB | **8.3 MB** |
| Idle service, resident size | 26.3 MB | not measured | 5.2 MB | **18.2 MB** |

- Only the last column was measured now. The others are from earlier today under another load, so small differences in time mean little.
- 6.8 MB is Blood and the static library both built for size (`--opt z`). The release flavour (`release.sh`) is the same size.
- Idle memory is now about the Rust program's: most of it is iroh.

## The Keychain

- `release.sh OUT` makes the build people would get: key in the login Keychain, https relays only, the full cost for a code's key, and none of
  the settings that only tests use. **It was built and measured, never run**: it would write to the login Keychain.
- The Keychain code was tested by `keychain-test.sh` against a keychain file made for it and deleted after: a new key, the same key at the next
  start, an old key file that moves in once, and a different key file that is refused. The account's list of keychains was the same before and after.
- A Keychain item trusts the signature of the program that made it. This build has no Developer ID signature, so macOS would ask before
  it reads the key a released Rust program stored. Not tried.

## Not there, or never tried

- **Linux**: not on a person's computer, on Muse's, behind a real proxy (or one that signs HTTPS again itself), nor with real agents. **Windows**: not on a person's PC, nor with real agents (`WINDOWS.md`).
- **Two separate computers, and two home networks.** Hole punching is iroh's own, as in the Rust CLI, but everything ran on one Mac.
- A real Claude Code, Codex, Cursor, Grok or OpenCode as a worker: only the tests' stand-ins.
- Real launchd, a real signed download, the memory model download, real approval dialogs, the automatic update from end to end.

## Before any real use

- Use `release.sh` (Windows: `build-windows.ps1 -Release`, into `out-release`). Both stop unless the finished program is a release; a test build
  says `TEST BUILD: not for people` at `--version`. The default build listens to the tests' settings, one of which names the program a worker runs.
- A review of the C interface in `iroh-shim/` and of the admission rules as ported. Blood itself is pre-alpha.
- The linker warns that some objects of the static library are for macOS 26 while the program is linked for 15. It was only run on 26.2.
