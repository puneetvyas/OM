//! Environment variables and file locations.

use om_core::DEFAULT_KITE_CALLBACK_PORT;
use om_ipc::location::{self, environment as variable};
use std::path::PathBuf;

/// Where the daemon keeps its files and how it was asked to run.
pub struct Settings {
    /// `OM_DEMO=1`: sample instruments and prices, no Keychain and no network.
    pub demo: bool,
    pub home: PathBuf,
    pub socket: PathBuf,
    pub account_id: String,
    /// `OM_DEV_IN_MEMORY_HISTORY=1`: market history is lost when the daemon stops.
    pub in_memory_history: bool,
    /// `OM_PAPER_SEED_QUOTES`, for example `NSE:INFY=1500.00,NSE:TCS=4100.00`.
    pub simulated_quotes: Option<String>,
    /// `OM_INSTRUMENTS_CSV`, or `instruments.csv` in the home folder if it exists.
    pub instruments_csv: Option<PathBuf>,
    /// Registered loopback OAuth callback port (`OM_KITE_CALLBACK_PORT`, default `8787`).
    pub kite_callback_port: u16,
}

impl Settings {
    pub fn from_env() -> Result<Self, String> {
        let home = location::home(variable)?;
        let demo = location::is_demo(variable);
        let account_id = variable("OM_ACCOUNT_ID").unwrap_or_else(|| "PAPER-DEFAULT".into());
        // The ID becomes part of a file name.
        let is_safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if !account_id.chars().all(is_safe) {
            return Err(format!(
                "OM_ACCOUNT_ID '{account_id}' may contain only letters, digits, '-' and '_'"
            ));
        }
        let kite_callback_port = match variable("OM_KITE_CALLBACK_PORT") {
            Some(raw) => {
                let port: u16 = raw.trim().parse().map_err(|_| {
                    format!("OM_KITE_CALLBACK_PORT '{raw}' must be a valid TCP port (1..=65535)")
                })?;
                if port == 0 {
                    return Err(
                        "OM_KITE_CALLBACK_PORT must be a fixed registered port (1..=65535), not 0"
                            .into(),
                    );
                }
                port
            }
            None => DEFAULT_KITE_CALLBACK_PORT,
        };
        let default_csv = home.join("instruments.csv");
        Ok(Self {
            socket: location::socket(variable, None)?,
            account_id,
            in_memory_history: demo
                || variable("OM_DEV_IN_MEMORY_HISTORY")
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
            simulated_quotes: variable("OM_PAPER_SEED_QUOTES"),
            instruments_csv: variable("OM_INSTRUMENTS_CSV")
                .map(PathBuf::from)
                .or_else(|| default_csv.exists().then_some(default_csv)),
            kite_callback_port,
            demo,
            home,
        })
    }

    pub fn ledger_path(&self) -> PathBuf {
        self.home.join("ledger.db")
    }

    pub fn anchor_path(&self) -> PathBuf {
        self.home.join("audit.anchor")
    }

    pub fn history_dir(&self) -> PathBuf {
        self.home.join("market_data")
    }

    pub fn paper_book_path(&self) -> PathBuf {
        self.home.join(format!("paper-{}.json", self.account_id))
    }
}
