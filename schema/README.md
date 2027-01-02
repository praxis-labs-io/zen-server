<!-- Modified by Praxis Labs. -->
# herdr-core API

`hc.openrpc.json` is the whole request/response API as an
[OpenRPC](https://open-rpc.org) document: every method with its params,
result and errors in JSON Schema. It is generated from the Rust types (a
test fails when it is stale), and `hc schema` or the `rpc.discover` method
returns the same document from a running core.

This file covers what OpenRPC does not describe: the two connection modes,
the attach stream, and event notifications.

Status: preview (protocol generation 1, version 0.x).

The API only grows. `released.openrpc.json` is the API as last released;
a test fails on any change that would break a client of it: a removed
method, param or result field, a new required input, an input that accepts
less, or an answer that can carry a new kind of value or loses its type.
At each release, copy `hc.openrpc.json` over it. A real break needs a new
protocol generation, decided on purpose.

## Connecting

On Unix, core listens on a Unix socket; on Windows, it uses a named pipe.
See [endpoint rules](../docs/security.md#state-and-endpoints) for default paths,
fallbacks, and overrides. `hc connect` speaks the same protocol over
stdin/stdout, so `ssh box hc connect` is a remote core.

A connection starts in **plain mode**: JSON-RPC 2.0, one message per line.
Any language or `socat` works.

```
→ {"jsonrpc":"2.0","id":1,"method":"terminal.list","params":{}}
← {"jsonrpc":"2.0","id":1,"result":{"terminals":[...],"hidden_finished":0,"machines":[]}}
```

Errors are JSON-RPC errors with a stable kind and a hint:

```
{"code":-32000,"message":"no terminal t9","data":{"kind":"not_found","hint":"..."}}
```

`hello` with `{"framed": true}` switches the connection to **framed mode**
after its reply. Use framed mode for `terminal.attach` and the four upload
methods `terminal.put_begin`, `terminal.put_chunk`, `terminal.put_finish` and
`terminal.put_abort`. Other methods work in both modes.

## Framed mode

Every frame: `[channel u32 LE][kind u8][len u32 LE][payload]`, payload at
most 16 MiB.

| kind | name | payload |
|---|---|---|
| 0 | DATA | channel 0: one JSON-RPC message; other channels: stream bytes |
| 1 | CREDIT | u32 LE: bytes the receiver consumed |
| 2 | CLOSE | the channel is over; from the core, a JSON reason |
| 3 | RESIZE | u16 LE cols, u16 LE rows: viewer → core, core → observer |
| 4 | FOCUS | viewer → core: 1 gained focus, 0 lost it |
| 5 | FACTS | viewer → core: JSON display facts (`Display` in the schema) |
| 6 | AUTOMATIC_INPUT | viewer → core: terminal-generated reply bytes, not human activity |
| 7 | SHOWN | viewer → core: 1 its terminal came on screen, 0 it left the screen |

Channel 0 carries JSON-RPC both ways. Calls on it run side by side.

### Attach streams

`terminal.attach` returns a `channel`. On it the core sends the first paint
(the current screen, optional history, the latest status report and title,
and `CSI ?9001h` or `l`: whether the program asked for win32-input-mode,
as Windows' ConPTY does when it starts), then the program's raw output,
minus terminal queries the core already answered. A viewer whose width is
the terminal's, including an observer that follows RESIZE, gets a paint that
keeps soft wraps, so it can reflow them when it widens. A wider observer gets
each row ending in a hard line break. The core never encodes
keys: a viewer that honors 9001 sends key events in that format itself.
The viewer sends keys as DATA on the same channel, and RESIZE,
FOCUS, FACTS and SHOWN as it changes. A viewer attached with `shown: false`
has its terminal off screen, and never sets the size until it sends SHOWN 1.
Among shown viewers, the one typed into last sets the size. With none typed
into, one on the machine in the terminal's `last_typed` does, or, if nobody has
typed, one on the machine whose core id is its `zen.started-by` label; else the
one shown last. Resizing and focus never take the size: a viewer's
RESIZE applies only while it leads. With no viewer shown, the size stays;
with no viewer at all, the terminal runs headless. `observe` viewers never type or resize.
Automatic query answers (including mode 2048 reports, kitty graphics and XTGETTCAP
replies) use AUTOMATIC_INPUT, not DATA. Their bytes reach the program unchanged,
including duplicates from multiple viewers, but do not take size/display ownership
or reset the human quiet period. They follow the same input serialization as DATA.
Tag replies at their source, never by inspecting their bytes; arbitrary splits are valid.
Cores advertise `automatic_input` in `hello.features`; `terminal.attach` confirms
`automatic_input: true` only for a supporting path. Clients must require both before
sending kind 6; absent/false means send DATA (legacy activity behavior). Old cores
ignore unknown local frame kinds, so sending kind 6 without negotiation loses input.
Relays preserve the tag and close a previously capable stream if support is lost
on reconnect; attach again to negotiate the fallback. Untagged DATA is unchanged.
An observer may opt in with `resize_notifications: true` on `terminal.attach`, and a
typing viewer may when it also opts in to `size_owner`: the client must apply incoming
RESIZE before consuming subsequent DATA.
The reply confirms `resize_notifications: true` only when every core on the path
supports it. False or an absent field means the client must track size through
size events instead; no replacement paints are injected for this request.
Cores advertise `resize_notifications` in both hello requests and replies, so an
older intermediate relay cannot silently drop the grid announcements. If a
previously capable path loses support on reconnect, its stream closes; attach
again to negotiate the fallback.
These confirmed viewers receive the terminal's actual grid before their first paint,
so one that does not set the size can draw at the size another viewer set.
When that grid changes, pending output is superseded by RESIZE followed by an
authoritative paint (starting with CAN to cancel any unfinished sequence).
Size/paint pairs share stream ordering and wait for DATA credit; RESIZE itself
does not consume credit. Intermediate unsent grids are coalesced, and a paint is
serialized only when the viewer has credit. The attach reply precedes stream
frames, including on core-to-core relays and reconnects.
A viewer may also opt in with `size_owner: true` on `terminal.attach`, confirmed
the same way and advertised as `size_owner` in `hello.features`. It then receives
SIZED_BY (kind 8) on its stream: JSON `{"machine": "<core id>"}` naming the machine
whose viewer's person sets the terminal's size, `{}` when this viewer sets it, or
`{"nobody": true}` when no viewer does, or `{"machine": null}` when a viewer relayed by a
core too old to name its machine does. One comes before the first paint and one each
time that changes, ahead of any RESIZE it causes; changes with no output between them
reach a stalled viewer as the latest one. A viewer on the same machine as the one
setting the size hears that machine's own core id. Each relay names the machine its
own client sits at in the attach's `origin`, and a relay passes on the `origin` it was
given, so the name survives any number of hops; a viewer relayed by a core too old to
set it gets neither SIZED_BY nor, if it types, RESIZE. A reconnect that loses
`size_owner` closes the stream, as one that loses `resize_notifications` does.
Without this opt-in, existing event-driven observers keep their previous output
behavior: no additional resize paints or RESIZE frames.

Flow control: a stream starts with 256 KiB of credit. The viewer sends
CREDIT for the bytes it has written out. A viewer that falls more than
4 MiB behind gets a fresh repaint instead of the backlog. A stalled stream
never blocks channel 0 or other streams.

A viewer detaches by sending CLOSE; the core answers with an empty CLOSE.
When the program ends, the core sends CLOSE with
`{"reason":"exited","exit_code":0,"signal":null}` (`reason` as in the
terminal record: exited, killed, server_stop, ...).

## Events

`events.subscribe` replies with a snapshot (`seq`, matching terminals,
`machines`) and,
in framed mode, a channel; in plain mode the connection then carries only
notifications. Notifications are JSON-RPC messages without an id:

```
{"jsonrpc":"2.0","method":"event","params":{"seq":42,"type":"status","terminal":"t7","data":{...}}}
{"jsonrpc":"2.0","method":"heartbeat","params":{"seq":42}}
{"jsonrpc":"2.0","method":"missed","params":{"seq":57,"terminals":[...],"machines":[...]}}
```

Each event's `data`, and how to apply it to a snapshot:

| type | data | apply |
|---|---|---|
| `created` | the whole `Terminal` record | add it |
| `lost` | `{reason, exit_code, signal, finished_ms: null}` | kept terminal remains `live`; set these, clear `pid` and drop `foreground` |
| `restarted` | the whole `Terminal` record | replace it; reattach to the new shell |
| `keep` | `{keep}` | set `keep` |
| `die_with_parent` | `{die_with_parent}`: false when it now outlives its parent, true when it ends with it again | set `die_with_parent` |
| `finished` | `{reason, exit_code, signal, finished_ms}`, plus `ended_by_user` when the user ended it | set `state: "finished"` and these, and drop `foreground`; status is cleared just before (a `status` event) |
| `removed` | `{}` | drop it |
| `status` | `{status, records, reported, first_task}`: the root status (null when cleared), every record by key, whether it ever reported, whether its launch task is still pending | replace the first three |
| `turn` | `{turn, state, first_task}`: the turn counter after a turn ended, the word it ended on, and whether its launch task is still pending | set `turn` |
| `title` | `{title}` | set `title` |
| `labels` | `{labels}`: all labels now; plus `record` (the whole `Terminal`) when it newly matches your filter | replace `labels`; with `record`, add it; with a label filter, a terminal that no longer matches leaves your view (you still get this event) |
| `size` | `{cols, rows}` | set both |
| `awake` | `{awake}`: the terminal's hold (`{until_ms?}`), null once it ends | set `awake` |
| `foreground` | `{pid, name, argv, cwd}`, or null: what runs in it now (the foreground process group's leader) and its folder; read about twice a second | set `foreground` |
| `last_typed` | `{machine, ms}`: the core id of the machine a person typed into it from (null through a relay too old to name it) and when; sent when the machine changes, and at most once a minute while it stays the same | set `last_typed` |

On Linux the core can be denied a process's folder, for example under `sudo`.
`cwd` is then empty, and `reported_cwd` is present when the terminal's latest
OSC 7 report names an absolute path on that machine and the OS has not
contradicted it. It is the program's own word: show it, never start anything in
it. A kept terminal never restarts in it.

Terminals on machines this core added are in the same stream, addressed as
seen from here (`rohan/t7`), in the same order and filters (`terminal`,
`children_of`, labels). When a machine's line comes back, its terminals that
changed meanwhile arrive as `created` again (replace the record) and those
that went as `removed`; forgetting the machine removes its terminals.
Renaming it sends each as `removed`, then `created` under the new name;
terminals on other machines whose `parent` is on it arrive as `created` again.

The machines themselves reach only a subscriber that selected nothing (no
terminal, parent, label or document): its snapshot and every `missed` carry
`machines`, each entry as `machine.list` shows it, and it hears

```
{"jsonrpc":"2.0","method":"event","params":{"seq":44,"type":"machine","machine":"rohan","data":{...}}}
```

when a machine is added, renamed or removed, and whenever its line changes
its entry: `state` (connecting, connected, unreachable, needs_login,
needs_update), or `why` while it stays down.
`data` is its `machine.list` entry, and `machine` its name now. Key entries by
`data.id`: a rename keeps the id and brings the new name. Removal sends the
entry as last seen with `state: "removed"`; drop it. Other subscribers get an
empty `machines` list. hello's `features` names `machine_events`.

An attach stream to a terminal on another machine stays open when that
machine's line drops, and carries the terminal again on the same channel once
the line is back. Keys sent while the line is down are lost, not queued. On
the drop the stream gets `[line to rohan lost; reconnecting...]`, unless the
`hello` that made the connection framed said `quiet_loss: true`; then it gets
nothing, and a subscriber's `machine` event is the news. That covers this
core's own lines: a stream relayed on through another machine (`rohan/box/t1`)
still gets the text when rohan's line to box drops. hello's `features` names
`quiet_loss`.

`run --keep` or `terminal.keep {terminal, keep}` keeps a lost terminal live
without a program until this machine's shell can start in its last observed
folder (then its start folder, then home). The original command is never
re-run. Loss closes existing attach streams with its reason; wait for
`restarted` and attach again. An exit with a code and explicit kill stay final.
Death by signal without an exit code is loss (`signaled`) for kept terminals;
non-kept behavior is unchanged. Windows reports no signals, so `signaled` never
fires there: native termination normally reports an exit code. A replacement
killed by a shutdown signal is lost again instead of closing its record.
Repeated failures back off by 1.5, 3, 6, 12, 30, then 60 seconds forever; a
program that lived at least 10 seconds resets the delay. Recovery
runs on every OS after a grace delay, but not while the core stops/restarts
or Windows reports session shutdown. During recovery, send/keys/interrupt/attach
return `unavailable`: "lost, waiting for its new shell"; retry after `restarted`.
Server stop parks kept terminals; the next core start gives them fresh shells.
Waits end on `lost` as on `finished`: they follow the program, not the kept record.

An initial spawn that times out remains claimed with `reason: "spawn_pending"`;
input/attach are unavailable until the holder answers. It may already be running,
so core does not clear the claim or start another program on a guess. Explicit
kill cancels it; a core restart reconciles the holder. A late spawn failure clears
the claim and retries if kept, or finishes if keep was disabled.

`reason` on a finished terminal: `exited`, `killed`, `server_stop`,
`host_shutdown`, `holder_lost`, `stopped_by_restart`. Kept live records may
also have `reason: "signaled"` while waiting for a new shell. `ended_by_user` on a finished terminal says the user ended
it: `close` when a `terminal.kill` with `by_user` ended it (a person closed
its pane), `quit` when it ended within 10 seconds of a `terminal.user_quit`
(a person quit the app it launched), `keys` when it exited within 2 seconds of a person's input in a
viewer (not automatic input, focus reports, `terminal.keys`, `terminal.send` or `terminal.interrupt`). A close or quit
wins over keys. Absent otherwise. `seq` rises by one per event, in order. A `heartbeat`
arrives every 15 s with the current `seq` (when no events are queued for you). A subscriber that falls behind
gets `missed` with a fresh snapshot: drop events whose `seq` is not above
it. `seq` restarts with each core process; take a fresh snapshot after
reconnecting.

## Documents

`doc.get {name, on?}` reads opaque JSON and its version. An unwritten name
returns `{value: null, version: 0}`. `doc.set {name, value, version, on?}`
writes only if the version matches, returning the new version. A stale write
fails with kind `conflict` and the current version in its message; read again
before retrying. Writing null deletes the value but retains the version, so
an old writer cannot recreate it unnoticed.

Names follow the terminal name rules. Each value is limited to 1 MiB of
serialized JSON. Documents persist atomically in `docs.json` in core state,
survive restart and handover, and disappear when that state is wiped. Core
never interprets their contents. A broken document file is warned about and
renamed to `docs.json.bad`; the core starts with empty documents rather than
making terminals unavailable. These methods are API-only, with no CLI verb.

Unfiltered event subscribers receive changes as:

```
{"jsonrpc":"2.0","method":"event","params":{"seq":43,"type":"doc","data":{"name":"herdr-app","version":2}}}
```

There is no `terminal` on a doc event. Changes on an added machine arrive in
the same stream with `machine: "rohan"` (this core's name for it). Terminal,
parent and label filters exclude doc events. A subscription may also name the
documents it wants — `docs: ["name", "prefix*"]`, where a name ending in `*`
is a prefix — and hears theirs; naming narrows, as it does in every other
dimension. Naming documents alone gives an empty terminal list in the initial
snapshot and every `missed` snapshot. Naming documents and terminal filters
receives both kinds of events. The event carries no value;
call `doc.get` to read it, using `on` for another machine.

Subscribe before reading. Read documents after subscribing or reconnecting,
a `missed` notification, or a remote machine reconnect: snapshots contain
terminals only, not documents, and changes while disconnected are not replayed.
A remote stream's `missed`, and each successful establishment of its event
subscription (including the first connection), are reported locally as `missed`
to unfiltered and document subscribers, using the local sequence. Refetch documents on all
watched machines after it.

## Keeping a Mac awake

`awake.on {terminal, duration?}` holds the terminal's machine from idle sleep,
never the display, while the terminal is live. The core keeps one
`PreventUserIdleSystemSleep` assertion, named after its bundle, while any
terminal holds, and releases it when none does or the core exits. A hold ends
on `awake.off`, when the terminal finishes, `duration` seconds later (1 to
604800), or when the Mac runs on battery below the stop. A kept terminal
keeps its hold while it waits for a new shell. A second `awake.on` replaces
the terminal's hold. `awake.off` with both `terminal` and `on` is
`invalid_params`; name a terminal there as `machine/t7`. The record carries the hold as `awake`, with
`until_ms` when it has an end, and each change is an `awake` event.

The stop is `keep-awake-battery-stop` (`never`, `5`, `10`, `20`; default 10)
in the host app's config beside this core's, read on every check, so a change
applies within a minute. A build with no host app config stops at 10. On
battery below the stop, `awake.on` fails with kind `refused` and the stop in
its message: `Battery is at 8%, below the 10% stop.` Any machine but a Mac
refuses every hold the same way.

`awake.off {terminal?, on?}` ends one terminal's hold, or every hold on the
machine. `awake.status {on?}` answers the holds in terminal order, each with
`terminal`, `name` and the whole seconds `remaining` when it has an end, and
the machine's `battery_stop`. `awake.on` and `awake.off` answer the same.
These methods are API-only, with no CLI verb.

## Status

A terminal's status is whatever its program reported through OSC 7501, the
Program Status Protocol (`idle`, `working`,
`done`, `blocked`, `error`, ...), stored as reported. hc never infers status
from the screen. Programs that don't speak 7501 have no status.
