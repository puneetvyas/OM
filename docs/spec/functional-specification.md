# Professional trading terminal for Zerodha: business and functional specification

Dec 25, 2026 · @Puneet Vyas

> **Baseline Requirements Notice (`DOC-12`):** This document is preserved unchanged as the original Dec 25, 2026 business and functional requirements baseline (including its conceptual 8-state order lifecycle sketch). Where technical architecture evolved during Phase 1A–1B engineering—such as the hardened **10-state order FSM with in-flight overlays**, **HMAC-SHA256 audit log + signed external anchor**, **dual-clock freshness**, and **provisional calendar semantics**—the authoritative technical specification lives in [DESIGN.md](../DESIGN.md), [DECISIONS.md](../DECISIONS.md) (`ADR-07`–`ADR-18`), and [IMPLEMENTATION-STATUS.md](../IMPLEMENTATION-STATUS.md).

## Summary

The terminal is a keyboard-first desktop application, with its own command line, for trading a Zerodha account across equity, derivatives, currency and commodities. It covers the full trading day: analysis, order entry, automated strategies, risk control, reconciliation and reporting.

Five decisions shape the specification:

1. **Kite Connect carries live trading.** It offers streaming data, order updates and a documented route for automated orders.
2. **Zerodha’s Kite CLI is a second, optional connection.** It serves account reads, diagnostics and manual fallback orders. It never carries automated orders, because we found no published Zerodha position on that use.
3. **Every order passes one risk gate.** Screen, command line, strategy and API orders all meet the same limits, and no interface can bypass them.
4. **Paper trading ships before live trading.** The same strategy and order code runs in both modes.
5. **The first version serves one trader and their immediate family.** Selling it to others brings broker partnership and exchange empanelment into play, so that is a separate project.

Three matters need a decision before the build starts: where the static IP will live, who the product is for beyond the owner, and the opening risk limits. They are listed under Open questions.

## Goals, users and scope

### Goals

- Let a trader run a full session without opening another application, except where Zerodha requires its own web page.
- Make a wrong, duplicate or oversized order hard to send, and easy to stop.
- Show positions, profit and loss, and margin that agree with Zerodha’s own records.
- Let a strategy move from backtest to paper to live without being rewritten.

### Users

| User | Main need | What the terminal must do well |
| --- | --- | --- |
| Intraday trader | Speed and control | One-key orders, depth ladder, instant exit |
| Options trader | Multi-leg positions | Option chain, Greeks, payoff, basket margin |
| Swing trader or investor | Patience and oversight | Trigger orders, alerts, holdings analysis |
| Systematic trader | Reliable automation | Strategy runtime, backtests, command line, logs |
| Family account manager | Separate accounts, one view | Account switching, limits for each account |

### In scope

- NSE and BSE equity, equity derivatives, currency derivatives and MCX commodities
- Mutual fund holdings, orders and SIPs, where the API supports them
- Manual, conditional, basket and automated trading
- macOS, Windows and Linux desktops, plus a command line on each

### Out of scope for the first version

- Brokers other than Zerodha; the broker connection is kept replaceable so others can follow
- Selling, renting or hosting strategies for other people
- Investment advice or recommended trades
- High-frequency trading, co-location and strategies above 10 orders per second
- A mobile application; phone notifications are included
- Moving money in or out of the trading account

## Platform constraints

Zerodha’s limits and SEBI’s retail algo rules set hard boundaries on the design. Limits must be stored as configuration, because they have changed several times since 2025.

### Which connection does what

