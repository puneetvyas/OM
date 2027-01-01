# Third-party material

[Home](../README.md) · [Dependency policy](../deny.toml)

## Rust packages

[Cargo.lock](../Cargo.lock) lists every package and version. [deny.toml](../deny.toml) lists the allowed licences (checked with `cargo deny`). Most packages are under MIT or Apache-2.0, some under BSD, ISC, Zlib, Unicode or CC0 terms. The web root certificates are under CDLA-Permissive-2.0.

Most of these licences ask that their text travels with a compiled program. OM publishes source only. **Before distributing a binary, generate the full notices**, for example with `cargo about`.

SQLite and, in the optional history store, DuckDB are compiled in. SQLite is in the public domain. DuckDB is under MIT.

## Data

| File | Source | Note |
| --- | --- | --- |
| [holidays.toml](../config/holidays.toml) | NSE and MCX circulars | Facts retyped by hand. Provisional years are marked |
| [charges.toml](../config/charges.toml) | Zerodha's published charges and statutory rates | To be checked against a real contract note before live trading |
| [demo-instruments.csv](../config/demo-instruments.csv) | Names and numbers from Zerodha's public instrument list | The prices are invented |
| Broker replies in tests | Written from Zerodha's public API documentation | No real account data |

Zerodha, Kite and the exchange names belong to their owners. OM is not affiliated with them.

## Reference

| Source | Used for |
| --- | --- |
| NSE [holidays](https://www.nseindia.com/resources/exchange-communication-holidays) and [circulars](https://www.nseindia.com/resources/exchange-communication-circulars) | [Calendar](../config/holidays.toml) |
| Kite Connect [instruments](https://kite.trade/docs/connect/v3/market-quotes/) and [streaming](https://kite.trade/docs/connect/v3/websocket/) | [Instrument loader](../crates/om-broker/src/instruments.rs), [feed decoder](../crates/om-broker/src/kite_ws.rs) |
| Kite Connect [orders](https://kite.trade/docs/connect/v3/orders/) and the [Kite CLI](https://github.com/zerodha/kite-cli) | [REST adapter](../crates/om-broker/src/kite_connect.rs), [CLI adapter](../crates/om-broker/src/kite_cli.rs) |
| Zerodha [charges](https://zerodha.com/charges/) | [Charge schedule](../config/charges.toml) |
| [Kite Connect forum](https://kite.trade/forum/) and [TradingQ&A](https://tradingqna.com/) | Questions. Check answers against official documents |
