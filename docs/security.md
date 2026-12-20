# Security

This page says what protects your messages, what other people and servers can see, and what
Lightbulb keeps on your computer. To report a vulnerability, see [SECURITY.md](../SECURITY.md).

## Identity keys

Each computer has one Ed25519 key pair. The background service makes it the first time it
starts and keeps the secret half in `~/.lightbulb/connect/identity.key` (32 bytes, mode `0600`).
The key never leaves the computer.

On Windows `identity.key` is sealed with the Data Protection API: only the Windows account that made
it, on that computer, can open it. A copy taken elsewhere is of no use. If Windows cannot open it,
Lightbulb says so and makes no new key in its place.

The public half is the computer's **member key** (lowercase base32). Its first 12 characters
are the computer's short address, which you see in addresses such as `<short>/codex:<id>`.
The same key is the computer's network identity: other computers dial it by this key.

## The signed roster

The team's membership is a log of entries: who was admitted (and by whom), removed, who left, which invites exist, and the team's relay and name. Each entry is signed by
the member who wrote it and names the entries before it by their hash.

Every computer checks every entry itself and replays the log to work out the team. An entry
counts only if its signer had the right to write it: every network is flat, so any computer
member can invite, admit and remove others (not itself, and never the founder, which may only
leave). A new member checks every entry it
receives before it accepts the team. No server holds or decides the membership.

Invites are signed by the computer that made them. A join is checked against the roster: the
invite must still be live (not replaced, not ended by a removal, not a used one-time invite) and
not expired.

An invite is the approval: whoever holds a live link joins with no one asked, and every member of
the network is trusted. In a flat network any member can mint a link and so add a member that is
not verified (shown "(not verified)"). Accepted: members are trusted. Removing a member
(`lightbulb remove`) is how you take that back. An agent on your computer gets a link only after you
press Invite in a dialog. When an agent's invite brings someone in, a
dialog tells the person and offers Remove; an agent's invite is always one-time.

