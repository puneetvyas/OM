//! Setting up the Paper Engine and, for offline sessions, its prices.

use super::settings::Settings;
use chrono::Utc;
use om_broker::{MarketCalendar, MarketTick, TickMode};
use om_core::MarketHub;
use om_domain::{Exchange, Money, Price};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::Ledger;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Opens the account's Paper book, registers today's instruments and connects it to live prices.
///
/// The book is saved after every change. Without that a restart would empty it while the ledger
/// still records the trades, and the two would never agree again.
pub fn open(
    settings: &Settings,
    starting_cash: Money,
    calendar: MarketCalendar,
    ledger: &Ledger,
    hub: &Arc<MarketHub>,
) -> Result<Arc<PaperBrokerAdapter>, String> {
    let config = PaperEngineConfig::with_capital(&settings.account_id, starting_cash);
    let paper = PaperBrokerAdapter::load_from_ledger(config, calendar, ledger, Utc::now())
        .and_then(|p| p.with_auto_save_path(settings.paper_book_path()))
        .map_err(|e| format!("cannot open the Paper book: {e}"))?;
    let paper = Arc::new(paper);

    let master = hub.instruments();
    for inst in master.iter() {
        // Contracts of unknown size stay unregistered: Paper would book the wrong P&L.
        if let Some(meta) = master.meta(inst.exchange, &inst.tradingsymbol) {
            paper.register_instrument_with_multiplier(
                inst.exchange,
                &inst.tradingsymbol,
                inst.instrument_token,
                meta.is_option,
                meta.tick_size,
                meta.contract_multiplier,
            );
        }
    }

    let (engine, prices) = (Arc::clone(&paper), Arc::downgrade(hub));
    hub.register_tick_observer(Arc::new(move |tick| {
        let Some(inst) = prices
            .upgrade()
            .and_then(|hub| hub.find_instrument_by_token(tick.instrument_token))
        else {
            return;
        };
        // An instrument Paper does not know has no Paper orders to fill.
        let _ = engine.on_market_tick(inst.exchange, &inst.tradingsymbol, tick.clone());
    }));
    Ok(paper)
}

/// Fixed prices for offline Paper sessions, repeated every second so they do not go stale.
pub struct SimulatedPrices(Vec<(u64, Price)>);

impl SimulatedPrices {
    /// Parses `EXCHANGE:SYMBOL=PRICE,...`. Any mistake is an error: a skipped entry would look
    /// like an instrument with no price.
    pub fn parse(raw: &str, hub: &MarketHub) -> Result<Self, String> {
        raw.split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let invalid =
                    |why: &str| format!("OM_PAPER_SEED_QUOTES entry '{entry}' is invalid: {why}");
                let (name, price) = entry
                    .split_once('=')
                    .ok_or_else(|| invalid("expected EXCHANGE:SYMBOL=PRICE"))?;
                let (exchange, symbol) = name
                    .split_once(':')
                    .ok_or_else(|| invalid("expected EXCHANGE:SYMBOL=PRICE"))?;
                let exchange: Exchange =
                    serde_json::from_value(exchange.trim().to_ascii_uppercase().into())
                        .map_err(|_| invalid("unknown exchange"))?;
                let price = Price::from_str_exact(price.trim())
                    .map_err(|_| invalid("price is not a number"))?;
                let inst = hub.find_instrument(exchange, symbol).ok_or_else(|| {
                    if hub.instruments().is_empty() {
                        invalid(
                            "no instrument list is loaded. Download \
                                 https://api.kite.trade/instruments to instruments.csv in the OM \
                                 folder, or set OM_DEMO=1 to use sample data",
                        )
                    } else {
                        invalid("not in today's instrument list")
                    }
                })?;
                Ok((inst.instrument_token, price))
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    pub fn publish(&self, hub: &MarketHub) {
        for &(token, price) in &self.0 {
            hub.ingest_simulated_tick(simulated_tick(token, price), Instant::now());
        }
    }

    pub async fn run(self, hub: Arc<MarketHub>, mut shutdown: watch::Receiver<bool>) {
        let mut every_second = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = every_second.tick() => self.publish(&hub),
            }
        }
    }
}

fn simulated_tick(instrument_token: u64, price: Price) -> MarketTick {
    let now = Utc::now();
    MarketTick {
        instrument_token,
        mode: TickMode::Ltp,
        tradable: true,
        last_price: price,
        last_traded_qty: None,
        average_traded_price: None,
        volume_traded: None,
        total_buy_qty: None,
        total_sell_qty: None,
        open: None,
        high: None,
        low: None,
        close: None,
        oi: None,
        oi_day_high: None,
        oi_day_low: None,
        last_trade_time_utc: Some(now),
        exchange_timestamp_utc: Some(now),
        depth_buy: Vec::new(),
        depth_sell: Vec::new(),
        received_utc: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_broker::{BrokerAdapter, PlaceOrderRequest};
    use om_domain::{ClientTag, Instrument, OrderSource, OrderType, Product, Side, Validity};
    use om_storage::SecretString;
    use rust_decimal::Decimal;
    use uuid::Uuid;

    fn hub_with_infy() -> Arc<MarketHub> {
        let hub = Arc::new(MarketHub::new(5, MarketCalendar::default(), None));
        let infy = Instrument {
            instrument_token: 408065,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            name: None,
            instrument_type: "EQ".into(),
            segment: "NSE".into(),
            expiry: None,
            strike: None,
            lot_size: 1,
            tick_size: Decimal::new(5, 2),
            valid_date: Utc::now().date_naive(),
        };
        hub.load_instruments(vec![infy], None);
        hub
    }

    #[test]
    fn the_paper_book_survives_a_restart() {
        let home = std::env::temp_dir().join(format!("om-paper-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let settings = Settings {
            demo: false,
            socket: home.join("core.sock"),
            account_id: "A".into(),
            in_memory_history: true,
            simulated_quotes: None,
            instruments_csv: None,
            kite_callback_port: om_core::DEFAULT_KITE_CALLBACK_PORT,
            home: home.clone(),
        };
        let ledger = Ledger::open_in_memory(SecretString::new("key"), None).unwrap();
        let start = |hub: &Arc<MarketHub>| {
            let cash = Money::new(100_000.into());
            open(&settings, cash, MarketCalendar::default(), &ledger, hub).unwrap()
        };

        let paper = start(&hub_with_infy());
        paper
            .place_order(&PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: ClientTag::parse("RESTART1").unwrap(),
                source: OrderSource::Cli,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::CNC,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 1,
                price: Some(Price::from_str_exact("1500").unwrap()),
                trigger_price: None,
                market_protection: None,
                confirm: true,
            })
            .unwrap();
        drop(paper);

        let restarted = start(&hub_with_infy());
        assert_eq!(restarted.fetch_orders().unwrap().items.len(), 1);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_mistyped_simulated_price_stops_startup() {
        let hub = hub_with_infy();
        assert!(SimulatedPrices::parse("NSE:INFY=1500, ", &hub).is_ok());
        for bad in ["NSE:INFY", "NSE:INFY=abc", "XXX:INFY=1", "NSE:NOPE=1"] {
            assert!(SimulatedPrices::parse(bad, &hub).is_err(), "{bad}");
        }
        let empty = MarketHub::new(5, MarketCalendar::default(), None);
        let Err(error) = SimulatedPrices::parse("NSE:INFY=1500", &empty) else {
            panic!("a price without an instrument list was accepted");
        };
        assert!(error.contains("api.kite.trade/instruments"), "{error}");
    }
}
