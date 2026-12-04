//! Briefs being sent right now, so no other caller sends them again.
//!
//! A brief's first send can outlast the timer's retry grace (a slow judge
//! or relay). Each sender claims the brief's `brief_pending` id for the
//! whole send; the timer skips claimed ids instead of waiting for them. The
//! set lives in memory: a send cut short by a stop is retried after restart.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};

/// The `brief_pending` ids whose send is in progress.
#[derive(Debug, Default)]
pub struct BriefsInFlight(Mutex<HashSet<i64>>);

impl BriefsInFlight {
    /// Claims `pending` for one send, or `None` if another send holds it.
    /// The claim is released when the returned guard is dropped, even if
    /// the send fails, panics, or its task is cancelled.
    pub fn claim(&self, pending: i64) -> Option<BriefClaim<'_>> {
        // The set's lock is released before any guard exists: a guard
        // dropped under it would deadlock, and one built for a refused
        // claim would release another send's brief.
        let claimed = self.ids().insert(pending);
        claimed.then(|| BriefClaim { set: self, pending })
    }

    fn ids(&self) -> MutexGuard<'_, HashSet<i64>> {
        // The set holds plain ids, so a panic elsewhere cannot leave it
        // inconsistent: recover it rather than fail every later send.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One brief's claim; dropping it releases the brief.
#[derive(Debug)]
pub struct BriefClaim<'a> {
    set: &'a BriefsInFlight,
    pending: i64,
}

impl Drop for BriefClaim<'_> {
    fn drop(&mut self) {
        self.set.ids().remove(&self.pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claimed_brief_cannot_be_claimed_again_until_released() {
        let in_flight = BriefsInFlight::default();

        let first = in_flight.claim(7);

        assert!(first.is_some());
        assert!(in_flight.claim(7).is_none(), "held by the first send");
        assert!(in_flight.claim(8).is_some(), "other briefs are free");
        drop(first);
        assert!(in_flight.claim(7).is_some(), "released with its guard");
    }
}
