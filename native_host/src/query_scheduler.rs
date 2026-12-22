use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, LazyLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::{Condvar, Mutex};

use crate::native_config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryMode {
    Read,
    Write,
}

#[derive(Debug, Clone)]
pub struct RunningQueryInfo {
    pub id: u64,
    pub mode: QueryMode,
    pub received_at: i64,
    pub graph_name: String,
    pub query: String,
    pub start: Instant,
}

#[derive(Debug, Clone)]
pub struct WaitingQueryInfo {
    pub id: u64,
    pub mode: QueryMode,
    pub received_at: i64,
    pub graph_name: String,
    pub query: String,
    pub enqueued: Instant,
}

#[derive(Debug, Clone)]
struct RunningTicket {
    info: RunningQueryInfo,
    mode: QueryMode,
    /// set by `cancel`: the query stops at its next deadline check, or while it waits for the commit lock
    cancel: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
struct WaitingTicket {
    id: u64,
    received_at: i64,
    graph_name: String,
    query: String,
    enqueued: Instant,
    mode: QueryMode,
    /// wakes the thread that waits with this ticket, and no other
    wake: Arc<Condvar>,
}

#[derive(Default)]
struct SchedulerState {
    running: Vec<RunningTicket>,
    waiting: VecDeque<WaitingTicket>,
    cancelled_waiters: Vec<u64>,
    /// tickets already moved to `running`, with their cancel flags, whose threads have not yet woken to take them
    granted: Vec<(u64, Arc<AtomicBool>)>,
}

struct Scheduler {
    state: Mutex<SchedulerState>,
}

static NEXT_QUERY_ID: AtomicU64 = AtomicU64::new(1);
static SCHEDULER: LazyLock<Scheduler> = LazyLock::new(|| Scheduler {
    state: Mutex::new(SchedulerState::default()),
});

/// one slot a processor. Counted once: the scheduler asks for every waiting query, under its lock, and on Linux each count
/// reads files (300 connections at once took minutes to answer)
fn worker_limit() -> usize {
    static LIMIT: LazyLock<usize> = LazyLock::new(|| std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get).max(1));
    *LIMIT
}

/// A query that has run this long no longer holds a worker slot: the slots share the processor out among short queries, and a
/// few long reads filling them all made every other read of their graph wait until one of them ended.
const LONG: Duration = Duration::from_millis(250);

/// However many are long, no more than this run at once: each holds a thread and its results.
fn running_limit() -> usize {
    (worker_limit() * 8).max(64)
}

fn slots_held(state: &SchedulerState) -> usize {
    state.running.iter().filter(|entry| entry.info.start.elapsed() < LONG).count()
}

/// when the next running query stops holding its slot: a waiting reader looks again then
fn next_slot_freed(state: &SchedulerState) -> Option<Instant> {
    let now = Instant::now();
    state.running.iter().map(|entry| entry.info.start + LONG).filter(|at| *at > now).min()
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn running_on_graph(state: &SchedulerState, graph_name: &str) -> usize {
    state
        .running
        .iter()
        .filter(|entry| entry.info.graph_name == graph_name)
        .count()
}

fn graph_has_running_writer(state: &SchedulerState, graph_name: &str) -> bool {
    state.running.iter().any(|entry| {
        entry.info.graph_name == graph_name && entry.mode == QueryMode::Write
    })
}

fn ticket_is_eligible(
    state: &SchedulerState,
    ticket: &WaitingTicket,
) -> bool {
    match ticket.mode {
        // One writer for each graph at a time. It never waits for readers, nor for a worker slot: long reads filling the
        // slots must not hold up writes (there are at most as many writers as graphs).
        QueryMode::Write => !graph_has_running_writer(state, &ticket.graph_name),
        // A reader runs on a version of its own, so no writer holds it up. Past the worker limit a graph with nothing
        // running still gets one read: long reads of one graph must not shut out the others.
        QueryMode::Read => {
            (slots_held(state) < worker_limit() && state.running.len() < running_limit())
                || running_on_graph(state, &ticket.graph_name) == 0
        }
    }
}

/// Select the next waiter with two goals:
///
/// 1. preserve writer progress within each graph; and
/// 2. prevent one hot graph from monopolizing every global worker slot.
///
/// Among eligible waiters, prefer the graph with the fewest running queries,
/// then preserve FIFO order as the tie-breaker.
fn next_eligible_waiter_index(state: &SchedulerState) -> Option<usize> {
    state
        .waiting
        .iter()
        .enumerate()
        .filter(|(_, ticket)| ticket_is_eligible(state, ticket))
        .min_by_key(|(index, ticket)| {
            (
                running_on_graph(state, &ticket.graph_name),
                *index,
            )
        })
        .map(|(index, _)| index)
}

fn start_ticket(state: &mut SchedulerState, ticket: WaitingTicket) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    state.running.push(RunningTicket {
        mode: ticket.mode,
        cancel: Arc::clone(&cancel),
        info: RunningQueryInfo {
            id: ticket.id,
            mode: ticket.mode,
            received_at: ticket.received_at,
            graph_name: ticket.graph_name,
            query: ticket.query,
            start: Instant::now(),
        },
    });
    cancel
}

