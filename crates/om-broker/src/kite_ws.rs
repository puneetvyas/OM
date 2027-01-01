//! Kite WebSocket binary frames: bytes to ticks.

use crate::adapter::{BrokerError, MarketTick, QuoteDepthLevel, TickMode};
use chrono::{DateTime, Utc};
use om_domain::Price;
use rust_decimal::Decimal;

/// Outcome of decoding a Kite Connect v3 binary WebSocket frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFrameResult {
    pub ticks: Vec<MarketTick>,
    /// Number of packets with unsupported/unknown lengths skipped without discarding good ticks.
    pub skipped_unknown_packets: usize,
    /// Number of packets with corrupted/invalid field values (e.g. negative prices) skipped without discarding good ticks.
    pub skipped_invalid_packets: usize,
}

/// Parses a single Kite Connect v3 binary WebSocket frame (`MKT-4`).
///
/// Supports 1B heartbeats, 8B LTP, 28B/32B Index Quote/Full, 44B Quote, and 184B Full (5-level depth).
/// Unsupported packet lengths AND individual invalid-price packets inside a structurally valid frame
/// are skipped & counted rather than discarding good ticks.
/// Truncated frames still return `Err(BrokerError::Parse)`.
pub fn parse_kite_binary_frame(
    frame: &[u8],
    received_utc: DateTime<Utc>,
) -> Result<BinaryFrameResult, BrokerError> {
    if frame.len() <= 1 {
        return Ok(BinaryFrameResult {
            ticks: Vec::new(),
            skipped_unknown_packets: 0,
            skipped_invalid_packets: 0,
        });
    }
    let packet_count = u16::from_be_bytes([frame[0], frame[1]]) as usize;
    let mut offset = 2usize;
    let mut ticks = Vec::with_capacity(packet_count);
    let mut skipped_unknown_packets = 0usize;
    let mut skipped_invalid_packets = 0usize;

    for idx in 0..packet_count {
        if offset + 2 > frame.len() {
            return Err(BrokerError::Parse(format!(
                "truncated WS packet length at index {idx}"
            )));
        }
        let pkt_len = u16::from_be_bytes([frame[offset], frame[offset + 1]]) as usize;
        offset += 2;
        if offset + pkt_len > frame.len() {
            return Err(BrokerError::Parse(format!(
                "truncated WS packet body at index {idx}: declared {pkt_len} bytes, remaining {}",
                frame.len() - offset
            )));
        }
        let pkt = &frame[offset..offset + pkt_len];
        offset += pkt_len;
        match parse_single_packet(pkt, received_utc) {
            Ok(Some(tick)) => ticks.push(tick),
            Ok(None) => skipped_unknown_packets += 1,
            Err(_) => skipped_invalid_packets += 1,
        }
    }

    Ok(BinaryFrameResult {
        ticks,
        skipped_unknown_packets,
        skipped_invalid_packets,
    })
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn scale_price(raw: i32, scale: u32) -> Result<Price, BrokerError> {
    let dec = Decimal::new(i64::from(raw), scale);
    Price::new(dec).map_err(|e| BrokerError::Parse(format!("invalid tick price ({raw}): {e}")))
}

fn unix_secs_opt(raw: u32) -> Option<DateTime<Utc>> {
    if raw == 0 {
        None
    } else {
        DateTime::<Utc>::from_timestamp(i64::from(raw), 0)
    }
}

fn parse_single_packet(
    pkt: &[u8],
    received_utc: DateTime<Utc>,
) -> Result<Option<MarketTick>, BrokerError> {
    if !matches!(pkt.len(), 8 | 28 | 32 | 44 | 184) {
        // Skip unrecognized packet layouts without discarding valid ticks in the frame.
        return Ok(None);
    }
    let token = u64::from(read_u32(pkt, 0));
    let segment = (token & 0xff) as u8;
    let tradable = segment != 9; // Segment 9 = INDICES
    let scale: u32 = match segment {
        3 => 7, // CDS (divisor 10_000_000)
        6 => 4, // BCD (divisor 10_000)
        _ => 2, // NSE, NFO, BSE, BFO, MCX, INDICES (divisor 100)
    };

    let last_price = scale_price(read_i32(pkt, 4), scale)?;

    let tick = match pkt.len() {
        8 => MarketTick {
            instrument_token: token,
            mode: TickMode::Ltp,
            tradable,
            last_price,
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
            last_trade_time_utc: None,
            exchange_timestamp_utc: None,
            depth_buy: Vec::new(),
            depth_sell: Vec::new(),
            received_utc,
        },
        28 | 32 => {
            let high = Some(scale_price(read_i32(pkt, 8), scale)?);
            let low = Some(scale_price(read_i32(pkt, 12), scale)?);
            let open = Some(scale_price(read_i32(pkt, 16), scale)?);
            let close = Some(scale_price(read_i32(pkt, 20), scale)?);
            let exchange_timestamp_utc = if pkt.len() == 32 {
                unix_secs_opt(read_u32(pkt, 28))
            } else {
                None
            };
            MarketTick {
                instrument_token: token,
                mode: if pkt.len() == 32 {
                    TickMode::Full
                } else {
                    TickMode::Quote
                },
                tradable,
                last_price,
                last_traded_qty: None,
                average_traded_price: None,
                volume_traded: None,
                total_buy_qty: None,
                total_sell_qty: None,
                open,
                high,
                low,
                close,
                oi: None,
                oi_day_high: None,
                oi_day_low: None,
                last_trade_time_utc: None,
                exchange_timestamp_utc,
                depth_buy: Vec::new(),
                depth_sell: Vec::new(),
                received_utc,
            }
        }
        44 | 184 => {
            let last_traded_qty = Some(read_u32(pkt, 8));
            let average_traded_price = Some(scale_price(read_i32(pkt, 12), scale)?);
            let volume_traded = Some(u64::from(read_u32(pkt, 16)));
            let total_buy_qty = Some(u64::from(read_u32(pkt, 20)));
            let total_sell_qty = Some(u64::from(read_u32(pkt, 24)));
            let open = Some(scale_price(read_i32(pkt, 28), scale)?);
            let high = Some(scale_price(read_i32(pkt, 32), scale)?);
            let low = Some(scale_price(read_i32(pkt, 36), scale)?);
            let close = Some(scale_price(read_i32(pkt, 40), scale)?);

            let (
                mode,
                last_trade_time_utc,
                oi,
                oi_day_high,
                oi_day_low,
                exchange_timestamp_utc,
                depth_buy,
                depth_sell,
            ) = if pkt.len() == 184 {
                let ltt = unix_secs_opt(read_u32(pkt, 44));
                let oi = Some(u64::from(read_u32(pkt, 48)));
                let oi_high = Some(u64::from(read_u32(pkt, 52)));
                let oi_low = Some(u64::from(read_u32(pkt, 56)));
                let ex_ts = unix_secs_opt(read_u32(pkt, 60));

                let mut buy = Vec::with_capacity(5);
                let mut sell = Vec::with_capacity(5);
                for i in 0..5 {
                    let base = 64 + i * 12;
                    buy.push(QuoteDepthLevel {
                        quantity: read_u32(pkt, base),
                        price: scale_price(read_i32(pkt, base + 4), scale)?,
                        orders: read_u16(pkt, base + 8),
                    });
                }
                for i in 0..5 {
                    let base = 124 + i * 12;
                    sell.push(QuoteDepthLevel {
                        quantity: read_u32(pkt, base),
                        price: scale_price(read_i32(pkt, base + 4), scale)?,
                        orders: read_u16(pkt, base + 8),
                    });
                }
                (TickMode::Full, ltt, oi, oi_high, oi_low, ex_ts, buy, sell)
            } else {
                (
                    TickMode::Quote,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                )
            };

            MarketTick {
                instrument_token: token,
                mode,
                tradable,
                last_price,
                last_traded_qty,
                average_traded_price,
                volume_traded,
                total_buy_qty,
                total_sell_qty,
                open,
                high,
                low,
                close,
                oi,
                oi_day_high,
                oi_day_low,
                last_trade_time_utc,
                exchange_timestamp_utc,
                depth_buy,
                depth_sell,
                received_utc,
            }
        }
        _ => unreachable!(),
    };
    Ok(Some(tick))
}
