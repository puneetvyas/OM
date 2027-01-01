//! Exchange holidays, special sessions and trading hours.

use crate::adapter::BrokerError;
use crate::session::ist_offset;
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc, Weekday};
use om_domain::Exchange;
use std::collections::{HashMap, HashSet};

/// A special exchange trading window (Budget Day, Diwali Muhurat Trading, or MCX partial session).
/// `confirmed = false` flags provisional timings (such as Muhurat Trading before the exchange
/// circular announces exact hours) so pre-market checks warn as the date approaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpecialSession {
    pub open_ist: NaiveTime,
    pub close_ist: NaiveTime,
    pub confirmed: bool,
}

/// Exchange holiday & special weekend session calendar.
///
/// Automatically accounts for US Daylight Saving Time on MCX (`23:30 IST` in US summer DST,
/// `23:55 IST` in US winter standard time), plus explicit exchange holidays, special
/// sessions (Budget Day, Diwali Muhurat Trading, MCX evening-only sessions), and
/// per-year coverage tracking so stale/expired calendars trigger pre-market warnings.
#[derive(Debug, Clone, Default)]
pub struct MarketCalendar {
    pub holidays: HashSet<(Exchange, NaiveDate)>,
    pub special_sessions: HashMap<(Exchange, NaiveDate), SpecialSession>,
    /// Calendar years explicitly covered by loaded circulars/entries.
    pub covered_years: HashSet<i32>,
    /// Per-exchange calendar years whose dates are provisional / pending official circular verification.
    pub provisional_exchange_years: HashSet<(Exchange, i32)>,
}

impl MarketCalendar {
    pub fn add_holiday(&mut self, exchange: Exchange, date: NaiveDate) {
        self.covered_years.insert(date.year());
        self.holidays.insert((exchange, date));
    }

    pub fn add_special_session(
        &mut self,
        exchange: Exchange,
        date: NaiveDate,
        open_ist: NaiveTime,
        close_ist: NaiveTime,
    ) {
        self.add_special_session_with_confirmation(exchange, date, open_ist, close_ist, true);
    }

    pub fn add_special_session_with_confirmation(
        &mut self,
        exchange: Exchange,
        date: NaiveDate,
        open_ist: NaiveTime,
        close_ist: NaiveTime,
        confirmed: bool,
    ) {
        self.covered_years.insert(date.year());
        self.special_sessions.insert(
            (exchange, date),
            SpecialSession {
                open_ist,
                close_ist,
                confirmed,
            },
        );
    }

    /// Marks `(exchange, year)` as provisional until verified against official exchange circulars.
    pub fn mark_exchange_year_provisional(&mut self, exchange: Exchange, year: i32) {
        self.provisional_exchange_years.insert((exchange, year));
    }

    /// Returns all exchanges whose holiday calendar for `year` is still marked provisional.
    pub fn provisional_exchanges_for_year(&self, year: i32) -> Vec<Exchange> {
        let mut out: Vec<Exchange> = self
            .provisional_exchange_years
            .iter()
            .filter_map(|&(ex, y)| (y == year).then_some(ex))
            .collect();
        out.sort_by_key(|e| e.to_string());
        out
    }

    /// Returns `true` iff this calendar contains holiday/circular coverage for `year`.
    pub fn has_coverage_for_year(&self, year: i32) -> bool {
        self.covered_years.contains(&year)
    }

