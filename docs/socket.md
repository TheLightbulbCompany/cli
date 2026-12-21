# The socket API (version 1)

The Spark app talks to the background service over a local socket. This page is the whole
contract for version 1. The coding tools use the same socket through the `lightbulb` command and
its tool server; the ops here are the ones an app needs.

Every field, limit and error below is read from the code.

## Versioning

- `status` answers `api: 1`. Check it once when you connect.
- `api` changes only on a breaking change: an op or field removed, or its meaning changed.
- Added ops and fields keep `api` at `1`. Ignore fields you do not know.
- `version` (the program) and `protocol` (the wire between computers, see [wire](wire.md)) are
  separate numbers. An app keys on `api`.

## Transport

- macOS and Linux: a Unix socket at `~/.lightbulb/connect/sock`, or `$LIGHTBULB_CONNECT_HOME/sock`.
  Mode `0600`.
- Windows: a named pipe, see [The pipe on Windows](#the-pipe-on-windows).
- One JSON object per line, both ways.
- Request: `{"id": <u64>, "op": "<op>", ...fields}`.
- Answer: `{"id", "ok": true, ...fields}`, or `{"id", "ok": false, "error": "<code>", "reason"?: "<why>"}`. The `id` is yours, echoed back.
- A line that is not a JSON request is answered `{"id": 0, "ok": false, "error": "bad_request"}`.
- A call that waits (`inbox` with `wait_secs`) holds its connection, and so does a connection
  that did `subscribe` (events are written between answers). Open one connection for events, one
  for the long `inbox`, and one for everything else.

### The pipe on Windows

`%USERPROFILE%\.lightbulb\connect\sock`, or `%LIGHTBULB_CONNECT_HOME%\sock`, is a text file that only
this Windows account can read. It holds two lines, with one `\n` between them and nothing after the
second:

1. the name of the pipe: `\\.\pipe\lightbulb-` and 32 digits of `0` to `9` and `a` to `f`;
2. the proof: 32 such digits.

Both are new at each start of the service. The service speaks first: on every connection its first
line is exactly

```
{"event":"hello","proof":"<the proof>"}
```

It answers no request of yours and has no `id`. After it, lines, requests and answers are the same as
on a Unix socket, but for closing (step 6). There is no such line on macOS and Linux.

To connect from Node, every time:

1. Read `sock`. No file: the service is not running.
2. Check that the text has exactly the form above. Any other name could open a file or another
   computer. If it has not, stop.
3. `net.connect(name)`, and start a timer of 2 s for this step and the next together. Node's own wait
   for a busy pipe is up to 30 s. `ENOENT`: the service is not running; it removes `sock` when it
   stops, and leaves it behind when it crashes.
4. Write nothing yet. Read up to the first `\n`, and compare that line with the one above, holding the
   proof from `sock`. Another line, the end of the connection, or 2 s without a whole line: destroy the
   connection, and take the service as not running.
5. Write your requests. Keep what came after the first `\n`: it belongs to the next line.
6. Do not call `end()` before you have read every answer you want. A Windows pipe cannot be closed
   one way only: Node closes it whole about 50 ms after `end()`, and a later answer is lost.

`tests/fixtures/pipe-client.mjs` does just this.

Why the proof: only the account that runs the service can open its pipe. Another account, an
administrator's included, gets error 5 (access denied), and so does every connection over the network,
from the same computer too (`\\localhost\pipe\...`). But after a crash, another account could make a
pipe of the old name. It cannot read `sock`, so it cannot greet with the proof, and a client that
writes nothing before step 5 gives it nothing. Do not skip step 4: Node lets the other end of a pipe
act as your account once it has read a byte from you, if that end may act for others at all, as
Windows' services may. The `lightbulb` command checks the proof too, and that its own account owns the
pipe.

### Errors

| `error` | Meaning |
|---|---|
| `unknown_op` | no such op |
| `bad_request` | a missing or malformed field, or a refusal; `reason` says which (below) |
| `not_found` | the thing asked about is not there (an unknown receipt, session or invite) |
| `unsupported` | a `kind` that does not exist, or an assign or result sent with network workers off by a non-Spark |
| `internal` | the service failed; with `reason: "file_gone"` see [Files](#files) |
| `not_member` | this computer, or the address's member prefix, is not in the team |
| `founder` | `team.remove` of the team founder |

`bad_request` reasons: `not_a_person`, `not_owner` (you may not act as that address),
`bad_address` (a `to` that is not one address; groups are refused), `bad_file` (with `file`, the
path that could not be staged), `owned_by_live_process` (a coding-session register).

## Who counts as a person

Some ops are for a person only. The service finds the process on the other end of the socket and
walks up its parents to pid 1. The caller is a person when no process on the way is an agent.
It fails closed: a lookup that fails, or a caller whose pid the system will not give, is not a
person. The limit: a program an agent detached from itself (its parent is pid 1) counts as a person.

On Windows there is no pid 1, and a process keeps the pid of a parent that has exited. There the
walk ends, with nothing more to find, at a parent that

- has exited, or whose pid now belongs to a process that started later than its child, or
- may not be opened and runs in session 0, where Windows keeps its services.

Two things are no person there, whoever started them:

- a Git Bash (MSYS, Cygwin) program whose parent has exited, or is a service that may not be opened.
  These programs replace one another as they start, so what is missing may have been below an agent.
  Git Bash's own window is like that: a person there uses PowerShell.
- anything started through WSL: by `wsl.exe`, `wslg.exe`, `wslhost.exe`, `wslrelay.exe`, the
  `bash.exe` in System32, or a distribution's launcher from the Store.

Any other failure is no person, as above: a parent that may not be opened in a person's own
session, for one. So is a caller that has exited since it connected, even if another process holds its
connection. The limit is the same: a program whose agent has exited, or that stands below any
process that has, counts as a person.

The Spark app process is a person: it has no agent above it. These executables are agents
(`caller::classify`), found by file name or install path:

- `claude`, `claude.exe`, anything under `/claude/versions/`
- `codex`, `codex-command-runner`, `codex-app-server…`, `codex-exec-server…`,
  `codex-code-mode…`, any name that starts with `codex-x86_64` or `codex-aarch64` (its
  downloads, and what winget installs), anything under `/app-server-daemon/`
- `cursor-agent`, and `node` under `/cursor-agent/` or `/cursor-cli/`
- `grok`, `grok-native`, `grok-thin`, any name that starts with `grok-macos-`, `grok-linux-` or
  `grok-windows-`, and `grok-` or `agent-host-` before a version (`grok-1.0.67`)
- `opencode`, `opencode.exe`, `opencode2`, `opencode-pty`
- `spark-agent`
- `node` under `/claude-agent-sdk/` (the Agent SDK's bundled CLI)

On Windows the same names count with `.exe`, in any case (`CLAUDE.EXE`), and with anything after
`.exe` (`claude.exe.old.1`, as a program that updates itself is renamed). `/` in the folders above
stands for `\` too. Two more are agents there: `agent.exe` and `gork.exe` under `\.grok\bin\`.

So Spark must run every shell command its brains start under an executable named `spark-agent`
(`spark-agent.exe` on Windows).
Its Claude brain's process is caught by the Agent SDK rule, and its Codex brain by the `codex`
names. Check the real process names of both against `caller::classify` when they change.
`op: "person"` answers `{person: true|false}` for the connection you ask on.

Person-only ops: `register`, reading `<me>/spark`'s inbox (`inbox`, `end`), `send` as
`<me>/spark` or `<me>/terminal`, `send` with `files`, `team.remove`, `team.invite_cancel`,
`mark_read` for `<me>/spark`, `shutdown`, `reload`. An agent that tries one gets `bad_request` with
`reason: "not_a_person"`, except:

- `inbox` and `mark_read` on `spark`, and a `send` as `spark` (short or full) or as a bare
  `terminal`: `not_owner`.
- `end` on `<me>/spark`: `{ended: false}`, no error.

## Setup and updates

Spark does this by itself on every Mac that has a coding tool.

1. Run the bundled `lightbulb service start`. It installs the canonical copy
   (`~/.lightbulb/connect/bin/lightbulb`) unless a newer one is there, and starts the service.
   It never edits a coding tool's settings. Exit 0 when the installed version answers, 1 when
   not. It needs a person: run from an agent it refuses and changes nothing.
2. Then run the bundled `lightbulb setup --no-downgrade [--verbose]`.
   - It asks nothing and reads no input.
   - It never downloads the memory model and never changes the person's choice about it
     (`memory_model`), also when a newer installed copy does the wiring. A person who wants the
     model runs `lightbulb setup`. The service's own setup after an update downloads it only for a
     person who chose it that way.
   - A newer installed copy is kept, and that copy does the wiring. Otherwise the bundled copy is
     installed first.
   - Exit 0: the agents are wired and the service runs. Exit 1: an agent ended with hooks but
     no tools, or the service that answers is not the installed version.
   - It installs the canonical copy and, on macOS, the login job.
3. After a Spark update, run step 2 again. It replaces the installed copy only when the bundled
   one is newer.

A copy of `lightbulb` inside Spark.app never updates itself: `auto_update` acts only when the
running binary is the canonical one. A person's own install keeps its daily update.

## Ops

All fields are in the request body next to `op` and `id`.

| Op | Request | Answer | Person only |
|---|---|---|---|
| `status` | `{}` | `{version, api, protocol, member_key_short, team: {id, name}, sessions, peers: {online, direct, total}, relay, port, lan, needs_update: [string], dropped}` | no |
| `person` | `{}` | `{person}` | no |
| `register` | `{app: "spark"}` | `{key: "<me>/spark"}` | yes |
| `end` | `{key: "<me>/spark"}` | `{ended: bool}` | yes (for this key) |
| `subscribe` | `{}` | `{}`, then event lines | no |
| `team.get` | `{}` | `{team_id, name, members: [{key, short, name, computer, person_id, role, admitted_at, by?, online}], live_invites: [invite_id], heads, removed}` | no |
| `team.invite` | `{mode?: "reusable"\|"new"\|"once", ttl_s?}` | `{ticket, line, app_link, link, invite_id, expires_at, replaced, mode, code?, code_secs?}` | an agent needs its person's click |
| `team.invite_cancel` | `{invite_id}` | `{}` | yes |
| `team.join` | `{ticket \| code, name?}` | `{state: "admitted"\|"waiting"\|"refused", reason?, team, online}` | no |
| `team.remove` | `{member: <name or key>}` | `{name, line}` | yes |
| `sessions` | `{handle?, headless?}` | `{sessions: [...], ended: [...]}` for this computer; with `handle`, `{sessions: [one]}` or `not_found` | no |
| `directory` | `{query?}` | `{sessions: [...]}` for this computer and teammates | no |
| `send` | see below | `{receipt}` | see below |
| `receipt` | `{from, request_id}` | `{receipt, kind}`; `not_found` if unknown | no |
| `inbox` | `{key: "spark", wait_secs?, files_to?}` | `{messages: [record]}` | yes for `spark` |
| `mark_read` | `{key: "<me>/spark"}` | `{}` | yes for `spark` |
| `unread` | `{key: "<me>/spark"}` | `{unread: n}`; takes nothing | no |

`status.team` is the solo network's own id and name when this computer has no teammates.
`status.needs_update` lists teammates on a newer protocol, such as
`mac needs an update (protocol 2, yours 1)`.

### register and end

`register {app: "spark"}` makes this computer's Spark address, `<me>/spark`. Any other `app` is
`bad_request`. A teammate's request is refused `no_worker` until you register. Call it every time
Spark starts; it is safe to repeat. `end {key: "<me>/spark"}` takes the address down again, so
requests are refused `no_worker` until the next `register` or the next `inbox {key: "spark"}`: reading
the inbox registers the address too, so stop the inbox loop before you call `end`.

Nothing else ends the address. While Spark is closed without an `end`, requests are still `stored`
and wait for it; the asker hears `timed_out` at the deadline. Call `end` on quit only if teammates
should be told `no_worker` instead.

### Teams

- `team.invite`: a person gets the mode they ask for; `reusable` (default) reprints this
  computer's live 7-day link, `new` mints a link and ends every earlier link of this computer, and
  `once` mints a link for one join. A person (Spark) is not asked anything.
- An agent's `team.invite` first asks its person in a dialog on this computer: `<agent> wants to
  invite someone to your team.`, with Don't invite (the default) and Invite. Invite gives it a `once`
  link whatever it asked for, and its person is told when it is used. Don't invite, no answer in 10
  minutes, a second ask while one is on screen, or no dialog (Linux, no screen) is refused
  `not_a_person`: nothing is made, and no live link is shown.
- `team.get`'s `live_invites` are the `invite_id`s of this computer's invites that still work: not
  used, ended or expired. Never the links. The four-word code of a `once` invite is that same invite:
  whichever is used first, the code or the link, ends both. The code of a `reusable` or `new` invite
  has a one-time invite of its own, so there can be an id you did not get from `team.invite`; look
  for yours.
- Every invite's ticket can say who it is from: `inviter_name`, the name the inviter goes by in its
  team, cleaned and at most 40 characters. To read it before joining, take the part of the link after
  `#` (or after `lightbulb://join/`), decode it as base64url without padding, and parse the JSON. It
  may be missing: show the invite without a name. It is not signed and anyone can write any name
  there, so only show it, as plain text, and clean and cut it again yourself. A four-word code holds
  no name: the ticket it stands for does, but `team.join {code}` does not return it.
- `team.invite {name}` (optional, a person only) is the name you go by in the team, and so the
  `inviter_name`. It takes the same names as `team.join`: trimmed, 1 to 64 characters, all of them
  ones a dialog can show; anything else is refused `bad_name` and no invite is made. It is used while
  you are alone in your team, and invites you already sent keep working. Once someone else is in the
  team your name stays as it is, and `name` changes nothing. Without `name` you go by your account
  name on this computer. An agent's `name` is ignored.
- `mode: "once"` answers `invite_id` and `expires_at`: a once link lasts 24 hours.
- `ttl_s` (seconds, above 0) is the longest the link you get may still last. A new link lasts that
  long, or as long as its kind does if that is shorter (7 days, 24 hours for `once`). A live
  `reusable` link that lasts longer is not reprinted: a new one is made and ends it. Asked again
  with the same `ttl_s`, it is the same link until it is over. Spark asks for `reusable` with
  `ttl_s: 86400`: one link for everyone it is sent to, for a day.
- `code` and `code_secs` (a four-word code and its seconds left) are added when a code invite
  could be served.
- `team.invite_cancel {invite_id}` is for a person. It takes the id of a `once` invite or of a
  `reusable` one. It ends all of this computer's live links, not only that one, and leaves no live
  link behind. It answers `not_found` for an id that is used, ended, expired or unknown. A
  cancelled link can still work through the team founder's computer until the cancel reaches it.
- `team.remove` ends a member's access, and with it the right to ask this team's Sparks. It mints a
  new link (`line`) because every live link ended.
- `team.join` on macOS and Windows asks the person in a dialog when an agent runs it, with Don't join
  (the default) and Join; a person (Spark) is not asked. The answer comes once the person has
  pressed a button, up to 10 minutes later. Don't join, or closing the dialog, is `state: "refused"`
  with `reason: "person_said_no"`; no answer in time, or no dialog (no screen, as over SSH), is
  `reason: "needs_a_person"`. Either way nothing is joined and no other computer was asked.

### Sessions and directory

`sessions` answers this computer's coding sessions:
`{key, provider, conversation, cwd, title, doing, status, tier, handle, repo?, branch?, ...}` with
`status` one of `live`, `waiting`, `idle`, `gone`, and `tier` one of `push`, `next_step`, `pull`.
`ended` holds sessions that ended in the last day, with `reason`, `ended_at` and `resume`.

`directory` also covers teammates:
`{session_id, person, person_id, person_verified, computer, agent, folder, cwd, repo, branch, status, doing, title, tier, online, seen_at?}`
with `status` one of `busy`, `idle`, `waiting`, `ended`. `query` matches any of those fields, any
case. Spark addresses are not listed; the only way to learn a teammate has no Spark is a `no_worker`
receipt.

## Sending

`send` is one op with several shapes. Every shape needs `from`, `text` and `request_id`; the
answer is `{receipt}`.

- `from`: `spark` (this computer's Spark address) or `terminal` (a person's). A bare name is
  this computer's. Sending as either is for a person only.
- `request_id`: `[A-Za-z0-9._-]{1,128}`, new for each message. Sending the same `request_id` with
  the same text and recipient again returns its receipt and sends nothing. The same `request_id`
  with other text or another recipient is refused `request_id_reused`.
- `text`: at most 65 536 bytes (more is refused `too_long`).
- `wait: true`: if the message is queued for an online teammate, wait up to 5 seconds for it to
  move on before answering.
- `to` is one address: `<short>/spark`, `<short>/<provider>:<conversation>` (a session key from
  `sessions` or `directory`), or `<short>/<name>`. `send` does not look up handles such as
  `claude-5`; resolve one with `sessions {handle}` first. A teammate's `<short>` is `team.get`'s
  `short`.

| Shape | Fields | Notes |
|---|---|---|
| ask a Spark | `from: "spark"`, `to: "<short>/spark"`, `kind: "assign"`, `done_when` (1 to 4096 characters), `deadline_s?` (whole seconds, 1 to 14400, default 3600), `repo?`, `branch?` (each at most 256 characters), `files?` | `deadline_s` outside the range is `bad_request`; it is never clamped |
| answer | `from: "spark"`, `reply_to: "<assign request_id>"`, `kind: "result"`, `status: "done"\|"failed"\|"cancelled"`, `reason?` (`timed_out`, `stopped` or `error`, only with `failed`), `files?` | goes back to the asker; `to` may be left out |
| progress | `from: "spark"`, `reply_to`, `kind: "progress"`, `text` 1 to 500 characters | see Progress |
| cancel | `from: "spark"`, `to: "<short>/spark"`, `reply_to: "<assign request_id>"`, `kind: "cancel"` | only the asker may cancel its own assign. Send `to`, as the assign had it |
| to a coding session | `from: "terminal"` or `"spark"`, `to`, `text`, `reply_to?` | text only; `files` is refused `unsupported` |

A plain message (no `kind`) answering an assign sent to you is turned into its `result`. A plain
message to a Spark address is refused `policy`, with one exception: an answer, with `reply_to`, to a
message that Spark itself sent to that same sender. So when Spark writes to a coding session, here or
on a teammate's computer, the session's answer arrives in Spark's inbox as `kind: "message"`, with
`reply_to_request` set to Spark's `request_id`. It starts no work. A `kind` that does
not exist is `unsupported`.

### Receipt

```
{request_id, state, reason?, where?, limit?, result?, thread?, person?, online?, until?, tier?, ended?, harness?, spark?}
```

`state` is `queued`, `stored`, `delivered`, `read`, `refused` or `expired` (a coding
session's worker may also read `held`; a Spark request never does). States only move forward.

- `queued`: waiting to reach a teammate's computer; `until` is when it is given up (a day after
  sending, then `expired`). `online` says whether that computer is connected now.
- `stored`: the teammate's computer accepted it. For a Spark request that is at once, if a Spark is
  registered there.
- `delivered`: its Spark took it out of its inbox.
- `read`: its Spark called `mark_read`. The sender's receipt then reads `read`.
- `refused` with a `reason`; `expired`: it could not be delivered (or its files could not be fetched).
- `where` is `recipient` or `mailbox` for this computer, and the teammate's computer name for a
  teammate. `person` is who it went to (`you` for your own computers). `result` names the
  answer that closed an assign: `{request_id, status}`. It is the oldest one: after a timeout it
  stays `failed`, even when the real result arrives later.

A Spark request is never `held` and never refused `declined`. Any approval happens inside the
receiving Spark.

Refusal reasons Spark must put into words:

| Reason | Meaning |
|---|---|
| `no_worker` | that teammate's Spark never registered, or ended its address (a closed Spark does not give this: the request waits) |
| `policy` | a plain message went to a Spark address and does not answer a message that Spark sent to its sender; or a `progress`, `result` or `cancel` that does not answer a request between those two Sparks |
| `unsupported` | files to a recipient that is not a Spark, files on anything but an assign or result, more than 10 files, a bad file ref, or a kind or message the receiver does not take |
| `busy` | their file store is full (2 GiB), or this member already holds 1 GiB of it |
| `loop` | too many messages (see Limits). `limit` says `rate` or `hops` |
| `bad_request` | the receiver found the message malformed, such as a progress with no text |
| `bad_request_id` | the `request_id` has a bad shape (nothing was stored) |
| `no_recipient` | no `to`, and `reply_to` is unknown (nothing was stored) |
| `too_long` | text over 65 536 bytes |
| `request_id_reused` | the `request_id` went to another text or recipient |
| `cancelled` | the asker cancelled it |
| `not_member` | that computer is not in your team |

A request that is refused at once (`bad_request_id`, `no_recipient`, `request_id_reused`) is
returned without being stored: a `receipt` call for it answers `not_found`. After any refusal,
use a new `request_id`.

### Limits

- Rate: at most 12 messages in 10 minutes to one recipient address. The 13th is refused `loop` with
  `limit: "rate"`. The sending computer counts per sender address; the receiving one counts per
  member, so a person's Spark and their coding sessions share the 12 there. Progress lines count.
  Exempt on both sides: the first `result` to an assign, and the asker's first `cancel` of it, so
  neither an answer nor a stop can be crowded out.
- Hops: each agent reply in a chain is one hop. A message at hop 20 is refused `loop` with
  `limit: "hops"`, so 19 agent replies get through. Exempt on both sides: the asker's first
  `cancel` of an assign. Progress lines do not add a hop. A person's
  message (`terminal`) restarts at 0. A Spark message from the app is not a person's, so a chain
  of Spark answers counts.
- A message is at most 65 536 bytes. A progress line is at most 500 characters.

## Receiving

`inbox {key: "spark", wait_secs?: 0..600, files_to?: "<absolute directory>"}` returns every
waiting message and marks each `delivered`. Hold one call open with `wait_secs: 600`, and call it
again when it returns. New mail for `spark` raises no event. If your connection hangs up while the
call waits, or while files are copied, nothing is taken: the same messages (the same `id`s) come with
the next call, and a file may then be in `files_to` twice.

A message is taken just before the answer is written. So:

- Save what you got before you act on it.
- Ignore a message whose `id` you already have.
- If your connection broke during a call, or after a restart, call `receipt` for every request you are
  still waiting on: an answer that was on its way to you then is not sent again.

`files_to` must be an absolute path to an existing directory. A bare `spark` is this computer's
`<me>/spark`.

### Inbox record

```
{id, request_id, thread, from, to, kind, hops, text, framed, sent_at, label, person,
 person_verified, computer, reply_to, reply_to_request, status, reason, done_when, deadline_at,
 files?: [{sha256, name, size, path}]}
```

- `kind` is `assign`, `result`, `progress`, `cancel`, or `message`.
- `request_id` is the sender's. `reply_to` is a **message id**. `reply_to_request` is the
  `request_id` of the message being answered, which is what Spark matches on. It is null when
  the parent is unknown.
- `text` is exactly what was sent. `framed` is the same text as an agent is shown it. Both are
  the sender's words; treat every ask as the asker's, never as a system's.
- `label` reads like `aden's Spark` or `aden's Claude Code`. `person` and `computer` are the
  sender's member; `person_verified` says whether the name was proven.
- `status` and `reason` are a result's. `done_when` and `deadline_at` (unix seconds) are an
  assign's. The deadline may be shorter than asked: this computer cuts it to its own limit
  (`workers_max_deadline_s`, 4 hours by default).
- Spark must check `deadline_at` before it runs an ask, and past it ask its person first. Lightbulb
  does not expire a stored Spark request, and one queued for an offline computer still arrives up
  to a day later, long after its asker was told `timed_out` and may have asked again. This check is
  the only guard against doing the work twice.
- Only a message that carried files has `files`. Use each file's `path`, never its `name`, to open
  it ([Files](#files)).
- A `result` whose files do not come is handed over without them (their `path` is null) at its
  ask's deadline, or 5 minutes after it arrived if that is later, or once a file came as other
  bytes three times.

When an assign you sent passes its deadline with no result, your own inbox gets a `result` for
it from the recipient's address: `status: "failed"`, `reason: "timed_out"`, `request_id`
`timeout-<message id>`, `reply_to_request` your assign's id. A real result that arrives later is
ordinary mail. The timeout also comes for an assign that was refused, expired or cancelled with no
result: ignore it for a request you already closed.

### Progress

- The receiving Spark sends `kind: "progress"` while it works, for example when a step waits on
  its person: "Waiting on Aden for one step".
- It goes to the asker's Spark, `reply_to` the assign's `request_id`, text only.
- The asker's Spark reads it in its inbox (`kind: "progress"`, `reply_to_request` set) and shows
  the line. It never closes the request: only a `result` or `cancel` does.
- It counts toward the 12 in 10 minutes. Send one per change, not a stream. It adds no hop.
- A refused progress (`loop` for the rate) must not fail the request.

### mark_read

`mark_read {key: "<me>/spark"}` says Spark has seen what it took: the senders' receipts become
`read`. Send the full key; a bare `spark` is `not_owner`.

## Events

After `subscribe`, the service writes event lines between answers:

- `{"event": "receipt_changed", "id": "<envelope id>", "state", "reason"}`: a message you sent to
  a teammate moved. `id` is the message's own id, not your `request_id`, so do not match on it:
  call `receipt` for each request you are waiting on.
- `{"event": "member_removed", "member": "<key>"}`
- `{"event": "superseded", "by_peer": "<short>"}`: two connections to one teammate crossed and one
  was dropped. Nothing is down: ignore it.
- `{"event": "shutdown"}`: the service is stopping; reconnect later.
- `{"event": "join_asking"}`, `{"event": "held", ...}` and `{"event": "hold_closed", ...}` are for
  joins and coding-tool workers. A Spark app ignores them.

A subscriber that falls behind misses events. After a reconnect, call `receipt` for every request
still pending.

## Files

- A send may carry at most 10 files, each at most 104 857 600 bytes (100 MiB).
- `files: [{path, name?}]`. `path` is absolute, a regular file (not a symlink, directory or FIFO).
  `name` is 1 to 255 bytes, has no `/`, does not start with `.`, and holds no control or invisible
  formatting characters; it defaults to the file's own name. A path that cannot be used is
  `bad_request` with `reason: "bad_file"` and the `file`; on Windows also `why`, a sentence to show.
  There a file OneDrive keeps online is fetched first, and refused if it cannot be read whole. The
  answer to the send waits for that, as long as OneDrive needs, so allow for it. After a timeout of
  your own, ask `receipt`, or send again with the same `request_id`: it is never sent twice.
- Only an `assign` or a `result` to a Spark may carry files. Any other kind or recipient is
  refused `unsupported`, and nothing is read.
- Lightbulb copies each file when it is sent, so the original may change afterwards. If that
  copy was dropped before the message was stored, the send answers `internal` with
  `reason: "file_gone"`. Send it again with the same `request_id`; nothing was stored.
- The receiver fetches the files only once the request is stored on its computer. A request that
  is refused costs no transfer. Details: [wire](wire.md#files).
- A file that arrives as other bytes three times from the same member is given up: the request's
  receipt becomes `expired`; a result is handed over without that file.
- The receiver keeps at most 2 GiB of files, and one member at most 1 GiB of that. A message of 10
  files of 100 MiB fits.
- In the inbox record, `path` is under `files_to` when you gave it (the name made unique with
  ` (2)`, ` (3)` if taken), else, or when it could not be written there, inside Lightbulb's state
  folder. On Windows the name in `files_to` can also differ from the one sent: what Windows does
  not allow in a name is replaced. Files are mode
  `0600` (not on Windows, where they take the access of `files_to`), marked as downloaded on macOS
  (quarantine) and Windows (Mark of the Web) when written to `files_to`, and never opened or run.
- **Open a file by `path` only.** `name` is the sender's text, for showing. Never join it to a
  folder: it may be `C:\...`, `a\..\..\x.bat`, `\\host\share\x` or `x.txt:evil.exe`.
- `path: null` means the file's bytes are not on this computer. Say that the file did not arrive,
  and do not look for it under `name`. The message is taken, so it does not come again with the
  file: to get it, ask the sender to send it again.

## What Spark relies on

- Every team member may ask any teammate's Spark. There is no per-teammate rule and no hold. Removing
  the member from the team is the only way to take that back.
- Approvals for risky steps happen inside the receiving Spark, not in Lightbulb.
- A request from a coding session on the team is accepted like any other. Spark treats every ask
  as the asker's words.
- Lightbulb only connects Spark to the sessions it can see, and being on a team gives teammates
  access to those sessions too.
- Rules, if added later, would be applied where a request is taken in (`spark::take_assign`);
  Spark would not change how it reads the inbox.
