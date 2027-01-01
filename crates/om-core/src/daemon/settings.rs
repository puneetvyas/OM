//! Environment variables and file locations.

use std::path::PathBuf;

/// Where the daemon keeps its files and how it was asked to run.
pub struct Settings {
    pub home: PathBuf,
    pub socket: PathBuf,
    pub account_id: String,
    /// `OM_DEV_IN_MEMORY_HISTORY=1`: market history is lost when the daemon stops.
    pub in_memory_history: bool,
    /// `OM_PAPER_SEED_QUOTES`, for example `NSE:INFY=1500.00,NSE:TCS=4100.00`.
    pub simulated_quotes: Option<String>,
    /// `OM_INSTRUMENTS_CSV`, or `instruments.csv` in the home folder if it exists.
    pub instruments_csv: Option<PathBuf>,
    pub kite_api_key: Option<String>,
}

impl Settings {
    pub fn from_env() -> Result<Self, String> {
        let home = variable("OM_HOME")
            .map(PathBuf::from)
            .or_else(|| variable("HOME").map(|h| PathBuf::from(h).join(".om")))
            .unwrap_or_else(|| PathBuf::from(".om"));
        let account_id = variable("OM_ACCOUNT_ID").unwrap_or_else(|| "PAPER-DEFAULT".into());
        // The ID becomes part of a file name.
        let is_safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if !account_id.chars().all(is_safe) {
            return Err(format!(
                "OM_ACCOUNT_ID '{account_id}' may contain only letters, digits, '-' and '_'"
            ));
        }
        let default_csv = home.join("instruments.csv");
        Ok(Self {
            socket: variable("OM_SOCKET").map_or_else(|| home.join("core.sock"), PathBuf::from),
            account_id,
            in_memory_history: variable("OM_DEV_IN_MEMORY_HISTORY")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
            simulated_quotes: variable("OM_PAPER_SEED_QUOTES"),
            instruments_csv: variable("OM_INSTRUMENTS_CSV")
                .map(PathBuf::from)
                .or_else(|| default_csv.exists().then_some(default_csv)),
            kite_api_key: variable("OM_KITE_API_KEY"),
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

/// A variable's trimmed value; empty counts as unset.
fn variable(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}