/// Start every waiter that may start now, waking only the threads concerned. The first of those left keeps the time for
/// all of them (it looks again when a running query becomes long), so it is woken to see what changed.
fn promote(state: &mut SchedulerState) {
    while let Some(index) = next_eligible_waiter_index(state) {
        let ticket = state.waiting.remove(index).expect("the selected waiter exists");
        let (id, wake) = (ticket.id, Arc::clone(&ticket.wake));
        let cancel = start_ticket(state, ticket);
        state.granted.push((id, cancel));
        wake.notify_one();
    }
    if let Some(first) = state.waiting.front() {
        first.wake.notify_one();
    }
}

pub struct QueryPermit {
    id: u64,
    /// the cancel flag this thread carried before the permit (a plug-in call's host query runs inside no other permit: None)
    outer: Option<Arc<AtomicBool>>,
    _watch: Option<crate::client::Watch>,
}

/// Ask a running query to stop. True if a running query has this id. The query ends with "Query cancelled" at its next
/// deadline check or while it waits for the commit lock; a waiting query is removed from the queue by `cancel_waiting`.
pub fn cancel(id: u64) -> bool {
    let state = SCHEDULER.state.lock();
    match state.running.iter().find(|entry| entry.info.id == id) {
        Some(entry) => { entry.cancel.store(true, Ordering::Relaxed); true }
        None => false,
    }
}

/// Take a waiting query out of the queue: its `acquire` returns an error when its thread wakes. It leaves the queue here,
/// under the lock, not when that thread wakes: in between it could be started, and then ran on although cancelled.
pub fn cancel_waiting(id: u64) -> bool {
    let mut state = SCHEDULER.state.lock();
    let Some(pos) = state.waiting.iter().position(|entry| entry.id == id) else { return false };
    let ticket = state.waiting.remove(pos).expect("the position was just found");
    state.cancelled_waiters.push(id);
    ticket.wake.notify_one();
    true
}

