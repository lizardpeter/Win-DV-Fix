//! The cancel flag of the request this thread is serving. The host sets it when it admits a query (the scheduler permit) and
//! clears it when the query ends; a `Runtime` built on the thread picks it up and checks it wherever it checks its deadline.
use std::{cell::RefCell, sync::{Arc, atomic::AtomicBool}};

thread_local! { static CURRENT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) }; }

pub fn set(flag: Option<Arc<AtomicBool>>) -> Option<Arc<AtomicBool>> { CURRENT.with(|c| c.replace(flag)) }
pub fn current() -> Option<Arc<AtomicBool>> { CURRENT.with(|c| c.borrow().clone()) }
