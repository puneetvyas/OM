//! Exit-first rate limiter for one account (`RSK-8`, `STP-1`, `ADR-20`).
//!
//! - Crate-private: only `AccountExecutor` can enqueue, dequeue or spend capacity.
//! - Accepts only an [`AdmittedOrder`], which binds the approval to the persisted order.
//! - Enforces both the per-second and per-minute caps on monotonic sliding windows.
//! - Keeps a separate exit lane, so queued entries can never crowd out a stop or Flatten close.
//! - Knows capacity and priority only. Whether an order may still be sent, including its deadline,
//!   is decided by the executor (see `execution::revalidation`).

use crate::execution::AdmittedOrder;
use om_domain::{OmConfig, OrderRole};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration as StdDuration, Instant};
use thiserror::Error;
use uuid::Uuid;

const PER_SECOND: StdDuration = StdDuration::from_secs(1);
const PER_MINUTE: StdDuration = StdDuration::from_secs(60);

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RateLimitError {
    #[error("{lane} rate-limit queue is full (capacity {capacity})")]
    QueueFull { lane: &'static str, capacity: usize },
    #[error("invalid rate-limit configuration: {0}")]
    InvalidConfig(String),
}

/// Which cap is currently exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateLimitWaitReason {
    PerSecondCap,
    PerMinuteCap,
}

/// Read-only view of an account's queue, safe to show in a UI or health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueStats {
    pub queued_entries: usize,
    pub queued_exits: usize,
    pub available_slots: u32,
}

impl QueueStats {
    pub fn total_queued(&self) -> usize {
        self.queued_entries + self.queued_exits
    }
}

pub(crate) struct RateLimitQueue {
    max_orders_per_sec: u32,
    max_orders_per_min: u32,
    max_entry_queue_depth: usize,
    max_exit_queue_depth: usize,
    flatten_queue: VecDeque<AdmittedOrder>,
    exit_queue: VecDeque<AdmittedOrder>,
    entry_queue: VecDeque<AdmittedOrder>,
    /// Times of recent broker mutations, oldest first, covering the last minute.
    spent: VecDeque<Instant>,
}

impl RateLimitQueue {
    pub const MAX_ENTRY_QUEUE_DEPTH: usize = 256;
    pub const MAX_EXIT_QUEUE_DEPTH: usize = 128;

    pub fn from_config(config: &OmConfig) -> Result<Self, RateLimitError> {
        let mut queue = Self {
            max_orders_per_sec: 0,
            max_orders_per_min: 0,
            max_entry_queue_depth: Self::MAX_ENTRY_QUEUE_DEPTH,
            max_exit_queue_depth: Self::MAX_EXIT_QUEUE_DEPTH,
            flatten_queue: VecDeque::new(),
            exit_queue: VecDeque::new(),
            entry_queue: VecDeque::new(),
            spent: VecDeque::new(),
        };
        queue.sync_limits(config)?;
        Ok(queue)
    }

    /// Adopts the caps of the current configuration, so a tightened limit applies to
    /// orders that are already queued.
    pub fn sync_limits(&mut self, config: &OmConfig) -> Result<(), RateLimitError> {
        let per_sec = config.risk.internal_max_orders_per_sec;
        let per_min = config.broker.zerodha_limits.max_orders_per_min;
        let ttl = config.risk.queue_ttl_secs;
        if per_sec == 0 || per_sec > 10 {
            return Err(RateLimitError::InvalidConfig(format!(
                "max_orders_per_sec must be in 1..=10 (got {per_sec})"
            )));
        }
        if per_min == 0 || ttl == 0 {
            return Err(RateLimitError::InvalidConfig(
                "max_orders_per_min and queue_ttl_secs must be > 0".into(),
            ));
        }
        self.max_orders_per_sec = per_sec;
        self.max_orders_per_min = per_min;
        Ok(())
    }

    pub fn total_queued(&self) -> usize {
        self.flatten_queue.len() + self.exit_queue.len() + self.entry_queue.len()
    }

    pub fn queued_exits_len(&self) -> usize {
        self.flatten_queue.len() + self.exit_queue.len()
    }

    pub fn contains(&self, internal_id: Uuid) -> bool {
        self.lanes()
            .any(|lane| lane.iter().any(|o| o.internal_id() == internal_id))
    }

    pub fn stats(&self, now_mono: Instant) -> QueueStats {
        QueueStats {
            queued_entries: self.entry_queue.len(),
            queued_exits: self.queued_exits_len(),
            available_slots: self.available_slots(now_mono),
        }
    }

