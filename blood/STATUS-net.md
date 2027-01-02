# Network and team lane: status

Rewritten 2026-12-28, when Blood's own transport was replaced by iroh. Test results are in `RESULTS.md`.

## How it is put together

- **`iroh-shim/`** (Rust, about 400 lines): iroh 1.4.1 behind a small C interface, with the settings the Rust CLI gives it: the member
  key as the endpoint's key, the relays, mDNS, close codes. `iroh-shim/build.sh` makes `vendor/lib/liblightbulb_iroh.a`,
  which has to be there before `blood build`. It decides nothing about teams.
- Endpoints and connections are numbers to Blood. A stream is one end of a Unix socket pair, so Blood waits on it like on
  any other socket. `lb_events` is a socket on which the numbers of new connections arrive.
- **Blood** has the rest:

| File | What |
| --- | --- |
| `wire` | the calls into the shim; length-prefixed frames on a stream |
| `frames` | the JSON frames, checked |
| `net` | links, dialing, the member gate, roster exchange, mail out, receipts |
| `reach` | addresses, relays: the setting, the team's, the default ones |
| `lan` | whether macOS lets this program use the local network |
| `beacon`, `memsync` | presence of sessions; memory sync |
| `receive`, `attach` | mail that comes in; files, each on a stream of the member connection |
| `team`, `words`, `holds` | invites, links, codes, joining, removing, leaving; approvals and dialogs |

## The protocol

The Rust CLI's own, version 1: `lightbulb/1` for members, `lightbulb/join/1` for joining, `lightbulb/code/1` for codes; frames are a
4-byte length and JSON of at most 1 MiB. Encryption, relay fallback, hole punching and IPv6 are iroh's.

## Limits

- iroh's hole punching between two home networks was not tried: there was one Mac. The relay path was, with iroh's own test relay.
- The Rust compiler is needed to build the static library.
- The linker warns that some of the library's objects are for macOS 26 while the program is linked for 15. It was only run on 26.
- `ponytail:` comments in the sources name the known shortcuts.
