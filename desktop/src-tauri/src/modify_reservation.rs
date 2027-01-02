//! One reservation per order for a modify that is being sent or whose outcome is unknown.
//!
//! A confirmed modify takes the reservation before it is sent, under the store's OS lock, so two
//! windows or two copies of the app cannot both send one. Each attempt has its own owner token.
//! Only a definite reply to that attempt, or the service saying that it is settled, releases it.

use crate::reservation::{
    Dispatch, LatchStoreError, ManualClearOutcome, OrderLatchRecord, OrderReservationStore,
};
use om_domain::TradingMode;
use om_ipc::{exit_codes, replies::SettleModifyReply, IpcCommand, IpcResponse, ModifyOrderParams};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use uuid::Uuid;

/// Sent to every window when a reservation is taken, kept as unknown or released.
const CHANGED_EVENT: &str = "om://modify-reservations";

/// A reserved modify, as the desktop shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModifyReservation {
    pub internal_id: Uuid,
    /// What was sent, in words.
    pub summary: String,
    /// `true` while some window is still waiting for the reply.
    pub in_flight: bool,
    /// The order version it was sent against.
    pub sent_version: Option<u64>,
}

pub struct ModifyReservations(OrderReservationStore);

impl Default for ModifyReservations {
    fn default() -> Self {
        Self(OrderReservationStore::beside_socket(
            "desktop-modify-reservations.json",
        ))
    }
}

impl ModifyReservations {
    /// Reserves the order for one confirmed modify. An `Err` is the refusal to return: nothing may
    /// be sent.
    pub fn begin(&self, modify: &ModifyOrderParams) -> Result<Dispatch<'_>, Box<IpcResponse>> {
        let Some(version) = modify.expected_version else {
            return Err(Box::new(refuse(
                exit_codes::INVALID_INPUT,
                "MODIFY_VERSION_REQUIRED",
                "a confirmed modify must name the order version that was reviewed; nothing was sent",
            )));
        };
        let key = key(&modify.account_id, modify.mode, modify.internal_id);
        let token = Uuid::new_v4().to_string();
        let record = OrderLatchRecord::in_flight(token, describe(modify), Some(version));
        self.0.begin(&key, record).map_err(|e| Box::new(match e {
            LatchStoreError::Conflict(_) => refuse(
                exit_codes::BLOCKED,
                "MODIFY_UNRESOLVED",
                "another change to this order is being sent or has an unknown outcome; nothing was sent",
            ),
            LatchStoreError::Storage(why) => unreadable(&why),
        }))
    }

    pub fn list(
        &self,
        account_id: &str,
        mode: TradingMode,
    ) -> Result<Vec<ModifyReservation>, String> {
        let prefix = key_prefix(account_id, mode);
        let records = self.0.all()?;
        Ok(records
            .into_iter()
            .filter_map(|(key, record)| {
                Some(ModifyReservation {
                    internal_id: key.strip_prefix(&prefix)?.parse().ok()?,
                    in_flight: record.status == "in_flight",
                    sent_version: record.sent_version,
                    summary: record.summary,
                })
            })
            .collect())
    }

    /// Asks the service whether the reserved modify is over, and releases it only if so.
    ///
    /// The version sent is the one in the record, never the caller's. The token read beforehand
    /// keeps a reply about this modify from releasing a later one.
    pub fn settle(
        &self,
        account_id: String,
        mode: TradingMode,
        internal_id: Uuid,
        send: impl FnOnce(IpcCommand) -> IpcResponse,
    ) -> IpcResponse {
        let key = key(&account_id, mode, internal_id);
        let record = match self.0.get(&key) {
            Ok(Some(record)) => record,
            Ok(None) => {
                return refuse(
                    exit_codes::INVALID_INPUT,
                    "NO_UNRESOLVED_MODIFY",
                    "no change to this order is waiting to be settled",
                )
            }
            Err(why) => return unreadable(&why),
        };
        if record.status == "in_flight" {
            return refuse(
                exit_codes::BLOCKED,
                "MODIFY_IN_FLIGHT",
                "the change is still being sent; wait for its reply",
            );
        }
        let Some(sent_version) = record.sent_version else {
            return unreadable("the saved change has no order version");
        };
        let reply = send(IpcCommand::OrderSettleModify {
            account_id,
            mode,
            internal_id,
            sent_version,
        });
        let settled = reply.ok
            && reply
                .data
                .clone()
                .and_then(|d| serde_json::from_value::<SettleModifyReply>(d).ok())
                .is_some_and(|r| r.settled);
        if !settled {
            return reply;
        }
        match self.0.manual_clear(&key, &record.request_id) {
            Ok(
                ManualClearOutcome::Cleared
                | ManualClearOutcome::NotFound
                | ManualClearOutcome::OwnedByOther { .. },
            ) => reply,
            Err(why) => unreadable(&why),
        }
    }
}