    /// Adds an admitted order to its lane (`Flatten`, then other exits, then entries).
    pub fn enqueue(&mut self, admitted: AdmittedOrder) -> Result<(), RateLimitError> {
        let (lane, len, capacity) = if is_exit(&admitted) {
            ("exit", self.queued_exits_len(), self.max_exit_queue_depth)
        } else {
            ("entry", self.entry_queue.len(), self.max_entry_queue_depth)
        };
        if len >= capacity {
            return Err(RateLimitError::QueueFull { lane, capacity });
        }
        self.lane_of(&admitted).push_back(admitted);
        Ok(())
    }

    /// Puts back an order that was dequeued but certainly not sent. Its deadline is unchanged.
    pub fn return_unsent(&mut self, admitted: AdmittedOrder) {
        self.lane_of(&admitted).push_front(admitted);
    }

    /// Removes one order from whichever lane holds it.
    pub fn withdraw(&mut self, internal_id: Uuid) -> Option<AdmittedOrder> {
        for lane in [
            &mut self.flatten_queue,
            &mut self.exit_queue,
            &mut self.entry_queue,
        ] {
            if let Some(i) = lane.iter().position(|o| o.internal_id() == internal_id) {
                return lane.remove(i);
            }
        }
        None
    }

    /// Removes every queued entry (`STP-1`). Exits stay queued.
    pub fn purge_entries(&mut self) -> Vec<AdmittedOrder> {
        self.entry_queue.drain(..).collect()
    }

    /// Counts one broker mutation: a placement, modify or cancel.
    ///
    /// Pass the time the call *returned*. A broker that answered had received the request by then,
    /// so the cap also holds as the broker counts it. A time read before the call frees the slot
    /// too early whenever the request is slow to arrive. After a timeout the request may still
    /// arrive later, and nothing here can tell.
    pub fn record_mutation(&mut self, now_mono: Instant) {
        self.prune(now_mono);
        self.spent.push_back(now_mono);
    }

    /// The cap that leaves no free slot right now, if any.
    pub fn saturated(&self, now_mono: Instant) -> Option<RateLimitWaitReason> {
        if self.spent_within(now_mono, PER_SECOND) >= self.max_orders_per_sec {
            Some(RateLimitWaitReason::PerSecondCap)
        } else if self.spent_within(now_mono, PER_MINUTE) >= self.max_orders_per_min {
            Some(RateLimitWaitReason::PerMinuteCap)
        } else {
            None
        }
    }

    pub fn available_slots(&self, now_mono: Instant) -> u32 {
        let sec = self
            .max_orders_per_sec
            .saturating_sub(self.spent_within(now_mono, PER_SECOND));
        let min = self
            .max_orders_per_min
            .saturating_sub(self.spent_within(now_mono, PER_MINUTE));
        sec.min(min)
    }

    /// Takes the next order by priority. It spends no capacity until the caller has sent it and
    /// called [`Self::record_mutation`].
    pub fn pop_next(&mut self) -> Option<AdmittedOrder> {
        self.flatten_queue
            .pop_front()
            .or_else(|| self.exit_queue.pop_front())
            .or_else(|| self.entry_queue.pop_front())
    }

    fn lanes(&self) -> impl Iterator<Item = &VecDeque<AdmittedOrder>> {
        [&self.flatten_queue, &self.exit_queue, &self.entry_queue].into_iter()
    }

    fn lane_of(&mut self, admitted: &AdmittedOrder) -> &mut VecDeque<AdmittedOrder> {
        if !is_exit(admitted) {
            &mut self.entry_queue
        } else if admitted.order().role == OrderRole::Flatten {
            &mut self.flatten_queue
        } else {
            &mut self.exit_queue
        }
    }

    fn spent_within(&self, now_mono: Instant, window: StdDuration) -> u32 {
        self.spent
            .iter()
            .rev()
            .take_while(|t| !elapsed_at_least(**t, now_mono, window))
            .count() as u32
    }

    fn prune(&mut self, now_mono: Instant) {
        while self
            .spent
            .front()
            .is_some_and(|t| elapsed_at_least(*t, now_mono, PER_MINUTE))
        {
            self.spent.pop_front();
        }
    }
}

fn elapsed_at_least(t: Instant, now: Instant, window: StdDuration) -> bool {
    now.checked_duration_since(t).is_some_and(|d| d >= window)
}

/// Exit priority needs both an exit role and the gate's own finding that the order reduces risk.
fn is_exit(admitted: &AdmittedOrder) -> bool {
    admitted.approved().constraints().must_reduce_risk
        && matches!(
            admitted.order().role,
            OrderRole::Flatten | OrderRole::ExitOrStop
        )
}

#[cfg(test)]
mod tests;
