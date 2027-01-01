//! Single consumer of the history queue. Flush and shutdown are ordered barriers.
use super::{SinkMetrics, SinkWork};
use om_market_history::{MarketHistoryError, MarketHistoryStore};
use std::sync::{atomic::Ordering, mpsc::Receiver};

const BATCH_SIZE: usize = 128;

/// Keep the first failure for the next caller and the latest for ongoing diagnostics.
#[derive(Default)]
struct WriteFailures(Option<String>);

impl WriteFailures {
    fn observe<T>(&mut self, result: Result<T, MarketHistoryError>, metrics: &SinkMetrics) {
        if let Err(error) = result {
            metrics.write_errors.fetch_add(1, Ordering::Relaxed);
            let message = error.to_string();
            self.0.get_or_insert_with(|| message.clone());
            if let Ok(mut last) = metrics.last_error.lock() {
                *last = Some(message);
            }
        }
    }

    fn report(&mut self) -> Result<(), String> {
        self.0.take().map_or(Ok(()), Err)
    }
}

enum BatchEnd {
    Drain,
    Flush(std::sync::mpsc::Sender<Result<(), String>>),
    Shutdown,
}

pub(super) fn run(rx: Receiver<SinkWork>, store: &dyn MarketHistoryStore, metrics: &SinkMetrics) {
    let mut failures = WriteFailures::default();
    let mut ticks = Vec::new();
    let mut candles = Vec::new();
    loop {
        let mut item = rx.recv().unwrap_or(SinkWork::Shutdown);
        let barrier = loop {
            match item {
                SinkWork::Tick(tick) => ticks.push(tick),
                SinkWork::Candle(candle) => candles.push(candle),
                SinkWork::Flush(ack) => break BatchEnd::Flush(ack),
                SinkWork::Shutdown => break BatchEnd::Shutdown,
            }
            if ticks.len() + candles.len() == BATCH_SIZE {
                break BatchEnd::Drain;
            }
            let Ok(next) = rx.try_recv() else {
                break BatchEnd::Drain;
            };
            item = next;
        };
        if !ticks.is_empty() {
            failures.observe(store.append_ticks(&ticks), metrics);
            ticks.clear();
        }
        if !candles.is_empty() {
            failures.observe(store.upsert_candles(&candles), metrics);
            candles.clear();
        }
        match barrier {
            BatchEnd::Drain => {}
            BatchEnd::Flush(ack) => {
                failures.observe(store.flush(), metrics);
                let _ = ack.send(failures.report());
            }
            BatchEnd::Shutdown => {
                failures.observe(store.flush(), metrics);
                return;
            }
        }
    }
}