fn key_prefix(account_id: &str, mode: TradingMode) -> String {
    format!("{account_id}|{}|", mode.as_db_str())
}

fn key(account_id: &str, mode: TradingMode, internal_id: Uuid) -> String {
    format!("{}{internal_id}", key_prefix(account_id, mode))
}

/// The requested terms, with every digit of each price.
fn describe(modify: &ModifyOrderParams) -> String {
    let terms = [
        modify.new_order_type.map(|t| format!("Type {t:?}")),
        modify.new_validity.map(|v| format!("Validity {v:?}")),
        modify.new_quantity.map(|q| format!("Qty {q}")),
        modify.new_price.map(|p| format!("Price {p}")),
        modify.new_trigger_price.map(|p| format!("Trigger {p}")),
        modify
            .new_market_protection
            .map(|p| format!("Protection {p:?}")),
    ];
    terms.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

fn refuse(exit_code: u8, code: &str, message: &str) -> IpcResponse {
    IpcResponse::err(Uuid::new_v4().to_string(), exit_code, code, message, None)
}

fn unreadable(why: &str) -> IpcResponse {
    refuse(exit_codes::INFRA_ERROR, "MODIFY_RESERVATION_ERROR", why)
}

/// Tells every window to read the reservations again.
pub(crate) fn announce_change(app: &AppHandle) {
    let _ = app.emit(CHANGED_EVENT, ());
}

/// Modifies of this account that are being sent or have an unknown outcome.
#[tauri::command]
pub(crate) fn list_modify_reservations(
    app: AppHandle,
    account_id: String,
    mode: TradingMode,
) -> Result<Vec<ModifyReservation>, String> {
    app.state::<ModifyReservations>().list(&account_id, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_domain::Price;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Barrier;

    const ACCOUNT: &str = "ACC-1";
    const PAPER: TradingMode = TradingMode::Paper;

    struct Shared {
        dir: PathBuf,
    }

    impl Shared {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("om-modify-test-{}", Uuid::new_v4()));
            Self { dir }
        }

        /// A store as a separate copy of the app would open it.
        fn open(&self) -> ModifyReservations {
            let path = self.dir.join("modifies.json");
            ModifyReservations(OrderReservationStore::with_path(path))
        }
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn modify(internal_id: Uuid) -> ModifyOrderParams {
        ModifyOrderParams {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id,
            new_order_type: None,
            new_validity: None,
            new_quantity: None,
            new_price: Some(Price::from_str_exact("83.1250").unwrap()),
            new_trigger_price: None,
            new_market_protection: None,
            expected_version: Some(3),
            confirm: true,
            confirm_warnings: false,
            override_note: None,
        }
    }

    fn code(result: Result<Dispatch<'_>, Box<IpcResponse>>) -> String {
        match result {
            Ok(_) => "reserved".into(),
            Err(refusal) => refusal.error.unwrap().code,
        }
    }

    fn answer(settled: bool) -> IpcResponse {
        IpcResponse::ok(
            "t",
            json!({ "settled": settled, "message": "", "order": {} }),
        )
    }

    fn settle(store: &ModifyReservations, id: Uuid, reply: IpcResponse) -> IpcResponse {
        store.settle(ACCOUNT.into(), PAPER, id, |_| reply)
    }

    #[test]
    fn of_two_confirms_at_the_same_moment_one_is_sent() {
        let shared = Shared::new();
        let id = Uuid::new_v4();
        for _ in 0..20 {
            let (a, b) = (shared.open(), shared.open());
            let (start, done) = (Barrier::new(2), Barrier::new(2));
            let confirm = |store: &ModifyReservations| {
                start.wait();
                let won = store.begin(&modify(id));
                // Hold the reservation until the other confirm has also tried.
                done.wait();
                won.map(|dispatch| dispatch.finish(false)).is_ok()
            };
            let wins = std::thread::scope(|s| {
                let other = s.spawn(|| confirm(&a));
                usize::from(confirm(&b)) + usize::from(other.join().unwrap())
            });
            assert_eq!(wins, 1);
        }
    }

    #[test]
    fn a_refused_confirm_leaves_the_other_windows_unknown_modify_in_place() {
        let shared = Shared::new();
        let (first, second) = (shared.open(), shared.open());
        let id = Uuid::new_v4();
        first.begin(&modify(id)).ok().unwrap().finish(true);
        assert_eq!(code(second.begin(&modify(id))), "MODIFY_UNRESOLVED");
        assert_eq!(
            shared.open().list(ACCOUNT, PAPER).unwrap(),
            [ModifyReservation {
                internal_id: id,
                summary: "Price 83.1250".into(),
                in_flight: false,
                sent_version: Some(3),
            }]
        );
    }

    #[test]
    fn other_orders_modes_and_accounts_are_not_blocked() {
        let shared = Shared::new();
        let store = shared.open();
        let id = Uuid::new_v4();
        let _held = store.begin(&modify(id)).ok().unwrap();
        assert_eq!(code(store.begin(&modify(Uuid::new_v4()))), "reserved");
        let mut live = modify(id);
        live.mode = TradingMode::Live;
        assert_eq!(code(store.begin(&live)), "reserved");
        let mut elsewhere = modify(id);
        elsewhere.account_id = "ACC-2".into();
        assert_eq!(code(store.begin(&elsewhere)), "reserved");
        assert_eq!(store.list("ACC-2", PAPER).unwrap().len(), 1);
    }

    #[test]
    fn a_modify_still_being_sent_cannot_be_settled() {
        let shared = Shared::new();
        let (sender, other) = (shared.open(), shared.open());
        let id = Uuid::new_v4();
        let dispatch = sender.begin(&modify(id)).ok().unwrap();
        let reply = other.settle(ACCOUNT.into(), PAPER, id, |_| {
            panic!("the service was asked")
        });
        assert_eq!(reply.error.unwrap().code, "MODIFY_IN_FLIGHT");
        assert!(other.list(ACCOUNT, PAPER).unwrap()[0].in_flight);
        dispatch.finish(false);
        assert!(other.list(ACCOUNT, PAPER).unwrap().is_empty());
        let left = std::fs::read_dir(&shared.dir).unwrap();
        let leases = left.filter(|f| {
            let name = f.as_ref().unwrap().file_name();
            name.to_string_lossy().contains("dispatch")
        });
        assert_eq!(leases.count(), 0, "one lease file per order would pile up");
    }

    #[test]
    fn only_the_service_saying_it_is_settled_releases_an_unknown_modify() {
        let shared = Shared::new();
        let store = shared.open();
        let id = Uuid::new_v4();
        // The app stopped before the reply came.
        drop(store.begin(&modify(id)).ok().unwrap());
        let store = shared.open();
        let failed = refuse(exit_codes::INFRA_ERROR, "RECONCILE_FAILED", "offline");
        for reply in [failed, answer(false), IpcResponse::ok("t", json!({}))] {
            settle(&store, id, reply);
            assert_eq!(code(store.begin(&modify(id))), "MODIFY_UNRESOLVED");
        }
        store.settle(ACCOUNT.into(), PAPER, id, |command| {
            let asked = matches!(
                command,
                IpcCommand::OrderSettleModify {
                    sent_version: 3,
                    ..
                }
            );
            assert!(asked, "{command:?}");
            answer(true)
        });
        assert_eq!(code(store.begin(&modify(id))), "reserved");
    }

    #[test]
    fn settling_an_old_modify_does_not_release_a_newer_one() {
        let shared = Shared::new();
        let (slow, quick) = (shared.open(), shared.open());
        let id = Uuid::new_v4();
        slow.begin(&modify(id)).ok().unwrap().finish(true);
        slow.settle(ACCOUNT.into(), PAPER, id, |_| {
            settle(&quick, id, answer(true));
            quick.begin(&modify(id)).ok().unwrap().finish(true);
            answer(true)
        });
        assert_eq!(code(slow.begin(&modify(id))), "MODIFY_UNRESOLVED");
    }

    #[test]
    fn nothing_is_sent_without_a_reviewed_version_or_a_readable_store() {
        let shared = Shared::new();
        let store = shared.open();
        let mut unreviewed = modify(Uuid::new_v4());
        unreviewed.expected_version = None;
        assert_eq!(code(store.begin(&unreviewed)), "MODIFY_VERSION_REQUIRED");
        std::fs::create_dir_all(&shared.dir).unwrap();
        std::fs::write(shared.dir.join("modifies.json"), b"{not json").unwrap();
        let refused = code(store.begin(&modify(Uuid::new_v4())));
        assert_eq!(refused, "MODIFY_RESERVATION_ERROR");
        assert!(store.list(ACCOUNT, PAPER).is_err());
    }
}
