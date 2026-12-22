//! Whether whoever asked for a query is still there.
//!
//! A read whose client has gone (a closed page, a proxy that gave up) is stopped: it used to run on to its deadline for
//! nobody. Only reads: a write finishes, since its client may count on it, and so does a plug-in call, whose work (loading
//! the graph) serves the next caller as well.
//!
//! One thread looks at the sockets of the reads that are waiting or running, a few times a second. It never reads from
//! them, and never blocks on them.
use crate::query_scheduler;
use parking_lot::{Condvar, Mutex};
use std::{
    cell::RefCell,
    collections::HashMap,
    net::TcpStream,
    sync::{Arc, LazyLock, Once},
    time::Duration,
};

const LOOK_EVERY: Duration = Duration::from_millis(250);

thread_local! {
    static CLIENT: RefCell<Option<Arc<TcpStream>>> = const { RefCell::new(None) };
}

struct Watched {
    reads: Mutex<HashMap<u64, Arc<TcpStream>>>,
    added: Condvar,
}

static WATCHED: LazyLock<Watched> = LazyLock::new(|| Watched { reads: Mutex::new(HashMap::new()), added: Condvar::new() });

/// While it lives, this thread works for a client (or for none); then for whom it did before.
pub(crate) struct WorkingFor(Option<Arc<TcpStream>>);

/// This thread now works for the client at the other end of `stream`.
pub(crate) fn work_for(stream: &TcpStream) -> WorkingFor {
    WorkingFor(CLIENT.replace(stream.try_clone().ok().map(Arc::new)))
}

/// What this thread does now is not only for its client: it goes on if the client leaves.
pub(crate) fn work_for_all() -> WorkingFor {
    WorkingFor(CLIENT.take())
}

impl Drop for WorkingFor {
    fn drop(&mut self) {
        CLIENT.set(self.0.take());
    }
}

/// While it lives, the query with this id is cancelled if its client leaves.
pub(crate) struct Watch(u64);

/// None when this thread works for no client (a plug-in, a test, a server task).
pub(crate) fn watch(query: u64) -> Option<Watch> {
    let stream = CLIENT.with_borrow(Clone::clone)?;
    static START: Once = Once::new();
    START.call_once(|| {
        std::thread::Builder::new().name("client-watch".into()).spawn(look).expect("start the client watch");
    });
    let mut reads = WATCHED.reads.lock();
    reads.insert(query, stream);
    if reads.len() == 1 {
        WATCHED.added.notify_one();
    }
    Some(Watch(query))
}

impl Drop for Watch {
    fn drop(&mut self) {
        WATCHED.reads.lock().remove(&self.0);
    }
}

fn look() {
    loop {
        // most queries are over before they are looked at once
        std::thread::sleep(LOOK_EVERY);
        let watched: Vec<(u64, Arc<TcpStream>)> = {
            let mut reads = WATCHED.reads.lock();
            while reads.is_empty() {
                WATCHED.added.wait(&mut reads);
            }
            reads.iter().map(|(id, s)| (*id, Arc::clone(s))).collect()
        };
        for (id, stream) in watched {
            // once cancelled it is no longer watched; a query between the queue and its start is found the next time
            if gone(&stream) && (query_scheduler::cancel(id) || query_scheduler::cancel_waiting(id)) {
                WATCHED.reads.lock().remove(&id);
            }
        }
    }
}

/// The other end has closed or reset the connection. Data it sent beyond its request does not hide that where the system
/// says so (Linux, Windows).
fn gone(stream: &TcpStream) -> bool {
    match sys::state(stream) {
        sys::State::Quiet => false,
        sys::State::Closed => true,
        // something can be read, so this does not wait: nothing at all is the end of the stream
        sys::State::Readable => match stream.peek(&mut [0u8; 1]) {
            Ok(n) => n == 0,
            Err(e) => !matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted),
        },
    }
}

/// What the system says about a socket, without waiting.
mod sys {
    use std::net::TcpStream;

    pub(super) enum State {
        Quiet,
        Readable,
        Closed,
    }

    #[cfg(unix)]
    pub(super) fn state(stream: &TcpStream) -> State {
        use std::os::fd::AsRawFd;
        #[cfg(target_os = "linux")]
        const PEER_CLOSED: libc::c_short = libc::POLLRDHUP;
        #[cfg(not(target_os = "linux"))]
        const PEER_CLOSED: libc::c_short = 0;
        let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN | PEER_CLOSED, revents: 0 };
        // SAFETY: one valid pollfd, whose descriptor the borrowed stream keeps open.
        if unsafe { libc::poll(&mut fd, 1, 0) } <= 0 {
            State::Quiet
        } else if fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL | PEER_CLOSED) != 0 {
            State::Closed
        } else {
            State::Readable
        }
    }

    #[cfg(windows)]
    pub(super) fn state(stream: &TcpStream) -> State {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, WSAPOLLFD, WSAPoll};
        let mut fd = WSAPOLLFD { fd: stream.as_raw_socket() as _, events: POLLRDNORM, revents: 0 };
        // SAFETY: one valid WSAPOLLFD, whose socket the borrowed stream keeps open.
        if unsafe { WSAPoll(&mut fd, 1, 0) } <= 0 {
            State::Quiet
        } else if fd.revents & (POLLHUP | POLLERR | POLLNVAL) != 0 {
            State::Closed
        } else {
            State::Readable
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_scheduler::{QueryMode, QueryPermit};
    use std::{io::Write, net::TcpListener, time::Instant};

    /// (the client's end, the server's end)
    fn connection() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (client, l.accept().unwrap().0)
    }

    fn cancelled_within(limit: Duration) -> bool {
        let flag = graph::cancel::current().expect("a permit is held");
        let began = Instant::now();
        while began.elapsed() < limit {
            if flag.load(std::sync::atomic::Ordering::Relaxed) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn a_closed_connection_is_seen_and_an_open_one_is_not_taken_for_closed() {
        let (mut client, server) = connection();
        assert!(!gone(&server), "open and silent");
        client.write_all(b"more").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!gone(&server), "open, with something unread");
        let (client2, server2) = connection();
        drop(client2);
        std::thread::sleep(Duration::from_millis(50));
        assert!(gone(&server2));
    }

    #[test]
    fn a_read_stops_when_its_client_leaves() {
        let (client, server) = connection();
        let _working = work_for(&server);
        let permit = QueryPermit::acquire("t_client_read", "r", QueryMode::Read).unwrap();
        assert!(!cancelled_within(Duration::from_millis(700)), "its client is there");
        drop(client);
        assert!(cancelled_within(Duration::from_secs(5)), "its client has left");
        drop(permit);
        assert!(WATCHED.reads.lock().values().all(|s| s.peer_addr().ok() != server.peer_addr().ok()), "nothing is watched after its query");
    }

    #[test]
    fn a_write_and_shared_work_go_on_when_the_client_leaves() {
        let (client, server) = connection();
        let _working = work_for(&server);
        drop(client);
        {
            let _permit = QueryPermit::acquire("t_client_write", "w", QueryMode::Write).unwrap();
            assert!(!cancelled_within(Duration::from_millis(700)), "a write finishes");
        }
        {
            let _shared = work_for_all();
            let _permit = QueryPermit::acquire("t_client_shared", "r", QueryMode::Read).unwrap();
            assert!(!cancelled_within(Duration::from_millis(700)), "a plug-in's read finishes");
        }
        let _permit = QueryPermit::acquire("t_client_after", "r", QueryMode::Read).unwrap();
        assert!(cancelled_within(Duration::from_secs(5)), "and then the thread works for its client again");
    }
}
