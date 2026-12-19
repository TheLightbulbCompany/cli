# The Lightbulb wire: envelopes and refusals

A message travels between two computers of one team over an authenticated QUIC connection (the
peer's key is its member key, and only roster members are served), as one JSON frame
(`envelope`) of at most 1 MiB. The receiving computer answers with an `ack`, and later with a
`receipt` when the message's state moves on.

## Envelope

| Field | Meaning |
| --- | --- |
| `id` | the envelope's ULID; a resend with a seen `id` gets the state it has now |
| `request_id` | the sender's id for the message; reused with another text or recipient it is refused |
| `kind` | `message`, `assign`, `result`, `cancel` or `progress` |
| `from`, `to` | session addresses; `from` must be under the sending member's prefix |
| `reply_to`, `thread` | the message this answers, and its thread |
| `hops` | agent replies deep; bounded to stop loops |
| `body` | the text |
| `files` | the files the message carries, each `<sha256>:<size>:<name>` (sha256 as 64 lowercase hex digits). Empty for nearly every message; see [Files](#files) |
| `meta` | an assignment's or result's fields |
| `sig` | an Ed25519 signature by the sending computer over the envelope as sent, without `sig` |

An envelope with an `a2a` field (an older build's A2A Message) is refused `unsupported`.

## Progress

A `progress` envelope goes from the receiving Spark to the Spark that asked, with `reply_to` set to
the `assign` it is about. It is text only: 1 to 500 characters, no `meta`, no files. It never
closes the request; only a `result` or a `cancel` does. It counts toward the rate limit (12
messages in 10 minutes) and not toward the hop limit: its `hops` are its parent's. It is refused
`policy` unless both ends are Spark addresses and it answers an `assign` the sender received from
the receiver.

## Files

Only an `assign` or a `result` sent to a Spark address may carry `files`: at most 10, each at most
104 857 600 bytes (100 MiB). A name is 1 to 255 bytes, has no `/`, does not start with `.`, and
holds no control or invisible formatting characters. Anything else is refused `unsupported`.

The envelope carries only the refs. The receiver fetches the bytes, and only once the request
is stored on its computer, so a request that is refused (`no_worker`, `loop`, `busy`) costs no
transfer. Each fetch opens a new stream on the member connection and speaks two frames on it
(the usual length-prefixed JSON, tagged by `t`). On the main stream these frames are dropped.

| Frame | Direction | Fields |
| --- | --- | --- |
| `file_get` | receiver to sender | `sha256`, `offset` (bytes already held; a fetch goes on from its part) |
| `file_head` | sender to receiver | `size` (the whole file), and `refused` (`not_found`, with `size` 0) |

After a `file_head` without `refused`, the sender writes exactly `size - offset` raw bytes and ends
the stream. The receiver checks the bytes against the `sha256`; a mismatch deletes them. After 3
mismatches from one member the message is given up and its receipt becomes `expired`. A stream
that goes 30 seconds without a byte is dropped, and the fetch is tried again every 30 seconds
until the message is a day old (then `expired`), or until the asker cancels it. A `result` is never
given up: it is handed over without the files that did not come, at the latest at its ask's deadline
or 5 minutes after it arrived, whichever is later.

A computer serves a file (`may_serve`) only to a member, only when it sent that member a message
listing the file, and only within a day of sending it. Any other request gets `not_found`. The
receiver keeps at most 2 GiB of files, and one member may hold at most 1 GiB of that (one full
message of 10 files of 100 MiB fits); past either, the envelope is refused `busy`.

## Refusals

A refusal reaches the sender with state `refused` and one of these reasons:

| Reason | Why |
| --- | --- |
| `bad_request` | a malformed envelope or a bad signature |
| `unsupported` | the receiver does not take this kind of message |
| `request_id_reused` | the `request_id` was already used for another message or recipient |
| `policy` | the message may not go to that address. A plain `message` to a Spark address is `policy`, unless its `reply_to` is a message that Spark sent to this sender |
| `declined` | the person answered no |
| `not_member` | the sender or the recipient is not a member of the receiver's team |
| `not_a_member` | sent by older builds only |
| `loop` | the message would loop between agents |
| `no_worker` | no worker of that kind is offered, or there is no Spark running and registered on that computer |
| `busy` | the worker host is at its limit, or the receiver's file store is full (or this member's share of it); try later |
| `cancelled` | the asker cancelled the assignment while it waited |

A worker start held for a person's answer is not an error: its state is `held` until the person
allows or declines it, and `expired` if nobody answers in time.
