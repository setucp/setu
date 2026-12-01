//! Caps on live site-log streams (security review S-M3, S-L6). Each open
//! `GET /api/v1/sites/{id}/logs` keeps one `fetch_logs` in its server's
//! command queue every ~2 s, and a server's agent takes at most
//! 600 polls a minute, so open streams are bounded per operator and per
//! server. A stream holds a [`StreamSlot`] for its lifetime; dropping it
//! (the stream task ending, however it ends) frees the slot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use setu_common::AppError;

/// Live log streams one operator may hold, over all their sessions.
pub const MAX_STREAMS_PER_OPERATOR: usize = 4;
/// Live log streams on one server, over all operators: at one
/// `fetch_logs` per 2 s each, 8 streams use at most 240 of the server's
/// 600 polls a minute, leaving the rest to job commands (which are also
/// delivered first, `next_for`).
pub const MAX_STREAMS_PER_SERVER: usize = 8;

#[derive(Default)]
struct Counts {
    per_operator: HashMap<String, usize>,
    per_server: HashMap<String, usize>,
}

/// The open-stream counters shared by every handler (`Clone` shares
/// them).
#[derive(Clone, Default)]
pub struct LogStreams {
    counts: Arc<Mutex<Counts>>,
}

impl std::fmt::Debug for LogStreams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogStreams").finish_non_exhaustive()
    }
}

impl LogStreams {
    /// Take a slot for a stream `operator_id` opens on `server_id`, or
    /// 429 when either cap is reached (nothing is counted then).
    pub fn open(&self, operator_id: &str, server_id: &str) -> Result<StreamSlot, AppError> {
        let mut counts = self.lock();
        let by_operator = counts.per_operator.get(operator_id).copied().unwrap_or(0);
        if by_operator >= MAX_STREAMS_PER_OPERATOR {
            return Err(AppError::rate_limited(
                "too many open log streams; close one and retry",
            ));
        }
        let by_server = counts.per_server.get(server_id).copied().unwrap_or(0);
        if by_server >= MAX_STREAMS_PER_SERVER {
            return Err(AppError::rate_limited(
                "too many open log streams on this server; retry later",
            ));
        }
        *counts
            .per_operator
            .entry(operator_id.to_string())
            .or_default() += 1;
        *counts.per_server.entry(server_id.to_string()).or_default() += 1;
        Ok(StreamSlot {
            streams: self.clone(),
            operator_id: operator_id.to_string(),
            server_id: server_id.to_string(),
        })
    }

    /// Open streams of `operator_id` and on `server_id` (tests).
    pub fn counts(&self, operator_id: &str, server_id: &str) -> (usize, usize) {
        let counts = self.lock();
        (
            counts.per_operator.get(operator_id).copied().unwrap_or(0),
            counts.per_server.get(server_id).copied().unwrap_or(0),
        )
    }

    // No await while held; a panic while held leaves consistent counts
    // (each update is a single map write), so a poisoned lock is used as is.
    fn lock(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One open stream; dropping it frees the slot (an emptied entry is
/// removed, so the maps hold only live keys).
pub struct StreamSlot {
    streams: LogStreams,
    operator_id: String,
    server_id: String,
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut counts = self.streams.lock();
        release(&mut counts.per_operator, &self.operator_id);
        release(&mut counts.per_server, &self.server_id);
    }
}

fn release(map: &mut HashMap<String, usize>, key: &str) {
    if let Some(n) = map.get_mut(key) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            map.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LogStreams, MAX_STREAMS_PER_OPERATOR, MAX_STREAMS_PER_SERVER};

    #[test]
    fn an_operator_holds_at_most_four_streams_and_a_closed_one_frees_its_slot() {
        let streams = LogStreams::default();
        let mut held: Vec<_> = (0..MAX_STREAMS_PER_OPERATOR)
            .map(|_| streams.open("op", "srv").ok())
            .collect();
        assert!(held.iter().all(Option::is_some));
        assert!(streams.open("op", "srv").is_err());
        // The refused open counted nothing.
        assert_eq!(streams.counts("op", "srv"), (4, 4));
        held.pop();
        assert_eq!(streams.counts("op", "srv"), (3, 3));
        assert!(streams.open("op", "other").is_ok());
        drop(held);
        assert_eq!(streams.counts("op", "srv"), (0, 0));
        assert!(streams.lock().per_operator.is_empty());
        assert!(streams.lock().per_server.is_empty());
    }

    #[test]
    fn a_server_holds_at_most_eight_streams_over_all_operators() {
        let streams = LogStreams::default();
        let held: Vec<_> = (0..MAX_STREAMS_PER_SERVER)
            .map(|i| streams.open(&format!("op{}", i / 2), "srv"))
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        assert_eq!(held.len(), MAX_STREAMS_PER_SERVER);
        let refused = streams.open("fresh", "srv");
        assert!(refused.is_err());
        assert_eq!(streams.counts("fresh", "srv"), (0, 8));
        // Another server is unaffected.
        assert!(streams.open("fresh", "srv2").is_ok());
    }
}