    /// Returns all unconfirmed special sessions occurring within `0..=horizon_days` from `today_ist`
    /// (sorted by date, then exchange) so pre-market checks warn before provisional Muhurat dates.
    pub fn upcoming_unconfirmed_sessions(
        &self,
        today_ist: NaiveDate,
        horizon_days: i64,
    ) -> Vec<(Exchange, NaiveDate)> {
        let mut out: Vec<(Exchange, NaiveDate)> = self
            .special_sessions
            .iter()
            .filter_map(|(&(ex, date), sess)| {
                if sess.confirmed {
                    return None;
                }
                let days_until = (date - today_ist).num_days();
                (days_until >= 0 && days_until <= horizon_days).then_some((ex, date))
            })
            .collect();
        out.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
        });
        out
    }

    /// Loads exchange holidays and special sessions from a TOML file (`config/holidays.toml`).
    pub fn from_toml_str(raw: &str) -> Result<Self, BrokerError> {
        fn default_true() -> bool {
            true
        }
        #[derive(serde::Deserialize, Default)]
        struct MetaSection {
            #[serde(default)]
            covered_years: Vec<i32>,
        }
        #[derive(serde::Deserialize)]
        struct HolidayEntry {
            exchange: String,
            date: String,
        }
        #[derive(serde::Deserialize)]
        struct SpecialSessionEntry {
            exchange: String,
            date: String,
            open_ist: String,
            close_ist: String,
            #[serde(default = "default_true")]
            confirmed: bool,
        }
        #[derive(serde::Deserialize)]
        struct ProvisionalCalendarEntry {
            exchange: String,
            year: i32,
        }
        #[derive(serde::Deserialize)]
        struct HolidayFile {
            #[serde(default)]
            meta: MetaSection,
            #[serde(default)]
            provisional_calendars: Vec<ProvisionalCalendarEntry>,
            #[serde(default)]
            holidays: Vec<HolidayEntry>,
            #[serde(default)]
            special_sessions: Vec<SpecialSessionEntry>,
        }

        let parsed: HolidayFile = toml::from_str(raw)
            .map_err(|e| BrokerError::Parse(format!("invalid holidays TOML: {e}")))?;
        let mut cal = Self::default();
        for y in parsed.meta.covered_years {
            cal.covered_years.insert(y);
        }
        for p in parsed.provisional_calendars {
            let ex = parse_exchange(&p.exchange)?;
            cal.mark_exchange_year_provisional(ex, p.year);
        }

        for h in parsed.holidays {
            let ex = parse_exchange(&h.exchange)?;
            let date = NaiveDate::parse_from_str(h.date.trim(), "%Y-%m-%d").map_err(|e| {
                BrokerError::Parse(format!("invalid holiday date '{}': {e}", h.date))
            })?;
            cal.add_holiday(ex, date);
        }
        for s in parsed.special_sessions {
            let ex = parse_exchange(&s.exchange)?;
            let date = NaiveDate::parse_from_str(s.date.trim(), "%Y-%m-%d").map_err(|e| {
                BrokerError::Parse(format!("invalid special session date '{}': {e}", s.date))
            })?;
            let open = NaiveTime::parse_from_str(s.open_ist.trim(), "%H:%M").map_err(|e| {
                BrokerError::Parse(format!("invalid open_ist '{}': {e}", s.open_ist))
            })?;
            let close = NaiveTime::parse_from_str(s.close_ist.trim(), "%H:%M").map_err(|e| {
                BrokerError::Parse(format!("invalid close_ist '{}': {e}", s.close_ist))
            })?;
            if close <= open {
                return Err(BrokerError::InvalidInput(format!(
                    "special session close_ist ({close}) must be after open_ist ({open})"
                )));
            }
            cal.add_special_session_with_confirmation(ex, date, open, close, s.confirmed);
        }
        Ok(cal)
    }
}

/// Returns `true` if `date` falls inside US Daylight Saving Time (2nd Sunday of March through
/// the day before the 1st Sunday of November), which governs MCX's 23:30 vs 23:55 IST close.
pub fn is_us_dst_date(date: NaiveDate) -> bool {
    let year = date.year();
    let march_1 = NaiveDate::from_ymd_opt(year, 3, 1).expect("valid date");
    let days_to_sun_mar = (7 - march_1.weekday().num_days_from_sunday()) % 7;
    let second_sunday_march =
        NaiveDate::from_ymd_opt(year, 3, 1 + days_to_sun_mar + 7).expect("valid date");

    let nov_1 = NaiveDate::from_ymd_opt(year, 11, 1).expect("valid date");
    let days_to_sun_nov = (7 - nov_1.weekday().num_days_from_sunday()) % 7;
    let first_sunday_nov =
        NaiveDate::from_ymd_opt(year, 11, 1 + days_to_sun_nov).expect("valid date");

    date >= second_sunday_march && date < first_sunday_nov
}

