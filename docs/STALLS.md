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

## Not changed

- A read still cannot start while a write is running on its graph, and a write at commit still waits for running reads. Both
  waits are bounded now; removing them (readers that never touch a lock a writer holds) is a larger change to the storage
  layer.
- The bulk-insert commit after its checkpoint is published still takes index publication without a limit of its own; it is
  bounded by the reads' deadlines.
- A database call made from inside a plug-in call is bounded by the default deadlines above, not by the plug-in call's own.
- A client that disconnects does not cancel its query.