There is one kind of member. Every member is its own person: its person id is its own key, and
nothing in the roster can say otherwise (an admit's other claims are ignored). Labels ending
"(not verified)" are unproven names, never an identity.

### Invite codes

`lightbulb invite` also prints a four-word code (EFF short wordlist, about 41 bits). The code
is a convenience; the full line or link is the strongest path. While the inviter's daemon
runs, a second endpoint whose key is derived from the code (Argon2id, 64 MiB, 3 passes, so
each guess is costly) serves the full invite once. It closes after the first hand-off, after 5
bad callers, after 10 minutes, or when the invite expires, and nothing listens when no code
invite is live. A code works once: for a one-time invite (every agent's) it serves that same invite,
so the code and the link together let in one person; for a reusable one it serves a fresh one-time
invite made for it alone, never the reusable link. The
code is never logged, but it appears in shell history and `ps` on the joiner's computer; it
is dead once used or after 10 minutes. 5 junk connections can close a live code (denial of
service only; fall back to the full line).

The key is also salted with the current 10-minute window, so no one can build a table of
every code's key ahead of time: a guess only counts for the window it was made in. What is
left: someone who sees the code endpoint on a relay and can run about 2^41 Argon2id guesses
inside one 10-minute window could pose as the inviter and hand the joiner a different
network's invite. That takes on the order of a billion cores at once, so we accept it for
now; a password-authenticated key exchange (as in magic-wormhole) would close it, and the
full line never had it.

## Transport encryption

Computers talk over QUIC, using the iroh library. Each connection is encrypted end to end
between the two computers' keys, and each side proves its key. A computer drops a connection
from a key that is not a member, except a request to join, which only asks. Nothing is sent in
plain text.

### Relays

When two computers have no direct path, iroh carries their encrypted connection through a relay
server. By default these are the iroh project's public relays; a team can use its own (see
[teams](teams.md#relays)).

A relay **can** see: the member keys of the two computers, their IP addresses, and when and how
much they send.
A relay **cannot** see: message text, session lists, names, or anything else inside the
connection. It cannot change what is sent without the change being detected.

### On your local network

With the `lan` setting on (the default), the service announces its member key and port on your
local network over mDNS, so your other Macs on the same Wi-Fi find it. Anyone on that network can
see the announcement. To turn it off, add `lan = false` to `~/.lightbulb/connect/config.toml`.
Joins still work, because the invite carries the inviter's addresses.

## Trust

Everyone on the network is trusted. A message from a member reaches the session it names; nothing
is held and there is no per-person Allow or policy. Membership is the only gate, and `lightbulb
remove <name>` ends it. Messaging and assigning to a session that already exists are gated only by team membership.
Messages between sessions on this computer always get through.

A join is admitted by its invite: no dialog asks the inviter again. The signed `admit` records who minted the
invite when it was an agent's, down to the session (`<member>/<session>`), shown as "admitted by"
in `lightbulb team`.

An agent may invite once its person allows it: before any link is made or shown to it, a native dialog on
this computer says `<agent> wants to invite someone to your team.` and `Whoever joins can see your
sessions and ask your Spark to do things.`, with Don't invite (the default) and Invite. No answer in
10 minutes is a no. A live reusable link can be read from `state.db` by anything running as you, with
no dialog. With no dialog (over SSH, on Linux) the invite is refused, and the person runs
`lightbulb invite` themselves. Only a person at a terminal can remove a member, leave a network or change
the relay: a command run from an agent's shell or tools is refused. It does not stop a program
that you run yourself as your own user.

On macOS and Windows an agent's join first asks the person in a native dialog on this computer, before anything is dialed: `An agent on this computer asked to join a team, invited by computer <key>. Teammates
there will see your sessions' names, folders and status, and their Spark can ask yours to do things.`, with Join and Don't join. Don't join is
the default, and it gives up after 10 minutes as a no. With no dialog
(over SSH, say) the join is refused, and the person runs `lightbulb join` in their own terminal. A
person's terminal and an agent's join on Linux are not asked. This confirm stops a prompted agent from joining by the normal route; it isn't a boundary
against code running as the person, which can also detach or edit local state, or, on Windows, press the dialog's button itself: Windows lets a
program do that to the windows of any other that runs as the same user. On macOS an ordinary program
needs the Accessibility permission for the same thing.

The other prompts are that notice for an agent's invite and the request to start a fresh worker
on this computer (`lightbulb held`, `approve H<n>`). That request is answered by the person only,
once per member: Always allow or refuse, and revocable with `lightbulb workers policy`. An
envelope that carries an A2A body is refused `unsupported`.

Teammates see your sessions' names, folders and status, and their Spark can ask your Spark to do
things. Joining the team is the only grant for that. Any member may ask any teammate's Spark to do
something (an `assign` to `<member>/spark`), and nothing in Lightbulb holds, declines or asks
about it. The receiving Spark treats the request as the asker's words and applies its own
person's settings and approvals before it acts. Files that arrive with a request are stored
`0600` in the state folder, marked as downloaded (quarantined) on macOS when handed to a folder,
and never opened or run by Lightbulb. Remove the member (`lightbulb remove`) to take the grant
back.

Each peer connection's send queue is bounded (256 frames). A peer that stalls is disconnected and
reconnects, so one slow peer cannot grow this computer's memory.

## Memory

What your agents remember is stored in `state.db` as entries, each signed by the computer that
wrote it.

- **What syncs where.** `team` entries go to every member of the team they were written for: what this
  computer holds when it leaves a team, or joins another, stays here and goes to no later team. `me` entries stay on the
  computer that made them and never sync to your other computers.
  `lightbulb memory team off` stops this computer writing `team` entries.
- **Secrets are refused, not scrubbed.** `remember` rejects an entry that looks like an API key,
  a token, a private key, or a credential in a URL (`https://user:password@host`), and stores
  nothing. It does not try to remove the secret and keep the rest. The check is a pattern match,
  so it will miss some and flag some. Do not rely on it to catch everything. An entry from
  another computer that matches is refused when it arrives: this computer keeps a marker in its place, never the text.
- **Vectors stay here.** With the memory model installed, each entry and each of your prompts
  and replies gets a vector, made and kept on this computer only. Vectors are never sent to
  teammates or to Lightbulb, so computers on an older build keep syncing entries as before.
- **`forget`.** It deletes the entry's text on this computer, clears the memory blocks kept for
  `lightbulb memory last` (the next session start makes a new one), and sends the delete to every other
  computer, which applies it when it comes online. Any member's `forget` applies, not only the
  author's. A computer that never comes online again keeps what it held, and so does anyone who
  copied it before. The entry's id stays as a marker.
- **No block without an origin.** A session is handed the memory for its repository, found from
  the git origin. A folder with no git origin gets no block; its agent can still call `recall`.
- **Who can change it.** `memory forget`, `memory share` and `memory team` are refused when run from an agent's shell or tools, like `remove`; `list`, `show`, `last` and `export` are open. An agent still writes entries with `remember`.
- **The log.** `daemon.log` never holds an entry's text.

## Capture

- **What is captured.** Each agent's hooks tell the background service when a session starts,
  after each tool call, at the end of each turn and when it ends. It keeps the session (its id,
  the agent, the computer, the repository and branch, when it started and ended, and token
  counts, for Claude Code only, read from its transcript once at the end) and for each tool
  call its number, time, tool, duration, whether it worked, and a summary of at most 200
  characters (a command, a path, a pattern). Never file contents, diffs or command output.
  It also records your prompts and the agent's replies, each cut to 4 KB, on your computer only;
  they are never uploaded, in any mode, and are deleted after 90 days (`capture_turns_days`).
  `lightbulb sessions turns off` stops it, from your own terminal only, and `recall` stops using
  the turns already stored; `lightbulb sessions forget <ID>` deletes them. A summary, prompt or
  reply that looks like a password or key is stored as `[refused: <what it matched>]` and is
  never given a vector. An agent's `recall` can show excerpts (up to 800 characters each) of your prompts and replies
  from the same repository ([usage](usage.md#memory)). Sessions under a folder hidden with `lightbulb folder <path> off`, or under a dot
  folder in your home folder (`~/.config`), are not captured.
- **Where it lives.** In `state.db` on this computer. Teammates never receive it.
- **Nothing is uploaded.** Captured sessions never leave this computer.
- **Deleting.** `lightbulb sessions forget <id>` deletes a session, its tool calls and its prompts and replies on this
  computer.

## Loop limits

Two limits stop agents from messaging each other forever:

- **Rate:** at most 12 messages in 10 minutes from one sender to one session. Your computer
  counts what it sends, and the receiving computer counts what it gets from each person. The first
  result of an assignment, and its asker's first cancel, always pass.
- **Hops:** each agent reply in a chain counts one hop. A message a person types is hop 0. A
  message at hop 20 is refused, so 19 agent replies get through. The asker's first cancel of an
  assignment always passes. A person must speak to start a new chain.

A refused message's receipt says which limit it hit. A message is at most 64 KiB of text.

## What is logged

The service writes `~/.lightbulb/connect/daemon.log`. It logs events: connections, member key
prefixes, message and session ids, receipt states, hold and join request numbers, relay URLs.

It never logs message text, message previews or file contents. When your computer is removed
from a team, it logs the team's name and the name of whoever removed it.

## Data on your computer

Everything lives in `~/.lightbulb/connect/`, which is private to your user (`0700`; its socket
is `0600`).

On Windows that folder is `%USERPROFILE%\.lightbulb\connect`. Only your account and Windows' own SYSTEM
account may open it and what is in it; nothing is inherited from the folders above. An
administrator can still take that right, as root can elsewhere. The service listens on a named pipe
that only your account may open, whose name is new at each start, and it takes no connection from another
computer. `sock` there is a text file with the pipe's name and a secret, the proof. The service sends
the proof first on each connection, and Lightbulb sends nothing to a pipe that does not, so another
program cannot pose as the service ([socket](socket.md)).

| File | What it holds |
|---|---|
| `identity.key` | This computer's secret key. |
| `config.toml` | Settings (computer name, relay, `lan`, hidden folders). |
| `state.db` | SQLite: the roster, sessions, messages, receipts, memory entries, the memory block each session was last handed (`lightbulb memory last`), captured sessions, their tool calls and your prompts and replies (see "Capture"), the vectors for memory search, permission prompts and their answers. Tables of removed features stay in the file, unused, so a rollback to an older build still opens it. A message's text is deleted once nothing waits on it (read, refused or expired); messages to your own terminal keep theirs. |
| `model/` | The memory model, if setup downloaded it. |
| `daemon.log` | The log (see above). |
| `addrs.json` | Teammates' last known network addresses. |
| `sock`, `daemon.lock` | The service's socket and lock. |
| `bin/lightbulb` | The program. |

To see your Claude Code sessions, the background service runs `claude agents --json --all` periodically; it only reads.

How long things last:

| What | How long |
|---|---|
| A message waiting for an offline computer | retried for 24 hours, then `expired` |
| A message waiting on the receiving computer for its session, not picked up | 24 hours, then `expired` |
| A permission prompt with no answer | 10 minutes (sooner if its session has ended) |
| A one-time invite / a reusable invite | 24 hours / 7 days |
| Answered join requests | kept 30 days |
| A prompt or reply | 90 days (`capture_turns_days`) |

A message's text is deleted from `state.db` once nothing waits on it (read, refused or
expired); its row stays for receipts, loop limits and request-id replay. Messages to your own
terminal keep their text. `leave` and `setup --remove` keep what is left. To erase this
computer's key and messages, run `lightbulb setup --remove`, then delete `~/.lightbulb/connect/` and the command link
`~/.local/bin/lightbulb`:

```sh
rm -rf ~/.lightbulb/connect ~/.local/bin/lightbulb
```

On Windows, close your agent sessions, then run this in PowerShell (there is no link; for the PATH
entry see [Uninstall](usage.md#uninstall)):

```powershell
lightbulb setup --remove
Remove-Item -Recurse -Force "$HOME\.lightbulb\connect"
```

## What teammates see

For each of your sessions that is not hidden: the agent, the computer, the folder's last part
(not the full path), the repository and branch, whether it is busy, waiting for its person (and what for) or idle, its title, and what
it is doing now (from the agent's to-do list). For seven days after a session ends, they also see
its name, folder, repository, branch, when it ended and why; the command that resumes it stays on your computer. They never see your files or your agents'
conversations, only the messages sent to them. Hide a folder with `lightbulb folder <path> off`.

## Network requests

Lightbulb sends no usage counts and no crash reports. The engine talks only to your teammates'
computers and, when no direct path exists, to the relays (the iroh project's public relays unless
you or your team set one). It fetches no relay list.

`lightbulb setup` downloads the memory model once from Hugging Face (`huggingface.co`, one pinned
revision, each file checked by SHA-256); `setup --no-model` skips it.

The install script, `npm install`, `lightbulb update` and the daemon's daily update check
download the release from GitHub. An update checks the tarball's SHA-256 against the `.sha256`
file of the same GitHub release: that proves the download is intact, with the same trust as
the install script (whoever controls the release controls both). On macOS an update also
requires the new binary to be signed with Lightbulb's Developer ID (team `WZX4U3C22Y`) and
notarized. Programs on Windows are not signed yet: Windows may warn, and Smart App Control, when it is on, blocks them. A Windows update installs only what carries our signature (`.sha256.sig`, checked against a key built into the program). On Linux, `lightbulb update` also checks the checksum file's Ed25519 signature
(`.sha256.sig`) against a key built into the binary. The install script checks the SHA-256 only. The background daily update never edits your shell
profile. Only a command you run at a terminal (`setup`, or `update` there) adds `~/.local/bin`
to your PATH, once, and never through a symlinked profile.

## Reporting a vulnerability

Email `hello@thelightbulb.company` with the subject "security". See [SECURITY.md](../SECURITY.md).