| Capability | Kite Connect API | Kite CLI |
| --- | --- | --- |
| Sign-in | Login page with 2FA, then an API access token | `kite auth login` with user ID, password and 2FA |
| Price | Personal tier free, without market data; [Connect tier ₹500 a month](https://support.zerodha.com/category/trading-and-markets/general-kite/kite-api/articles/what-are-the-charges-for-kite-apis) with live and historical data | [Free](https://support.zerodha.com/category/trading-and-markets/general-kite/others-kite/articles/kite-cli) |
| Live data | WebSocket, with five-level depth | Streaming quotes, with five-level depth |
| Orders | Place, modify, cancel, trigger orders, margins | The same, but [dry-run unless `--confirm` is passed](https://raw.githubusercontent.com/zerodha/kite-cli/main/docs/CLI_REFERENCE.md) |
| Output | JSON and binary ticks | JSON with the `--json` flag |
| Maturity | Established | [Beta, announced 4 November 2026](https://tradingqna.com/t/introducing-kite-cli-beta-kite-in-your-terminal/199286) |
| Role in the terminal | Primary, for all automated orders | Optional, for reads, diagnostics and manual fallback |

### Technical limits

The figures below come from [Zerodha’s Kite CLI troubleshooting guide](https://raw.githubusercontent.com/zerodha/kite-cli/main/docs/guide/troubleshooting.md), which lists its API-wide limits.

| Limit | Value | Design response |
| --- | --- | --- |
| Order placement | 10 a second, 400 a minute, 5,000 a day | Queue orders; stay under a lower internal cap |
| Modifications | 25 per order | Count them; warn at 20; never chase prices without a cap |
| Quote requests | 1 a second | Use streaming for anything on screen |
| Historical candles | 3 a second | Queue, cache and resume downloads |
| Other requests | 10 a second | Share one limiter across all features |
| Streaming | 3,000 instruments per connection, 3 connections per API key | Allocate subscriptions by what is visible or in use |
| Access token | Expires daily at about 06:00 IST | Guided morning sign-in; strategies wait until it is done |
| Kite CLI sessions | [One active session per account](https://support.zerodha.com/category/trading-and-markets/general-kite/others-kite/articles/kite-cli) | Reuse the session; never open a second |

### Regulatory rules

- **Static IP.** API order placement has needed a registered static IP [since 1 April 2026](https://support.zerodha.com/category/trading-and-markets/general-kite/kite-api/articles/static-ip). A developer account can register two, and change them once per calendar week. Data and account reads work from any IP.
- **Order rate.** A client’s own strategies can run [up to 10 orders a second](https://zerodha.com/z-connect/general/a-comprehensive-overview-of-nses-circular-on-the-new-retail-algo-trading-framework), per segment and exchange, without exchange registration. The terminal must not offer a way past this.
- **Family use.** One static IP can cover the trader, spouse, dependent children and dependent parents.
- **Offering it to others.** Algo platforms need [a broker partnership, exchange empanelment and order tagging](https://zerodha.com/z-connect/?p=404632). Strategies with undisclosed logic also need a SEBI Research Analyst licence.
- **Market orders.** Kite Connect accepts a market protection setting: automatic, or a percentage. The terminal sets it on every market order and never sends zero.

### What must open on Zerodha’s website

CDSL authorisation for selling holdings, IPO and bond bids, and adding or withdrawing funds all open Kite or Console in the browser. The terminal provides the link, explains the step, and refreshes when the user returns.

## Functional requirements

Each requirement has a permanent ID and a release: R1 is paper trading and monitoring, R2 is live manual trading, R3 is automation, and R4 is advanced analysis.

### Sign-in and accounts

| ID | Requirement | Release |
| --- | --- | --- |
| ACC-1 | Sign in through Zerodha’s own login page. The terminal never asks for or stores the Zerodha password or 2FA code. | R1 |
| ACC-2 | Show session state at all times: signed in, expiring, expired or signed out elsewhere. | R1 |
| ACC-3 | Run a pre-market check covering sign-in, static IP, clock, data feed, instrument list and available margin. | R1 |
| ACC-4 | Support several family accounts, each with its own credentials, limits and ledger. | R2 |
| ACC-5 | Show the active account by name and colour on every order ticket. | R2 |
| ACC-6 | Show whether the terminal is in paper or live mode, using colour and text, on every window. | R1 |

### Workspace

| ID | Requirement | Release |
| --- | --- | --- |
| WSP-1 | Provide dockable, resizable panels across several monitors, saved as named layouts. | R1 |
| WSP-2 | Include ready layouts for intraday, options, investing and strategy monitoring. | R1 |
| WSP-3 | Link panels by colour, so choosing a symbol in one updates the others. | R1 |
| WSP-4 | Offer a command palette for every action, such as `BUY INFY 10 LIMIT 1500`, which opens a filled ticket. | R1 |
| WSP-5 | Allow every shortcut to be changed, and block conflicting shortcuts on order actions. | R1 |
| WSP-6 | Provide light, dark and high-contrast themes. Never use colour as the only sign of profit or loss. | R1 |

### Market data and watchlists

| ID | Requirement | Release |
| --- | --- | --- |
| MKT-1 | Refresh the instrument list each trading day, and flag changes in lot size, tick size or expiry. | R1 |
| MKT-2 | Search by symbol, company name, expiry, strike and option type. | R1 |
| MKT-3 | Support unlimited named watchlists with sorting, grouping, notes and custom columns. | R1 |
| MKT-4 | Show last price, change, volume, open interest, day range, circuit limits and five-level depth. | R1 |
| MKT-5 | Mark any price as stale when no update arrives within a set time during market hours. | R1 |
| MKT-6 | Provide a depth ladder that supports click-to-place, drag-to-modify and one-click cancel. | R2 |
| MKT-7 | Show market breadth, sector heatmap, top movers and most active contracts for a chosen universe. | R2 |
| MKT-8 | Scan the chosen universe by price, volume, open interest and indicator conditions. | R4 |

### Charts

| ID | Requirement | Release |
| --- | --- | --- |
| CHT-1 | Show candle, bar, line, area and Heikin Ashi charts from one minute to one month. | R1 |
| CHT-2 | Offer at least 40 indicators, including moving averages, RSI, MACD, Bollinger Bands, ATR, VWAP and Supertrend. | R1 |
| CHT-3 | Save drawings and indicator templates for each instrument. | R1 |
| CHT-4 | Show orders, average price, stops and targets on the chart. | R2 |
| CHT-5 | Allow orders to be placed and moved from the chart, through the same confirmation and risk checks. | R2 |
| CHT-6 | Support several charts in one view, symbol comparison and spread charts. | R2 |
| CHT-7 | Replay a past session at variable speed, with paper orders. | R4 |

### Order entry and management

| ID | Requirement | Release |
| --- | --- | --- |
| ORD-1 | Support market, limit, stop-loss limit and stop-loss market orders. | R1 paper, R2 live |
| ORD-2 | Support delivery, intraday and carry-forward products, and show only valid choices for the instrument. | R1 paper, R2 live |
| ORD-3 | Support day, immediate-or-cancel and minutes-based validity. | R1 paper, R2 live |
| ORD-4 | Support regular, after-market, cover, iceberg and auction orders where Zerodha permits them. | R2 |
| ORD-5 | Show required margin, charges, available funds and value at risk to the stop before sending. | R2 |
| ORD-6 | Size by quantity, lots, rupee value, percentage of capital, or rupee risk to the stop. | R2 |
| ORD-7 | Split orders above the exchange freeze quantity, and show the parent and child orders together. | R2 |
| ORD-8 | Modify or cancel one, several or all open orders. | R2 |
| ORD-9 | Build, save and send baskets, with combined margin shown first. | R2 |
| ORD-10 | For baskets, let the user choose the leg order, and the action if a leg fails: pause, continue or unwind. | R2 |
| ORD-11 | Create single and two-leg trigger orders held by Zerodha, for entries, stops and targets. | R2 |
| ORD-12 | Provide bracket orders, trailing stops and time-based exits managed by the terminal, labelled as needing the terminal to be running. | R3 |
| ORD-13 | Explain every rejection in plain language, with Zerodha’s original message beneath it. | R2 |
| ORD-14 | Offer confirmation levels for each account: always, above a set value, or off for one-click trading. | R2 |

### Positions, holdings and funds

| ID | Requirement | Release |
| --- | --- | --- |
| POS-1 | Show day and net positions, with realised, unrealised and after-charges profit and loss. | R1 |
| POS-2 | Exit one position, a selected group, or everything, with confirmation. | R2 |
| POS-3 | Convert positions between products where permitted. | R2 |
| POS-4 | Group positions by strategy, underlying, expiry or custom tag. | R2 |
| POS-5 | Show holdings with cost, current value, pledged quantity, allocation and concentration. | R1 |
| POS-6 | Show available cash, collateral, used margin and margin utilisation by segment. | R1 |
| POS-7 | Warn about expiry, physical delivery and intraday square-off times. | R2 |
| POS-8 | Show mutual fund holdings, orders and SIPs. | R4 |

### Options

| ID | Requirement | Release |
| --- | --- | --- |
| OPT-1 | Show a live option chain with price, open interest, change in open interest, volume, implied volatility and Greeks. | R2 |
| OPT-2 | Calculate Greeks locally, and show the model, interest rate and price inputs used. | R2 |
| OPT-3 | Build multi-leg strategies from templates or directly from the chain. | R2 |
| OPT-4 | Show payoff at expiry and on a chosen date, breakevens, maximum profit and loss, and margin. | R2 |
| OPT-5 | Test a position against changes in price, volatility and time. | R4 |
| OPT-6 | Show net Greeks by strategy, underlying and account. | R4 |
| OPT-7 | Roll or adjust a position as one reviewed basket. | R4 |
| OPT-8 | Show volatility skew, term structure, put-call ratio and open interest by strike. | R4 |

### Alerts and notifications

| ID | Requirement | Release |
| --- | --- | --- |
| ALT-1 | Alert on price, percentage change, volume, open interest, indicators, profit and loss, and margin. | R1 |
| ALT-2 | Deliver alerts on the desktop, by sound, and through email or Telegram if the user connects them. | R1 |
| ALT-3 | Let an alert open a filled ticket, or send an order if the user has approved that rule. | R3 |
| ALT-4 | Show whether each alert runs at Zerodha or only while the terminal is open. | R1 |

### Strategies, backtests and paper trading

| ID | Requirement | Release |
| --- | --- | --- |
| STR-1 | Simulate orders against live prices, with charges, slippage, partial fills and rejections. | R1 |
| STR-2 | Run strategies written in Python, each in its own process with its own limits. | R3 |
| STR-3 | Offer a no-code rule builder for entry, exit, sizing and schedule. | R4 |
| STR-4 | Backtest with charges, slippage, lot-size changes and expiry handling. Warn about missing data and look-ahead errors. | R3 |
| STR-5 | Report return, drawdown, win rate, profit factor, exposure and turnover, with the trade list. | R3 |
| STR-6 | Require a completed paper run and explicit user approval before a strategy version can trade live. | R3 |
| STR-7 | Start, pause, stop and flatten each strategy separately. | R3 |
| STR-8 | Tag every automated order with its strategy, version and signal. | R3 |
| STR-9 | After a restart, reconcile with Zerodha first, and wait for the user before resuming live strategies. | R3 |

### Journal and reports

| ID | Requirement | Release |
| --- | --- | --- |
| REP-1 | Create a journal entry from each completed trade, with chart, tags, notes and planned risk. | R2 |
| REP-2 | Report performance by day, instrument, strategy, setup, time and holding period. | R2 |
| REP-3 | Compare gross and net results, and break charges into their components. | R2 |
| REP-4 | Reconcile orders, trades and positions with Zerodha at the end of each day. | R2 |
| REP-5 | Import Console reports for history that the API does not provide. | R4 |
| REP-6 | Export to CSV, Excel and PDF. Label tax figures as working papers, not tax advice. | R4 |

## Command line and automation

The terminal has its own command line, shown here as `tt`. It talks to the same core service as the desktop screens, so it sees the same orders, limits and account state.

### Commands

| Group | Example | Purpose | Release |
| --- | --- | --- | --- |
| Session | `tt session status` | Sign in, sign out, check readiness | R1 |
| Market | `tt quote NSE:INFY --watch` | Quotes, depth, candles, option chain | R1 |
| Orders | `tt order buy NSE:INFY --qty 10 --limit 1500` | Preview, send, modify, cancel, list | R1 paper, R2 live |
| Baskets | `tt basket preview hedge.yaml` | Check and send several orders | R2 |
| Triggers | `tt trigger list` | Manage orders held by Zerodha | R2 |
| Portfolio | `tt positions --json` | Positions, holdings, funds, profit and loss | R1 |
| Risk | `tt risk halt` | Show limits, stop trading, resume | R1 paper, R2 live |
| Strategies | `tt strategy start orb --paper` | Backtest, start, stop, view logs | R3 |
| Reports | `tt report day --format csv` | Export trades and performance | R2 |
| Support | `tt doctor` | Test network, sign-in, data and static IP | R1 |

### Command rules

| ID | Requirement |
| --- | --- |
| CLI-1 | Preview every order-changing command by default. Sending needs `--confirm`. |
| CLI-2 | Need both `--live` and `--confirm` for a live order. Paper mode is the default for a new installation. |
| CLI-3 | Give `tt risk halt` immediate effect, with no confirmation. Resuming needs one. |
| CLI-4 | Offer versioned `--json` output on every command. Send data to standard output and messages to standard error. |
| CLI-5 | Use separate, documented exit codes for success, invalid input, risk block, broker rejection, expired session, network failure and unknown order state. |
| CLI-6 | Accept a caller-supplied request ID, so repeating a command cannot create a second order. |
| CLI-7 | Never accept or print secrets in arguments, output or logs. |
| CLI-8 | Provide shell completion, built-in help and an example for every command. |

### Kite CLI connection

- Detect an installed Kite CLI and its version, and support only versions that pass the compatibility tests.
- Read data through its `--json` output. Never read its credentials file.
- Offer it as a manual fallback when the main connection is down. The user must confirm each order.
- Record fallback orders in the ledger, and apply the risk gate before the command is issued.
- Block strategies, schedules and alert rules from this route.

### Local interface for scripts

R3 adds a local interface with a Python library for the user’s own tools. It accepts connections only from the same computer, needs a token with set permissions, and passes every order through the risk gate.

## Risk controls and order safety

No order reaches Zerodha without passing the risk gate. If the gate cannot run, new orders stop.

### Checks before every order

| ID | Check | Proposed starting limit | If it fails |
| --- | --- | --- | --- |
| RSK-1 | Order size: value for equity, margin for derivatives | 10% of account capital | Block |
| RSK-2 | Limit price distance from last price | 3% for equity, 20% for options | Warn, then need confirmation |
| RSK-3 | Risk to stop on one trade | 1% of account capital | Block |
| RSK-4 | Daily loss, realised and unrealised | 3% of account capital | Block new risk; allow exits |
| RSK-5 | Margin utilisation after the order | 80% | Block new risk; allow exits |
| RSK-6 | Exposure to one underlying, measured the same way as order size | 25% of account capital | Block |
| RSK-7 | Repeat order: same symbol, side and quantity | Within 3 seconds | Need confirmation; block if automated |
| RSK-8 | Order rate across all sources | 8 a second | Queue; exits go first |
| RSK-9 | Orders in one day | 1,000 | Block new risk; allow exits |
| RSK-10 | Age of the last price | 5 seconds for liquid instruments | Block automated and market orders |
| RSK-11 | Restricted symbols, products and trading hours | Set by the user | Block |

These limits are proposals for the owner to approve. Percentages use account capital recorded at the start of the day. Tightening a limit applies at once; loosening one takes effect the next trading day.

### Stop controls

| ID | Requirement |
| --- | --- |
| STP-1 | **Halt** blocks new orders, pauses every strategy and cancels open entry orders. It keeps protective stops. |
| STP-2 | **Flatten** halts, then closes selected or all positions after confirmation. It cancels conflicting exits first, so a position cannot reverse. |
| STP-3 | Keep Halt reachable from every window, one global shortcut and the command line. |
| STP-4 | Halt automatically on a breach of the daily loss limit, a position mismatch, or repeated rejections. |
| STP-5 | Keep the halted state after a restart. Only the user can clear it. |
| STP-6 | Report exactly what Halt or Flatten achieved, including any order that could not be cancelled. |

### Order lifecycle

![Diagram: An order with no reply is matched, never resent blindly (order lifecycle · 8 states)](images/chart-966c1cbc70518fc7.png)

+ Draft
+ Risk check
+ Submitting
+ Acknowledged
+ Filled · in full or part
+ Blocked · reason shown
+ Unknown (highlighted) · match by tag
+ Not filled · rejected, cancelled
+ Draft → Risk check
+ Risk check → Submitting
+ Submitting → Acknowledged
+ Acknowledged → Filled
+ Risk check → Blocked: limit hit
+ Submitting → Unknown: no reply
+ Acknowledged → Not filled
+ Unknown → Acknowledged

When Zerodha does not answer, the terminal searches the order book for the order’s unique tag. If it finds no match after 30 seconds, it alerts the user and holds that symbol. It does not send the order again on its own.

### Order integrity rules

| ID | Requirement |
| --- | --- |
| INT-1 | Write the order to the local ledger before sending it. |
| INT-2 | Give each order a unique tag, and use it to match replies, updates and fills. |
| INT-3 | Treat Zerodha’s records as final for orders, fills and positions. Record and explain every correction. |
| INT-4 | Compare orders and positions with Zerodha on start, on reconnect, and at least once a minute while orders are open. |
| INT-5 | Handle late, repeated and out-of-order updates without counting a fill twice. |
| INT-6 | Show orders placed in Kite or elsewhere, labelled as external, and include them in risk totals. |
| INT-7 | Recalculate the remaining quantity before every exit, so exits never exceed the open position. |

## Architecture, data and integration

One core service owns credentials, orders, risk and records. Screens, commands and strategies are clients of that service.

![Diagram: Every order crosses one risk gate before it reaches Zerodha (system architecture · clients, core service, connections)](images/chart-c2d922e13df01eee.png)

+ Desktop terminal · Charts, tickets, positions · Holds no credentials
+ Command line · Preview by default · JSON for scripts
+ Strategies and scripts · Separate processes · Own limits and permissions
+ Core service
  + Ledger and audit log: orders, fills, decisions, settings
  + Market data · Streams, candles, Greeks · Marks stale prices
  + Order manager · Order states and tags · Matches Zerodha records
  + Risk gate (highlighted) · Limits and rate control · Halt and flatten
+ Paper engine · Simulated fills and charges · Sends nothing to Zerodha
+ Kite Connect · Primary for live trading · Orders leave from static IP
+ Kite CLI · Optional reads, diagnostics · Manual fallback orders only
+ Zerodha and the exchanges
+ Desktop terminal ↔ Core service
+ Command line ↔ Core service
+ Strategies and scripts ↔ Core service
+ Order manager → Risk gate
+ Core service ↔ Paper engine
+ Core service ↔ Kite Connect
+ Core service ↔ Kite CLI
+ Kite Connect ↔ Zerodha and the exchanges
+ Kite CLI ↔ Zerodha and the exchanges

### Where the core service runs

| Option | Suits | Trade-off |
| --- | --- | --- |
| On the trader’s computer | A home or office line with a static IP | Simple, but stops when the computer sleeps or loses power |
| On a private server with a static IP | Automated strategies and unreliable home internet | Runs all day, but needs a secure link, monitoring and server upkeep |

R1 and R2 should run on the trader’s computer if a static IP is available there. R3 should support the private server, because unattended strategies depend on it.

### Technology recommendation

| Part | Recommendation | Reason |
| --- | --- | --- |
| Core service and command line | Rust | Predictable speed, one installable file, and Zerodha’s Kite CLI uses a Rust client |
| Desktop screens | Tauri with TypeScript | One codebase for three operating systems |
| Strategies | Python | Familiar to traders, with strong analysis libraries |
| Orders, ledger and settings | SQLite | Reliable local transactions with no server to run |
| Ticks and candles | Parquet files queried with DuckDB | Compact history and fast backtests |

### Core records

| Record | Key contents | Retention |
| --- | --- | --- |
| Instrument | Exchange, symbol, token, expiry, strike, lot size, tick size, valid dates | Permanent, versioned daily |
| Order | Internal ID, Zerodha ID, tag, source, account, mode, state history | 8 years |
| Fill | Order, quantity, price, time, estimated and actual charges | 8 years |
| Position snapshot | Account, instrument, quantity, average price, time | 8 years |
| Risk decision | Order, limits used, values seen, result, any override | 8 years |
| Strategy version | Code fingerprint, settings, approval, paper results | 8 years |
| Candles | Instrument, interval, prices, volume, open interest, source | Set by the user |
| Ticks | Received time, exchange time, price, depth | 30 days by default |

Eight years is a proposed retention period for the owner’s accountant to confirm.

### Integration rules

- Keep Zerodha-specific fields inside the connection layer, so another broker can be added later.
- Use decimal arithmetic for money, and store times in UTC while showing IST.
- Use streaming order updates first, with order-book checks as the backup.
- Reconnect with increasing delays, then restore subscriptions and reconcile before allowing automated orders.
- Test every release against recorded Zerodha responses, and check for API changes before market open.
- Treat streamed prices as market snapshots, not a complete record of every trade.

## Quality and security requirements

The targets below are proposals, measured inside the terminal. Time spent at Zerodha or on the internet is measured and shown separately.

### Performance and reliability

| ID | Requirement | Target |
| --- | --- | --- |
| NFR-1 | Tick received to screen updated | Under 100 ms for 95% of ticks |
| NFR-2 | Order confirmed to request sent, including risk checks | Under 50 ms for 99% of orders |
| NFR-3 | Streaming load | 3,000 instruments for a full session without lost updates or growing memory |
| NFR-4 | Start to usable workspace, after sign-in | Under 5 seconds |
| NFR-5 | Core service availability in market hours | 99.9% a month, excluding Zerodha and internet outages |
| NFR-6 | Recovery after a crash | Restarted and reconciled within 30 seconds, with no lost ledger entry |
| NFR-7 | Data feed loss | Shown to the user within 5 seconds |
| NFR-8 | Clock error | Warn above 500 ms; stop automated orders above 2 seconds |
| NFR-9 | Accessibility | Full keyboard use, screen-reader labels, and WCAG 2.2 AA contrast |

### Security and privacy

| ID | Requirement |
| --- | --- |
| SEC-1 | Store API secrets and access tokens in the operating system’s secure store, never in files, logs or the screen layer. |
| SEC-2 | Lock trading after a set idle time. Unlock with device authentication. |
| SEC-3 | Encrypt backups, and encrypt the ledger when the core runs on a server. |
| SEC-4 | Allow server access only over an authenticated, encrypted link. Expose no public trading port. |
| SEC-5 | Restrict each strategy to its approved files, network access, instruments and limits. |
| SEC-6 | Sign releases and updates. Never update or restart automatically in market hours. |
| SEC-7 | Keep an append-only audit log that reveals later changes. |
| SEC-8 | Send no usage or account data to outside services unless the user turns that on. |
| SEC-9 | Complete an independent security review before R2 and R3 go live. |

### Operations

- Show the health of the feed, order connection, sign-in, clock, storage and strategies on one screen.
- Back up the ledger daily, and test a restore before each major release.
- Write a short runbook for lost internet, expired sign-in, unknown orders, position mismatch and a server failure.
- Keep Zerodha’s own app and call-and-trade number to hand as the final fallback.

## Release plan and acceptance

Each release must pass its exit test before the next one starts. Dates should be set once the team and the hosting choice are known.

| Release | What the trader can do | Exit test |
| --- | --- | --- |
| R1: Paper and monitoring | Watch live markets, see the real account, trade on paper | 10 trading days with no unexplained account difference |
| R2: Live manual trading | Place and manage real orders, options baskets and triggers | 20 trading days at small size with no duplicate or unexplained order |
| R3: Automation | Backtest, paper trade and run approved strategies | 20 trading days on paper, then 20 at minimum size, with all failure drills passed |
| R4: Advanced analysis | Scan, replay, stress-test and build rules without code | Results match independent calculations within agreed tolerances |

### Acceptance scenarios

These scenarios must pass in simulation before any live release that includes the feature.

| ID | Situation | Expected result | Release |
| --- | --- | --- | --- |
| ACT-1 | Zerodha receives an order, but the reply is lost | The order is found by its tag. No second order is sent. | R1 exit |
| ACT-2 | The same command is run twice with one request ID | One order exists, and both runs return it. | R1 exit |
| ACT-3 | The daily loss limit is crossed | New risk is blocked, strategies pause, and exits still work. | R1 exit |
| ACT-4 | The data feed stops while a strategy is running | Prices show as stale within 5 seconds, and automated orders stop. | R1 exit |
| ACT-5 | The core service crashes with an order partly filled | After restart, quantities match Zerodha before trading resumes. | R1 exit |
| ACT-6 | One leg of a basket is rejected | The chosen action runs, and remaining exposure is shown. | R2 exit |
| ACT-7 | Flatten is pressed while exit orders are open | Every position ends at zero, and none reverses. | R1 exit |
| ACT-8 | The access token expires overnight | Strategies stay paused until sign-in and checks are complete. | R1 exit |
| ACT-9 | An order is placed in Kite’s mobile app | It appears as external and counts towards risk totals. | R1 exit |
| ACT-10 | The static IP does not match the registered one | Live orders are disabled, with steps to fix the problem. | R1 exit |
| ACT-11 | A strategy sends 50 orders at once | The rate stays under the cap, and exit orders go first. | R1 exit |
| ACT-12 | A strategy tries to use the Kite CLI connection | The order is blocked and recorded. | R1 exit |

### Measures of success

| Measure | Target |
| --- | --- |
| Duplicate or unintended orders caused by the terminal | Zero |
| End-of-day differences left unexplained | Zero |
| Orders that bypass the risk gate | Zero |
| Trading sessions completed without needing another order screen | 95% or more by the end of R2 |

## Risks and open questions

### Main risks

| Risk | Effect | Response |
| --- | --- | --- |
| Zerodha or SEBI changes a rule or limit | Orders are rejected, or use becomes non-compliant | Configurable limits, a monthly rule review, and pre-market checks |
| Kite CLI changes while in beta | The optional connection breaks | Test each version; keep it out of critical paths |
| Terminal-managed stops fail when the terminal is off | Losses exceed the plan | Prefer triggers held by Zerodha; label local stops clearly |
| Backtests look better than live results | Poor strategies receive capital | Realistic costs, a paper run, and small initial size |
| Internet, power or server failure | Positions cannot be managed | Zerodha-held stops, phone access and a rehearsed runbook |
| Scope grows before order handling is proven | Late and unsafe release | Hold to the release exit tests |

### Decisions for the owner

- [ ] Where will the static IP live: at home or the office, or on a private server?
- [ ] Is this only for you and your immediate family, or will it be sold later?
- [ ] Which markets matter first: equity, index options, commodities or all of them?
- [ ] Do you approve the proposed risk limits, or should any change?
- [ ] Who will build and maintain it, and what is the budget?

### Facts to confirm with Zerodha

Zerodha’s API documentation site blocked automated access, so these points need a manual check before development.

- [ ] May Kite CLI carry scripted orders, and does the static IP rule apply to it?
- [ ] Do modifications and cancellations count towards the 10-a-second limit?
- [ ] Is the daily order cap 5,000, as the Kite CLI guide says, or the 3,000 mentioned in a 2025 Zerodha comment?
- [ ] Which market order and validity restrictions apply to MCX orders sent through the API?
- [ ] Which mutual fund, margin trading and alert functions does the API support today?
- [ ] How much historical data is available for each interval, including expired contracts?
- [ ] Is an official test environment available?
- [ ] Does the static IP rule cover trigger orders, position conversions and cancellations?

A compliance adviser should review the final design before automated trading goes live.

## Sources

- [Kite CLI repository](https://github.com/zerodha/kite-cli), [command reference](https://raw.githubusercontent.com/zerodha/kite-cli/main/docs/CLI_REFERENCE.md) and [troubleshooting guide](https://raw.githubusercontent.com/zerodha/kite-cli/main/docs/guide/troubleshooting.md)
- [Kite CLI announcement](https://tradingqna.com/t/introducing-kite-cli-beta-kite-in-your-terminal/199286) and [support article](https://support.zerodha.com/category/trading-and-markets/general-kite/others-kite/articles/kite-cli)
- [Kite Connect Python client](https://raw.githubusercontent.com/zerodha/pykiteconnect/master/kiteconnect/connect.py) and [streaming client](https://raw.githubusercontent.com/zerodha/pykiteconnect/master/kiteconnect/ticker.py)
- [Kite Connect charges](https://support.zerodha.com/category/trading-and-markets/general-kite/kite-api/articles/what-are-the-charges-for-kite-apis) and [static IP rules](https://support.zerodha.com/category/trading-and-markets/general-kite/kite-api/articles/static-ip)
- [Zerodha’s summary of the NSE retail algo circular](https://zerodha.com/z-connect/general/a-comprehensive-overview-of-nses-circular-on-the-new-retail-algo-trading-framework) and [its explainer on the SEBI framework](https://zerodha.com/z-connect/?p=404632), both from 2025
