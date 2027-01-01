//! Measuring how wrong the system clock is.

use crate::adapter::BrokerError;
use chrono::{DateTime, Utc};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// NTP epoch (1900-01-01) to Unix epoch (1970-01-01) offset in seconds (RFC 4330).
const NTP_TO_UNIX_EPOCH_SECS: u64 = 2_208_988_800;

/// Maximum SNTP round-trip delay accepted as a trustworthy clock measurement.
/// An asymmetric RTT above 1000ms introduces >±500ms offset uncertainty.
pub const MAX_SNTP_ROUND_TRIP_DELAY_MS: u64 = 1_000;

/// Measured RFC 4330 SNTP clock result compensating for network round-trip delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SntpMeasurement {
    /// Local UTC timestamp `T4` when this SNTP measurement was taken (used to reject stale measurements).
    pub measured_utc: DateTime<Utc>,
    /// Estimated authoritative UTC clock at T4 (`measured_utc + offset_ms`).
    pub reference_utc: DateTime<Utc>,
    /// RFC 4330 clock offset `theta = ((T2 - T1) + (T3 - T4)) / 2` in milliseconds.
    pub offset_ms: i64,
    /// RFC 4330 round-trip delay `delta = (T4 - T1) - (T3 - T2)` in milliseconds.
    pub round_trip_delay_ms: u64,
    pub stratum: u8,
}

impl SntpMeasurement {
    /// Convenience constructor for callers/tests building a measurement from a measured offset.
    pub fn from_offset_ms(
        offset_ms: i64,
        round_trip_delay_ms: u64,
        measured_at_utc: DateTime<Utc>,
    ) -> Self {
        Self {
            measured_utc: measured_at_utc,
            reference_utc: measured_at_utc + chrono::Duration::milliseconds(offset_ms),
            offset_ms,
            round_trip_delay_ms,
            stratum: 2,
        }
    }
}

/// Pure-Rust RFC 4330 SNTP UDP client for `NFR-8` pre-market clock drift checks (zero external deps).
pub struct SntpClockClient {
    server: String,
    timeout: Duration,
}

impl SntpClockClient {
    pub fn new(server: impl Into<String>, timeout: Duration) -> Self {
        Self {
            server: server.into(),
            timeout,
        }
    }

    pub fn default_google() -> Self {
        Self::new("time.google.com:123", Duration::from_secs(3))
    }

    /// Queries the SNTP server, verifies peer address, LI != 3, stratum 1..=15, and echoed T1
    /// originate timestamp, and returns the round-trip-compensated `SntpMeasurement`.
    pub fn query_measurement(&self) -> Result<SntpMeasurement, BrokerError> {
        let target_addr: SocketAddr = self
            .server
            .to_socket_addrs()
            .map_err(|e| BrokerError::Connectivity(format!("SNTP resolve failed: {e}")))?
            .next()
            .ok_or_else(|| {
                BrokerError::Connectivity("SNTP server resolved to no addresses".into())
            })?;

        let bind_addr = if target_addr.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let sock = UdpSocket::bind(bind_addr)
            .map_err(|e| BrokerError::Connectivity(format!("SNTP bind failed: {e}")))?;
        sock.set_read_timeout(Some(self.timeout))
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
        sock.set_write_timeout(Some(self.timeout))
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;

        let t1 = Utc::now();
        let t1_wire = utc_to_ntp_bytes(t1);
        let mut req = [0u8; 48];
        req[0] = 0x23; // LI=0, VN=4, Mode=3 (Client)
        req[40..48].copy_from_slice(&t1_wire);

        sock.send_to(&req, target_addr)
            .map_err(|e| BrokerError::Connectivity(format!("SNTP send failed: {e}")))?;

        let deadline = Instant::now() + self.timeout;
        let mut resp = [0u8; 48];
        let t4 = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(BrokerError::Connectivity(
                    "SNTP timed out waiting for target server reply".into(),
                ));
            }
            sock.set_read_timeout(Some(remaining))
                .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
            let (n, peer) = sock
                .recv_from(&mut resp)
                .map_err(|e| BrokerError::Connectivity(format!("SNTP recv failed: {e}")))?;
            // Verify who replied; ignore unsolicited datagrams from other hosts.
            if peer != target_addr {
                continue;
            }
            if n < 48 {
                return Err(BrokerError::Parse(format!(
                    "truncated SNTP packet: {n} bytes"
                )));
            }
            break Utc::now();
        };

        decode_sntp_measurement(&resp, &t1_wire, t1, t4)
    }

    /// Convenience helper returning the delay-compensated authoritative UTC time.
    pub fn query_utc(&self) -> Result<DateTime<Utc>, BrokerError> {
        Ok(self.query_measurement()?.reference_utc)
    }
}

fn utc_to_ntp_bytes(dt: DateTime<Utc>) -> [u8; 8] {
    let ntp_secs = (dt.timestamp() as u64 + NTP_TO_UNIX_EPOCH_SECS) as u32;
    let ntp_frac =
        (((u64::from(dt.timestamp_subsec_nanos()) << 32) + 500_000_000) / 1_000_000_000) as u32;
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&ntp_secs.to_be_bytes());
    out[4..8].copy_from_slice(&ntp_frac.to_be_bytes());
    out
}

