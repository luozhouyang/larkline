//! Runtime-neutral ports.

pub mod time;

pub use time::{AtomicIdGenerator, Clock, IdGenerator, SystemClock};