/// Explicit exchange market-hours classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketHoursStatus {
    /// Confirmed exchange trading session is currently open.
    Open,
    /// Confirmed holiday, weekend, or outside trading hours.
    Closed,
    /// Date carries an unconfirmed provisional special session (e.g. Diwali Muhurat before circular timing).
    /// Automation MUST NOT treat provisional hours as authoritative.
    UncertainProvisional { in_provisional_window: bool },
}

/// Evaluates whether `now_utc` falls inside confirmed market hours, confirmed closed hours, or
/// an unconfirmed/provisional schedule for `exchange` in IST.
pub fn market_hours_status_ist(
    exchange: Exchange,
    now_utc: DateTime<Utc>,
    calendar: &MarketCalendar,
) -> MarketHoursStatus {
    let ist_dt = now_utc.with_timezone(&ist_offset());
    let date = ist_dt.date_naive();
    let t = ist_dt.time();
    let is_provisional_calendar = calendar
        .provisional_exchange_years
        .contains(&(exchange, date.year()));

    // Special sessions (e.g., Budget Day, MCX partial sessions, Muhurat Trading) take precedence!
    if let Some(sess) = calendar.special_sessions.get(&(exchange, date)) {
        let in_window = t >= sess.open_ist && t <= sess.close_ist;
        if !sess.confirmed || is_provisional_calendar {
            return MarketHoursStatus::UncertainProvisional {
                in_provisional_window: in_window,
            };
        }
        return if in_window {
            MarketHoursStatus::Open
        } else {
            MarketHoursStatus::Closed
        };
    }
    if calendar.holidays.contains(&(exchange, date)) {
        return if is_provisional_calendar {
            MarketHoursStatus::UncertainProvisional {
                in_provisional_window: false,
            }
        } else {
            MarketHoursStatus::Closed
        };
    }
    if matches!(ist_dt.weekday(), Weekday::Sat | Weekday::Sun) {
        return MarketHoursStatus::Closed;
    }

    let (open, close) = match exchange {
        Exchange::NSE | Exchange::BSE | Exchange::NFO | Exchange::BFO => (
            NaiveTime::from_hms_opt(9, 15, 0).unwrap(),
            NaiveTime::from_hms_opt(15, 30, 0).unwrap(),
        ),
        Exchange::CDS => (
            NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
        ),
        Exchange::MCX => {
            let mcx_close = if is_us_dst_date(date) {
                NaiveTime::from_hms_opt(23, 30, 0).unwrap()
            } else {
                NaiveTime::from_hms_opt(23, 55, 0).unwrap()
            };
            (NaiveTime::from_hms_opt(9, 0, 0).unwrap(), mcx_close)
        }
    };
    let in_regular = t >= open && t <= close;
    // Note: on a provisional calendar, only dates explicitly listed as holidays or special
    // sessions return `UncertainProvisional` (above). Regular weekdays return `Open` inside
    // standard hours so live tick freshness decides (and unlisted holidays naturally stall as
    // `NoTickReceived`), and `Closed` outside standard hours.
    if in_regular {
        MarketHoursStatus::Open
    } else {
        MarketHoursStatus::Closed
    }
}

/// Returns `true` ONLY when `exchange` is confirmed open at `now_utc` (`MarketHoursStatus::Open`).
/// Unconfirmed provisional sessions return `false` — inspect `market_hours_status_ist` directly
/// to distinguish `Closed` from `UncertainProvisional`.
pub fn is_within_market_hours_ist(
    exchange: Exchange,
    now_utc: DateTime<Utc>,
    calendar: &MarketCalendar,
) -> bool {
    matches!(
        market_hours_status_ist(exchange, now_utc, calendar),
        MarketHoursStatus::Open
    )
}

fn parse_exchange(raw: &str) -> Result<Exchange, BrokerError> {
    Exchange::from_code(raw)
        .ok_or_else(|| BrokerError::Parse(format!("unsupported exchange '{raw}' in calendar")))
}