fn ntp_bytes_to_utc(bytes: &[u8]) -> Result<DateTime<Utc>, BrokerError> {
    let ntp_secs = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    let ntp_frac = u64::from(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]));
    if ntp_secs < NTP_TO_UNIX_EPOCH_SECS {
        return Err(BrokerError::Parse(format!(
            "SNTP timestamp precedes Unix epoch ({ntp_secs})"
        )));
    }
    let mut unix_secs = (ntp_secs - NTP_TO_UNIX_EPOCH_SECS) as i64;
    let mut nanos = ((ntp_frac * 1_000_000_000 + (1u64 << 31)) >> 32) as u32;
    if nanos >= 1_000_000_000 {
        unix_secs += 1;
        nanos -= 1_000_000_000;
    }
    DateTime::<Utc>::from_timestamp(unix_secs, nanos)
        .ok_or_else(|| BrokerError::Parse("SNTP timestamp out of range".into()))
}

/// Validates and decodes an RFC 4330 SNTP server reply packet with full LI/stratum/originate
/// checks and round-trip offset computation.
pub fn decode_sntp_measurement(
    pkt: &[u8; 48],
    expected_originate_t1: &[u8; 8],
    t1: DateTime<Utc>,
    t4: DateTime<Utc>,
) -> Result<SntpMeasurement, BrokerError> {
    let li = (pkt[0] >> 6) & 0x03;
    let mode = pkt[0] & 0x07;
    let stratum = pkt[1];

    if li == 3 {
        return Err(BrokerError::Parse(
            "SNTP server reports unsynchronized clock alarm (LI=3)".into(),
        ));
    }
    if mode != 4 {
        return Err(BrokerError::Parse(format!(
            "SNTP packet has unexpected mode={mode} (expected 4)"
        )));
    }
    if stratum == 0 || stratum >= 16 {
        return Err(BrokerError::Parse(format!(
            "SNTP server has invalid/unsynchronized stratum={stratum} (expected 1..=15)"
        )));
    }
    if &pkt[24..32] != expected_originate_t1 {
        return Err(BrokerError::Parse(
            "SNTP originate timestamp mismatch (possible spoofed/stale reply)".into(),
        ));
    }

    let t2 = ntp_bytes_to_utc(&pkt[32..40])?;
    let t3 = ntp_bytes_to_utc(&pkt[40..48])?;
    if t3 < t2 {
        return Err(BrokerError::Parse(
            "SNTP server transmit timestamp precedes receive timestamp (t3 < t2)".into(),
        ));
    }

    // RFC 4330:
    // offset theta = ((T2 - T1) + (T3 - T4)) / 2
    // delay  delta = (T4 - T1) - (T3 - T2)
    let d1 = (t2 - t1).num_milliseconds();
    let d2 = (t3 - t4).num_milliseconds();
    let offset_ms = (d1 + d2) / 2;
    let delay_ms = ((t4 - t1).num_milliseconds() - (t3 - t2).num_milliseconds()).max(0) as u64;
    let reference_utc = t4 + chrono::Duration::milliseconds(offset_ms);

    Ok(SntpMeasurement {
        measured_utc: t4,
        reference_utc,
        offset_ms,
        round_trip_delay_ms: delay_ms,
        stratum,
    })
}

/// Decodes just the validated Transmit Timestamp from a standalone SNTP server packet (rejects LI=3 & stratum 0/16+).
pub fn decode_sntp_transmit_utc(pkt: &[u8; 48]) -> Result<DateTime<Utc>, BrokerError> {
    let li = (pkt[0] >> 6) & 0x03;
    let mode = pkt[0] & 0x07;
    let stratum = pkt[1];
    if li == 3 || mode != 4 || stratum == 0 || stratum >= 16 {
        return Err(BrokerError::Parse(format!(
            "invalid/unsynchronized SNTP packet (li={li}, mode={mode}, stratum={stratum})"
        )));
    }
    ntp_bytes_to_utc(&pkt[40..48])
}

/// Encodes a valid RFC 4330 48-byte SNTP server reply echoing `originate_t1_wire` with `recv_t2` & `xmit_t3`.
pub fn encode_sntp_server_reply_for_request(
    req: &[u8; 48],
    recv_t2: DateTime<Utc>,
    xmit_t3: DateTime<Utc>,
) -> [u8; 48] {
    let mut pkt = [0u8; 48];
    pkt[0] = 0x24; // LI=0, VN=4, Mode=4 (Server)
    pkt[1] = 2; // Stratum 2
    pkt[24..32].copy_from_slice(&req[40..48]); // Echo client T1 as Originate Timestamp
    pkt[32..40].copy_from_slice(&utc_to_ntp_bytes(recv_t2));
    pkt[40..48].copy_from_slice(&utc_to_ntp_bytes(xmit_t3));
    pkt
}

/// Convenience encoder for standalone tests where T2 == T3 == `now_utc`.
pub fn encode_sntp_server_reply(now_utc: DateTime<Utc>) -> [u8; 48] {
    let req = [0u8; 48];
    encode_sntp_server_reply_for_request(&req, now_utc, now_utc)
}