impl QueryPermit {
    pub fn acquire(
        graph_name: &str,
        query: &str,
        mode: QueryMode,
    ) -> Result<Self, String> {
        let id = NEXT_QUERY_ID.fetch_add(1, Ordering::Relaxed);
        // a read is stopped, waiting or running, if its client leaves; before the scheduler's lock, which the watch takes too
        let watch = if mode == QueryMode::Read { crate::client::watch(id) } else { None };
        let received_at = unix_now_secs();
        let enqueued = Instant::now();
        let mut state = SCHEDULER.state.lock();

        let wake = Arc::new(Condvar::new());
        let ticket = WaitingTicket {
            wake: Arc::clone(&wake),
            id,
            received_at,
            graph_name: graph_name.to_string(),
            query: query.to_string(),
            enqueued,
            mode,
        };

        // Fast path only when no older waiter exists. Once a queue forms, all
        // promotions use the same fairness rule.
        if state.waiting.is_empty() && ticket_is_eligible(&state, &ticket) {
            let cancel = start_ticket(&mut state, ticket);
            return Ok(QueryPermit::hold(id, cancel, watch));
        }

        if state.waiting.len() >= native_config::max_queued_queries() {
            return Err("Max pending queries exceeded".to_string());
        }

        state.waiting.push_back(ticket);
        // A queued query waits no longer than the limit: it used to wait for ever behind a writer that never finished.
        let give_up = native_config::queue_wait_limit().map(|d| enqueued + d);

        promote(&mut state);
        loop {
            if let Some(pos) = state.granted.iter().position(|(granted, _)| *granted == id) {
                let (_, cancel) = state.granted.swap_remove(pos);
                return Ok(QueryPermit::hold(id, cancel, watch));
            }
            if let Some(pos) = state.cancelled_waiters.iter().position(|c| *c == id) {
                state.cancelled_waiters.swap_remove(pos);
                promote(&mut state);
                return Err("Query cancelled while it waited in the queue".to_string());
            }
            if give_up.is_some_and(|at| Instant::now() >= at) {
                state.waiting.retain(|entry| entry.id != id);
                let blocker = state.running.iter().find(|entry| entry.info.graph_name == graph_name && entry.mode == QueryMode::Write)
                    .or_else(|| state.running.first())
                    .map(|entry| format!("query {} on {} ({:?}, running {} s)", entry.info.id, entry.info.graph_name, entry.mode, entry.info.start.elapsed().as_secs()))
                    .unwrap_or_else(|| "no running query".to_string());
                promote(&mut state);
                return Err(format!("Query refused: it waited {} s in the queue behind {blocker}", enqueued.elapsed().as_secs()));
            }
            // the first in the queue also wakes when a running query gives its slot up; the others are woken when started
            let keeps_time = state.waiting.front().is_some_and(|entry| entry.id == id);
            let slot = if keeps_time { next_slot_freed(&state) } else { None };
            match [give_up, slot].into_iter().flatten().min() {
                None => wake.wait(&mut state),
                Some(at) => {
                    let timed_out = wake.wait_until(&mut state, at).timed_out();
                    if timed_out && keeps_time {
                        promote(&mut state);
                    }
                }
            }
        }
    }

    /// The engine's Runtime built on this thread reads the flag (graph::cancel); the permit's drop restores what was there.
    fn hold(id: u64, cancel: Arc<AtomicBool>, watch: Option<crate::client::Watch>) -> Self {
        QueryPermit { id, outer: graph::cancel::set(Some(cancel)), _watch: watch }
    }
}

impl Drop for QueryPermit {
    fn drop(&mut self) {
        let mut state = SCHEDULER.state.lock();
        if let Some(pos) = state
            .running
            .iter()
            .position(|entry| entry.info.id == self.id)
        {
            state.running.swap_remove(pos);
        }
        graph::cancel::set(self.outer.take());
        promote(&mut state);
    }
}

pub fn snapshot_running() -> Vec<RunningQueryInfo> {
    SCHEDULER
        .state
        .lock()
        .running
        .iter()
        .map(|entry| entry.info.clone())
        .collect()
}

