//! Which instruments get a WebSocket slot, and postbacks held back during start-up.

use om_domain::BrokerOrderSnapshot;
use std::collections::{BTreeMap, VecDeque};

/// WS-Buffer-First postback buffer used during cold boot and reconnect (`ADR-09`).
#[derive(Debug, Default)]
pub struct WsPostbackBuffer {
    buffering: bool,
    queue: VecDeque<BrokerOrderSnapshot>,
}

impl WsPostbackBuffer {
    pub fn start_buffering(&mut self) {
        self.buffering = true;
    }

    pub fn is_buffering(&self) -> bool {
        self.buffering
    }

    pub fn push(&mut self, postback: BrokerOrderSnapshot) {
        self.queue.push_back(postback);
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn finish_and_drain(&mut self) -> Vec<BrokerOrderSnapshot> {
        self.buffering = false;
        self.queue.drain(..).collect()
    }
}

/// Priority tier for WebSocket token allocation under Zerodha's 3,000/conn × 3-conn cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SubscriptionPriority {
    Watchlist = 1,
    ActivePanel = 2,
    OpenPositionOrOrder = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionAllocation {
    pub connections: Vec<Vec<u64>>,
    pub dropped_tokens: Vec<u64>,
}

/// Allocates streaming tokens across Zerodha WebSocket connections by priority.
pub struct SubscriptionAllocator {
    max_per_connection: usize,
    max_connections: usize,
}

impl SubscriptionAllocator {
    pub fn new(max_per_connection: usize, max_connections: usize) -> Self {
        Self {
            max_per_connection,
            max_connections,
        }
    }

    pub fn allocate(&self, requested: &[(u64, SubscriptionPriority)]) -> SubscriptionAllocation {
        let mut best: BTreeMap<u64, SubscriptionPriority> = BTreeMap::new();
        for &(tok, prio) in requested {
            best.entry(tok)
                .and_modify(|p| {
                    if prio > *p {
                        *p = prio;
                    }
                })
                .or_insert(prio);
        }

        let mut ordered: Vec<(u64, SubscriptionPriority)> = best.into_iter().collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let cap = self.max_per_connection.saturating_mul(self.max_connections);
        let mut connections: Vec<Vec<u64>> = Vec::new();
        let mut dropped_tokens = Vec::new();

        for (idx, (tok, _)) in ordered.into_iter().enumerate() {
            if idx >= cap {
                dropped_tokens.push(tok);
                continue;
            }
            let conn_idx = idx / self.max_per_connection;
            if connections.len() <= conn_idx {
                connections.push(Vec::with_capacity(self.max_per_connection.min(256)));
            }
            connections[conn_idx].push(tok);
        }

        SubscriptionAllocation {
            connections,
            dropped_tokens,
        }
    }
}
