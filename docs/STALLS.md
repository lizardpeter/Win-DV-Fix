# Stalls: deadlines, the running list, cancel

On 2026-12-20 every query of one graph (`universal`) stopped answering for over an hour while the other graphs answered in
under half a second. The server gave no way to see why: the overview, which lists running queries, also gathers each graph's
statistics and waited on the stuck graph itself.

## What the code allowed

1. **A query with no deadline.** With the TIMEOUT settings at their defaults (0), a read ran with none and a write could not be
   given one at all.
2. **A write at commit waits for every running read.** A snapshot read holds the graph's index-publication lock shared for as
   long as it runs. A write that reaches commit on an indexed graph takes that lock exclusively, and waited for it with no
   limit, holding the graph's single writer slot while it waited.
3. **Everything else queues behind that write.** The scheduler starts no read on a graph while a write is running there, and
   the queue had no limit on waiting.
4. **A plug-in call waits for its instance with no limit**, and a call's wall-clock deadline interrupts plug-in code only, not
   a database call the plug-in is waiting in.

One endless read followed by one write is enough. The test `stall_tests::a_write_behind_an_endless_read_fails_and_the_graph_goes_on_answering`
reproduces it. Which read it was on the day is not known: nothing could be inspected.

## What changed

| | Before | Now |
|---|---|---|
| Read with no TIMEOUT configured | no deadline | 120 s (`FALKORDB_DEFAULT_READ_TIMEOUT_MS`; 0 = none) |
| Write with no TIMEOUT configured | no deadline | 600 s (`FALKORDB_DEFAULT_WRITE_TIMEOUT_MS`; 0 = none) |
| Write waiting at commit for running reads | for ever | until its deadline or a cancel; it fails with "nothing was written" and rolls back |
| Query waiting in the scheduler queue | for ever | 120 s (`FALKORDB_QUEUE_WAIT_MS`), then refused with the id of what it waited behind |
| Plug-in call waiting for its instance | for ever | the call's own time limit, then an error naming the call ahead |
| Seeing what runs | `/v1/overview` (blocks on a stuck graph) | `GET /v1/running`: no graph lock |
| Stopping a query | restart the server | `POST /v1/cancel {"id": N}` (write scope) |

`GET /v1/running` returns `running` and `waiting` (id, graph, mode, elapsed or waited ms, query preview), `plugin_calls`
(plug-in, function, graph, waiting or running, elapsed ms) and the deadlines in force.

A cancelled or timed-out query stops at the engine's next deadline check, or at once if it is waiting for the commit lock.

## The redesign of 2026-12-21: nothing waits for anything it does not need

The limits above bounded the waits. These changes remove them.

| | Bounded | Now |
|---|---|---|
| A read while a write runs on its graph | queued behind the write | starts at once, on the last committed version |
| A write at commit while reads run | waits up to its deadline | publishes at once; running reads keep the version they started on |
| A short read while long queries fill the worker slots | waits for one of them to end | a query past 250 ms gives its slot up |
| `/v1/overview` | waits for each graph | reads the current version and a cached memory figure; takes no lock a query holds |
| A checkpoint | held the writer slot while the image was written | writes the image from a version; writes go on, and the log keeps the ones made meanwhile |

**How.** Every graph version now carries a frozen view of its indexes (`engine/graph/src/index/store.rs`: persistent maps, and
vectors kept by slot), so an index lookup and the graph it is about always belong to the same version. A writer changes one
working copy (`begin_change`), and either publishes it with the new version (`settle`) or throws it away (`abort_change`). The
writer slot is separate from the pointer readers take (`Writer` and `current()` in `native_host/src/lib.rs`). The undo log and
the published-change log the shared index needed are gone.

Tests (`stall_tests`): readers against an index and a full scan of the same version under a running writer; a write that commits
while an endless read runs; writes made during checkpoints survive recovery; recovery repeated from one folder.

**Pages.** `MATCH (n:L) WHERE n.k > $last RETURN ... ORDER BY n.k LIMIT 10000` with an index on `k` reads its page in key order and
stops (559 ms to 33 ms a page at 443,000 nodes). It used to fetch and sort the whole label for every page, which was most of
the 95 to 145 s a plug-in took to read the graph after a restart.

**Restart.** A plug-in that exports `plugin_keeps_state_in_memory` has its memory saved (compressed, under `plugins/images/`)
once it has been idle for a while and when the server stops, and put back when it is next called. An image belongs to one
plug-in build and one graph; another build, a deleted graph or a restored one drops it. The plug-in checks for itself what was
written since (kweb: the write stamps).

## Every connection is answered

A full server (256 connections) closed new ones without a word, and a request refused before its body was read (too large)
was closed with data still arriving; the client saw "connection reset" both times. Now up to 512 are served; past that a
request gets `503 busy`, except `/healthz`, `/v1/running` and `/v1/cancel`, which are always served; a refused body is
taken in (at most 96 MB, 10 s) so the refusal arrives; and a fault inside one request is a `500`, not a closed connection.

A waiting query is woken when it is its turn, by the query that ends. Every waiter used to wake each time one ended and count
the processors again under the scheduler's lock: 300 connections at once took minutes on Linux, and now take about a second.

## A read whose client has left is stopped

Within about half a second (`native_host/src/client.rs`). It used to run on to its deadline. A write finishes, and so does a
plug-in call. HTTP only: a query over the Redis protocol still runs to its end or its deadline. A client that closes only its
sending half counts as gone, as in most HTTP servers.

## Not changed

- Writes to one graph still run one after another.
- A database call made from inside a plug-in call is bounded by the default deadlines above, not by the plug-in call's own.
