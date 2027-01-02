import { useState } from "react";
import { formatPrice, isPositiveDecimalString } from "../../services/format";
import type { ModifyReservations } from "../../state/modifyReservations";
import { useWorkspace } from "../../state/workspaceStore";
import {
  EXIT_CODES,
  isModifiable,
  type ModifyOrderParams,
  type ModifyPreview,
  type OrderWireRow,
  type SettleModifyReply,
} from "../../types/ipc";

/** The new terms, or `null` for each one left as it is. */
type Changes = Pick<ModifyOrderParams, "new_quantity" | "new_price" | "new_trigger_price">;

export interface ModifyResult {
  tone: "ok" | "warn";
  text: string;
}

/**
 * Changes the quantity and prices of a resting order. Preview first: Confirm sends only what was
 * last previewed, and the service refuses it if the order has changed since.
 */
export function ModifyOrderForm({
  order,
  reservations,
  onClose,
  onSending,
  onDone,
}: {
  order: OrderWireRow;
  reservations: ModifyReservations;
  onClose: () => void;
  onSending: (sending: boolean) => void;
  onDone: (result: ModifyResult) => void;
}) {
  const ws = useWorkspace();
  const target = { account_id: ws.env.account_id, mode: ws.mode };
  const [quantity, setQuantity] = useState(String(order.quantity));
  const [price, setPrice] = useState(order.price ?? "");
  const [trigger, setTrigger] = useState(order.trigger_price ?? "");
  const [acceptWarnings, setAcceptWarnings] = useState(false);
  const [note, setNote] = useState("");
  const [previewed, setPreviewed] = useState<{ changes: Changes; reply: ModifyPreview } | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState<"previewing" | "sending" | "settling" | null>(null);
  // The native record normally shows this too. Kept here in case it cannot be read.
  const [replyLost, setReplyLost] = useState(false);

  const reserved = reservations.find(order.internal_id);
  const sentElsewhere = reserved?.in_flight === true && busy !== "sending";
  const outcomeUnknown = (replyLost || reserved?.in_flight === false) && busy !== "sending";
  const canStillChange = isModifiable(order);
  const changedSincePreview = (order.version ?? 0) > (previewed?.reply.current.version ?? Infinity);
  const locked =
    busy !== null || reserved !== undefined || replyLost || reservations.error !== null || !canStillChange;

  const edit = (apply: () => void) => {
    setPreviewed(null);
    setProblem(null);
    apply();
  };

  const readChanges = (): Changes | { error: string } => {
    const newQuantity = quantity.trim();
    const newPrice = price.trim();
    const newTrigger = trigger.trim();
    if (!/^[1-9]\d*$/.test(newQuantity)) return { error: "Quantity must be a positive integer" };
    if (Number(newQuantity) <= order.filled_quantity) {
      return { error: `Quantity must be more than the ${order.filled_quantity} already filled` };
    }
    if (order.price && !isPositiveDecimalString(newPrice)) return { error: "Enter a valid positive decimal limit price" };
    if (order.trigger_price && !isPositiveDecimalString(newTrigger)) {
      return { error: "Enter a valid positive decimal trigger price" };
    }
    const changes: Changes = {
      new_quantity: Number(newQuantity) === order.quantity ? null : Number(newQuantity),
      new_price: order.price && newPrice !== order.price ? newPrice : null,
      new_trigger_price: order.trigger_price && newTrigger !== order.trigger_price ? newTrigger : null,
    };
    const unchanged = Object.values(changes).every((change) => change === null);
    return unchanged ? { error: "Nothing has changed" } : changes;
  };

  const send = <T,>(changes: Changes, expectedVersion: number | null) =>
    ws.client.call<T>({
      op: "order_modify",
      ...target,
      internal_id: order.internal_id,
      new_order_type: null,
      new_validity: null,
      new_market_protection: null,
      ...changes,
      expected_version: expectedVersion,
      confirm: expectedVersion !== null,
      confirm_warnings: acceptWarnings,
      override_note: note.trim() || null,
    });

  const preview = async () => {
    const changes = readChanges();
    setPreviewed(null);
    if ("error" in changes) {
      setProblem(changes.error);
      return;
    }
    setProblem(null);
    setBusy("previewing");
    try {
      const reply = await send<ModifyPreview>(changes, null);
      if (reply.ok && reply.data?.current.version !== undefined) setPreviewed({ changes, reply: reply.data });
      else setProblem(`[exit ${reply.exit_code}] ${reply.error?.message || "Preview refused"}`);
    } finally {
      setBusy(null);
    }
  };

  const confirm = async () => {
    const version = previewed?.reply.current.version;
    if (!previewed || version === undefined) return;
    const { changes } = previewed;
    setPreviewed(null);
    setBusy("sending");
    onSending(true);
    try {
      const reply = await send<{ ledger_error?: string | null }>(changes, version);
      if (reply.exit_code === EXIT_CODES.UNKNOWN_ORDER) {
        setReplyLost(true);
        setProblem(reply.error?.message || "No reply");
      } else if (!reply.ok) {
        setProblem(`[exit ${reply.exit_code}] ${reply.error?.message || "Modify failed"}`);
      } else if (reply.data?.ledger_error) {
        onDone({
          tone: "warn",
          text: `The broker accepted the change to ${order.exchange}:${order.tradingsymbol}, but OM could not save it: ${reply.data.ledger_error}. Reconcile before trading it again.`,
        });
      } else {
        onDone({ tone: "ok", text: `Modified ${order.exchange}:${order.tradingsymbol}` });
      }
      await reservations.refresh();
    } finally {
      setBusy(null);
      onSending(false);
    }
  };

  /** Only the service can say that the change is over. The native app then releases the order. */
  const settle = async () => {
    setBusy("settling");
    try {
      const reply = await ws.client.call<SettleModifyReply>({
        op: "order_settle_modify",
        ...target,
        internal_id: order.internal_id,
        sent_version: reserved?.sent_version ?? 0,
      });
      if (reply.error?.code === "NO_UNRESOLVED_MODIFY") {
        setReplyLost(false);
        setProblem("The earlier change is already settled. Check the order's terms before changing it.");
      } else if (!reply.ok || !reply.data) {
        setProblem(`[exit ${reply.exit_code}] ${reply.error?.message || "Could not check the change"}`);
      } else if (!reply.data.settled) {
        setProblem(`${reply.data.message} Try again shortly.`);
      } else {
        const now = reply.data.order;
        const terms = describeTerms({ current: now, proposed: now }).join(", ");
        setReplyLost(false);
        onDone({ tone: "ok", text: `${reply.data.message} ${order.exchange}:${order.tradingsymbol}: ${terms}` });
      }
      await reservations.refresh();
    } finally {
      setBusy(null);
    }
  };

  return (
    <section className="alert" aria-label="Modify order">
      <div className="row">
        <strong>
          Modify {order.side} {order.exchange}:{order.tradingsymbol}
        </strong>
        {order.filled_quantity > 0 && <span className="muted">{order.filled_quantity} already filled</span>}
      </div>
      <fieldset className="row plain" disabled={locked}>
        <div className="field">
          <label>Qty</label>
          <input aria-label="New quantity" className="mono" value={quantity} onChange={(e) => edit(() => setQuantity(e.target.value))} />
        </div>
        {order.price && (
          <div className="field">
            <label>Price</label>
            <input aria-label="New price" className="mono" value={price} onChange={(e) => edit(() => setPrice(e.target.value))} />
          </div>
        )}
        {order.trigger_price && (
          <div className="field">
            <label>Trigger</label>
            <input aria-label="New trigger price" className="mono" value={trigger} onChange={(e) => edit(() => setTrigger(e.target.value))} />
          </div>
        )}
        <label className="row">
          <input type="checkbox" checked={acceptWarnings} onChange={(e) => edit(() => setAcceptWarnings(e.target.checked))} />
          Accept risk warnings
        </label>
        {acceptWarnings && (
          <input aria-label="Modify note" placeholder="Reason" value={note} onChange={(e) => edit(() => setNote(e.target.value))} />
        )}
      </fieldset>

      {reservations.error !== null && (
        <div className="alert err" role="alert">
          Cannot read whether an earlier change is still unsettled, so none can be sent: {reservations.error}
        </div>
      )}
      {sentElsewhere && (
        <div className="alert warn" role="alert">A change to this order is being sent ({reserved?.summary}).</div>
      )}
      {!canStillChange && !outcomeUnknown && <div className="alert warn" role="alert">This order can no longer be modified.</div>}
      {outcomeUnknown && (
        <div className="alert err" role="alert">
          <strong>Outcome unknown</strong> for the change sent earlier{reserved && ` (${reserved.summary})`}. It may have
          reached the broker. Do not send it again. Check with the broker to find out.
        </div>
      )}
      {problem && <div className="alert warn" role="alert">{problem}</div>}
      {previewed && (
        <div className={`alert ${changedSincePreview ? "warn" : "ok"}`} role="status">
          {describeTerms(previewed.reply).map((line) => <div key={line}>{line}</div>)}
          <div className="muted">
            {changedSincePreview ? "The order has changed since. Preview again." : "Risk checks run when you confirm."}
          </div>
        </div>
      )}

      <div className="row">
        {outcomeUnknown ? (
          <button type="button" className="btn-primary" disabled={busy !== null} onClick={() => void settle()}>
            Check outcome
          </button>
        ) : (
          <>
            <button type="button" disabled={locked} onClick={() => void preview()}>
              Preview change
            </button>
            <button type="button" className="btn-primary" disabled={locked || !previewed || changedSincePreview} onClick={() => void confirm()}>
              Confirm change
            </button>
          </>
        )}
        <button type="button" disabled={busy !== null} onClick={onClose}>
          Close
        </button>
      </div>
    </section>
  );
}

/** Each term the service reports, with an arrow where it would change. */
function describeTerms({ current, proposed }: ModifyPreview): string[] {
  const line = (name: string, from: string, to: string) => `${name} ${from === to ? to : `${from} → ${to}`}`;
  const lines = [line("Qty", String(current.quantity), String(proposed.quantity))];
  if (proposed.price) lines.push(line("Price", formatPrice(current.price), formatPrice(proposed.price)));
  if (proposed.trigger_price) {
    lines.push(line("Trigger", formatPrice(current.trigger_price), formatPrice(proposed.trigger_price)));
  }
  return lines;
}