pub fn snapshot_waiting() -> Vec<WaitingQueryInfo> {
    SCHEDULER
        .state
        .lock()
        .waiting
        .iter()
        .map(|entry| WaitingQueryInfo {
            id: entry.id,
            mode: entry.mode,
            received_at: entry.received_at,
            graph_name: entry.graph_name.clone(),
            query: entry.query.clone(),
            enqueued: entry.enqueued,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(id: u64, graph: &str, mode: QueryMode) -> WaitingTicket {
        WaitingTicket {
            id,
            received_at: 0,
            graph_name: graph.to_string(),
            query: format!("q{id}"),
            enqueued: Instant::now(),
            mode,
            wake: Arc::new(Condvar::new()),
        }
    }

    fn running(id: u64, graph: &str, mode: QueryMode) -> RunningTicket {
        RunningTicket {
            mode,
            cancel: Arc::new(AtomicBool::new(false)),
            info: RunningQueryInfo {
                id,
                mode,
                received_at: 0,
                graph_name: graph.to_string(),
                query: format!("q{id}"),
                start: Instant::now(),
            },
        }
    }

    /// cancelled in the queue at the moment its turn comes: it either runs with its flag set or not at all
    #[test]
    fn a_query_cancelled_in_the_queue_never_starts() {
        for _ in 0..300 {
            let holder = QueryPermit::acquire("t_cancel_race", "w", QueryMode::Write).unwrap();
            let waiter = std::thread::spawn(|| match QueryPermit::acquire("t_cancel_race", "w2", QueryMode::Write) {
                Ok(_permit) => graph::cancel::current().is_some_and(|flag| flag.load(Ordering::Relaxed)),
                Err(_) => true,
            });
            let id = loop {
                if let Some(q) = snapshot_waiting().iter().find(|q| q.graph_name == "t_cancel_race") {
                    break q.id;
                }
                std::thread::yield_now();
            };
            // the two at once, as the client watch and a query that ends would do it
            assert!(cancel_waiting(id));
            drop(holder);
            assert!(waiter.join().unwrap(), "it ran although it was cancelled");
        }
    }

    /// a crowd far past the slots: everyone gets a turn, soon, and nothing is left behind
    #[test]
    fn a_crowd_is_served() {
        let began = Instant::now();
        let threads: Vec<_> = (0..400)
            .map(|i| {
                std::thread::spawn(move || {
                    let mode = if i % 10 == 0 { QueryMode::Write } else { QueryMode::Read };
                    let permit = QueryPermit::acquire(&format!("crowd{}", i % 3), "q", mode).expect("a turn");
                    std::thread::sleep(Duration::from_millis(1));
                    drop(permit);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        assert!(!snapshot_waiting().iter().any(|q| q.graph_name.starts_with("crowd")));
        assert!(!snapshot_running().iter().any(|q| q.graph_name.starts_with("crowd")));
    }

    /// a waiter is let in when the queries before it become long, though none of them ends
    #[test]
    fn a_waiter_gets_in_when_the_slots_are_given_up() {
        let held: Vec<_> = (0..worker_limit()).map(|_| QueryPermit::acquire("slots", "long", QueryMode::Read).unwrap()).collect();
        let t = std::thread::spawn(|| {
            let began = Instant::now();
            let permit = QueryPermit::acquire("slots", "short", QueryMode::Read).unwrap();
            drop(permit);
            began.elapsed()
        });
        assert!(t.join().unwrap() < Duration::from_secs(5));
        drop(held);
    }

    /// long reads filling every slot do not hold up a short read of the same graph
    #[test]
    fn a_long_query_gives_up_its_slot() {
        let mut state = SchedulerState::default();
        for id in 0..worker_limit() as u64 {
            state.running.push(running(id, "hot", QueryMode::Read));
        }
        let short = waiting(1000, "hot", QueryMode::Read);
        assert!(!ticket_is_eligible(&state, &short), "every slot is held by a query that has just begun");
        assert!(next_slot_freed(&state).is_some(), "and the waiter knows when to look again");
        state.running[0].info.start -= LONG;
        assert!(ticket_is_eligible(&state, &short));
        for id in 0..running_limit() as u64 {
            let mut long = running(2000 + id, "hot", QueryMode::Read);
            long.info.start -= LONG;
            state.running.push(long);
        }
        assert!(!ticket_is_eligible(&state, &short), "there is still a limit to how many run at once");
        assert!(ticket_is_eligible(&state, &waiting(1001, "cold", QueryMode::Read)));
    }

    #[test]
    fn cold_graph_beats_hot_graph_when_both_are_waiting() {
        let mut state = SchedulerState::default();
        state.running.push(running(1, "hot", QueryMode::Read));
        state.running.push(running(2, "hot", QueryMode::Read));
        state.waiting.push_back(waiting(3, "hot", QueryMode::Read));
        state.waiting.push_back(waiting(4, "cold", QueryMode::Read));

        // With at least one free worker, the cold graph should be selected
        // because it currently has zero running queries.
        if worker_limit() > state.running.len() {
            assert_eq!(next_eligible_waiter_index(&state), Some(1));
        }
    }

    #[test]
    fn second_writer_on_same_graph_waits() {
        let mut state = SchedulerState::default();
        state.running.push(running(1, "g", QueryMode::Write));
        state.waiting.push_back(waiting(2, "g", QueryMode::Write));
        assert!(!ticket_is_eligible(&state, &state.waiting[0]));
    }

    #[test]
    fn writer_can_overlap_existing_mvcc_reader() {
        let mut state = SchedulerState::default();
        state.running.push(running(1, "g", QueryMode::Read));
        state.waiting.push_back(waiting(2, "g", QueryMode::Write));
        if worker_limit() > state.running.len() {
            assert!(ticket_is_eligible(&state, &state.waiting[0]));
        }
    }

    #[test]
    fn a_reader_starts_whatever_the_writers_of_its_graph_do() {
        let mut state = SchedulerState::default();
        state.running.push(running(1, "g", QueryMode::Write));
        state.waiting.push_back(waiting(2, "g", QueryMode::Write));
        state.waiting.push_back(waiting(3, "g", QueryMode::Read));
        assert_eq!(next_eligible_waiter_index(&state), Some(1), "the read runs; the second write waits for the first");
    }

    #[test]
    fn long_reads_in_every_slot_hold_up_neither_writes_nor_other_graphs() {
        let mut state = SchedulerState::default();
        for id in 0..worker_limit() as u64 {
            state.running.push(running(id, "hot", QueryMode::Read));
        }
        state.waiting.push_back(waiting(100, "hot", QueryMode::Read));
        assert_eq!(next_eligible_waiter_index(&state), None, "one more read of the busy graph waits");
        state.waiting.push_back(waiting(101, "hot", QueryMode::Write));
        assert_eq!(next_eligible_waiter_index(&state), Some(1), "its write does not");
        state.waiting.pop_back();
        state.waiting.push_back(waiting(102, "cold", QueryMode::Read));
        assert_eq!(next_eligible_waiter_index(&state), Some(1), "nor does another graph's read");
    }

    #[test]
    fn different_graph_can_run_while_writer_is_active() {
        let mut state = SchedulerState::default();
        state.running.push(running(1, "a", QueryMode::Write));
        state.waiting.push_back(waiting(2, "b", QueryMode::Read));
        if worker_limit() > state.running.len() {
            assert!(ticket_is_eligible(&state, &state.waiting[0]));
        }
    }

    #[test]
    fn a_running_query_carries_a_cancel_flag_and_cancel_sets_it() {
        let permit = QueryPermit::acquire("t_cancel_running", "MATCH (n) RETURN n", QueryMode::Read).unwrap();
        let flag = graph::cancel::current().expect("the permit puts a cancel flag on its thread");
        assert!(!flag.load(Ordering::Relaxed));
        let id = snapshot_running().into_iter().find(|q| q.graph_name == "t_cancel_running").unwrap().id;
        assert!(cancel(id));
        assert!(flag.load(Ordering::Relaxed));
        drop(permit);
        assert!(graph::cancel::current().is_none(), "the flag leaves the thread with the permit");
        assert!(!cancel(id), "a finished query is no longer there to cancel");
    }

    #[test]
    fn a_waiting_query_can_be_cancelled_out_of_the_queue() {
        let holder = QueryPermit::acquire("t_cancel_waiting", "CREATE (n)", QueryMode::Write).unwrap();
        let waiter = std::thread::spawn(|| QueryPermit::acquire("t_cancel_waiting", "CREATE (m)", QueryMode::Write).map(|_| ()));
        let id = loop {
            if let Some(w) = snapshot_waiting().into_iter().find(|q| q.graph_name == "t_cancel_waiting") { break w.id; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(cancel_waiting(id));
        let got = waiter.join().unwrap();
        assert!(got.is_err_and(|e| e.contains("cancelled")), "the queued writer returns an error instead of waiting on");
        assert!(snapshot_waiting().iter().all(|q| q.graph_name != "t_cancel_waiting"));
        drop(holder);
    }
}
