use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, LazyLock,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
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
}

#[derive(Default)]
struct SchedulerState {
    running: Vec<RunningTicket>,
    waiting: VecDeque<WaitingTicket>,
    cancelled_waiters: Vec<u64>,
}

struct Scheduler {
    state: Mutex<SchedulerState>,
    available: Condvar,
}

static NEXT_QUERY_ID: AtomicU64 = AtomicU64::new(1);
static SCHEDULER: LazyLock<Scheduler> = LazyLock::new(|| Scheduler {
    state: Mutex::new(SchedulerState::default()),
    available: Condvar::new(),
});

fn worker_limit() -> usize {
    std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .max(1)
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

fn earlier_waiting_writer(
    state: &SchedulerState,
    index: usize,
    graph_name: &str,
) -> bool {
    state.waiting.iter().take(index).any(|entry| {
        entry.graph_name == graph_name && entry.mode == QueryMode::Write
    })
}

fn ticket_is_eligible(
    state: &SchedulerState,
    index: usize,
    ticket: &WaitingTicket,
) -> bool {
    if state.running.len() >= worker_limit() {
        return false;
    }

    match ticket.mode {
        // MVCC readers execute on detached committed snapshots, so an existing
        // reader does not block a writer from building the next COW version.
        QueryMode::Write => !graph_has_running_writer(state, &ticket.graph_name),
        QueryMode::Read => {
            !graph_has_running_writer(state, &ticket.graph_name)
                && !earlier_waiting_writer(state, index, &ticket.graph_name)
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
    if state.running.len() >= worker_limit() {
        return None;
    }

    state
        .waiting
        .iter()
        .enumerate()
        .filter(|(index, ticket)| ticket_is_eligible(state, *index, ticket))
        .min_by_key(|(index, ticket)| {
            (
                running_on_graph(state, &ticket.graph_name),
                *index,
            )
        })
        .map(|(index, _)| index)
}

fn start_ticket(state: &mut SchedulerState, ticket: WaitingTicket) -> QueryPermit {
    let id = ticket.id;
    let cancel = Arc::new(AtomicBool::new(false));
    // the engine's Runtime built on this thread reads the flag (graph::cancel); the permit's drop restores what was there
    let outer = graph::cancel::set(Some(Arc::clone(&cancel)));
    state.running.push(RunningTicket {
        mode: ticket.mode,
        cancel,
        info: RunningQueryInfo {
            id,
            mode: ticket.mode,
            received_at: ticket.received_at,
            graph_name: ticket.graph_name,
            query: ticket.query,
            start: Instant::now(),
        },
    });
    QueryPermit { id, outer }
}

pub struct QueryPermit {
    id: u64,
    /// the cancel flag this thread carried before the permit (a plug-in call's host query runs inside no other permit: None)
    outer: Option<Arc<AtomicBool>>,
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

/// Mark a waiting query cancelled: its `acquire` returns an error at its next wake.
pub fn cancel_waiting(id: u64) -> bool {
    let mut state = SCHEDULER.state.lock();
    let found = state.waiting.iter().any(|entry| entry.id == id);
    if found { state.cancelled_waiters.push(id); SCHEDULER.available.notify_all(); }
    found
}

impl QueryPermit {
    pub fn acquire(
        graph_name: &str,
        query: &str,
        mode: QueryMode,
    ) -> Result<Self, String> {
        let id = NEXT_QUERY_ID.fetch_add(1, Ordering::Relaxed);
        let received_at = unix_now_secs();
        let enqueued = Instant::now();
        let mut state = SCHEDULER.state.lock();

        let ticket = WaitingTicket {
            id,
            received_at,
            graph_name: graph_name.to_string(),
            query: query.to_string(),
            enqueued,
            mode,
        };

        // Fast path only when no older waiter exists. Once a queue forms, all
        // promotions use the same fairness rule.
        if state.waiting.is_empty()
            && state.running.len() < worker_limit()
            && match mode {
                QueryMode::Write => !graph_has_running_writer(&state, graph_name),
                QueryMode::Read => !graph_has_running_writer(&state, graph_name),
            }
        {
            return Ok(start_ticket(&mut state, ticket));
        }

        if state.waiting.len() >= native_config::max_queued_queries() {
            return Err("Max pending queries exceeded".to_string());
        }

        state.waiting.push_back(ticket);
        // A queued query waits no longer than the limit: it used to wait for ever behind a writer that never finished.
        let give_up = native_config::queue_wait_limit().map(|d| enqueued + d);

        loop {
            let next = next_eligible_waiter_index(&state);
            if let Some(index) = next
                && state.waiting.get(index).is_some_and(|entry| entry.id == id)
            {
                let waiting = state
                    .waiting
                    .remove(index)
                    .expect("selected waiter exists while promoting query");
                let permit = start_ticket(&mut state, waiting);
                SCHEDULER.available.notify_all();
                return Ok(permit);
            }
            if let Some(pos) = state.cancelled_waiters.iter().position(|c| *c == id) {
                state.cancelled_waiters.swap_remove(pos);
                state.waiting.retain(|entry| entry.id != id);
                SCHEDULER.available.notify_all();
                return Err("Query cancelled while it waited in the queue".to_string());
            }
            match give_up {
                None => SCHEDULER.available.wait(&mut state),
                Some(at) => {
                    if Instant::now() >= at {
                        state.waiting.retain(|entry| entry.id != id);
                        let blocker = state.running.iter().find(|entry| entry.info.graph_name == graph_name && entry.mode == QueryMode::Write)
                            .or_else(|| state.running.first())
                            .map(|entry| format!("query {} on {} ({:?}, running {} s)", entry.info.id, entry.info.graph_name, entry.mode, entry.info.start.elapsed().as_secs()))
                            .unwrap_or_else(|| "no running query".to_string());
                        SCHEDULER.available.notify_all();
                        return Err(format!("Query refused: it waited {} s in the queue behind {blocker}", enqueued.elapsed().as_secs()));
                    }
                    SCHEDULER.available.wait_until(&mut state, at);
                }
            }
        }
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
        SCHEDULER.available.notify_all();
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
        assert!(!ticket_is_eligible(&state, 0, &state.waiting[0]));
    }

    #[test]
    fn writer_can_overlap_existing_mvcc_reader() {
        let mut state = SchedulerState::default();
        state.running.push(running(1, "g", QueryMode::Read));
        state.waiting.push_back(waiting(2, "g", QueryMode::Write));
        if worker_limit() > state.running.len() {
            assert!(ticket_is_eligible(&state, 0, &state.waiting[0]));
        }
    }

    #[test]
    fn waiting_writer_blocks_later_same_graph_reader() {
        let mut state = SchedulerState::default();
        state.waiting.push_back(waiting(1, "g", QueryMode::Write));
        state.waiting.push_back(waiting(2, "g", QueryMode::Read));
        assert!(!ticket_is_eligible(&state, 1, &state.waiting[1]));
    }

    #[test]
    fn different_graph_can_run_while_writer_is_active() {
        let mut state = SchedulerState::default();
        state.running.push(running(1, "a", QueryMode::Write));
        state.waiting.push_back(waiting(2, "b", QueryMode::Read));
        if worker_limit() > state.running.len() {
            assert!(ticket_is_eligible(&state, 0, &state.waiting[0]));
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
