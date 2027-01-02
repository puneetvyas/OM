import { useMemo, useState } from "react";
import { parsePaletteCommand } from "../services/commandParser";
import { useWorkspace } from "../state/workspaceStore";

function formatValidity(v: "Day" | "Ioc" | { TtlMinutes: number }): string {
  if (v === "Day") return "DAY";
  if (v === "Ioc") return "IOC";
  return `TTL ${v.TtlMinutes}m`;
}

/** Command palette (`WSP-4`): opens/focuses ticket with pre-filled params (never skips preview). */
export function CommandPalette() {
  const ws = useWorkspace();
  const [query, setQuery] = useState("");
  const parsed = useMemo(() => parsePaletteCommand(query), [query]);

  if (!ws.paletteOpen) return null;

  const close = () => {
    setQuery("");
    ws.setPaletteOpen(false);
  };

  const execute = async () => {
    if (!parsed) return;
    switch (parsed.kind) {
      case "order_prefill":
        ws.selectSymbol("A", { exchange: parsed.exchange, tradingsymbol: parsed.tradingsymbol });
        ws.openOrFocusTicket({
          exchange: parsed.exchange,
          tradingsymbol: parsed.tradingsymbol,
          side: parsed.side,
          quantity: parsed.quantity,
          orderType: parsed.orderType,
          price: parsed.price,
          triggerPrice: parsed.triggerPrice,
          product: parsed.product,
          validity: parsed.validity,
          nonce: Date.now(),
        });
        close();
        return;
      case "halt":
        close();
        await ws.triggerImmediateHalt("Command palette HALT");
        return;
      case "flatten":
        close();
        ws.setEmergencyModal({ kind: "flatten" });
        return;
      case "lock":
        if (ws.envReady) {
          await ws.client.call({
            op: "risk_lock",
            account_id: ws.env.account_id,
            mode: ws.mode,
            note: "Command palette LOCK",
          });
          await ws.refreshHeaderStatus();
        }
        close();
        return;
      case "unlock":
        close();
        ws.setEmergencyModal({ kind: "unlock" });
        return;
      case "reconcile":
        if (ws.envReady) {
          await ws.client.call({
            op: "reconcile_now",
            account_id: ws.env.account_id,
            mode: ws.mode,
          });
        }
        close();
        return;
      case "layout": {
        const match = ws.layouts.find((l) => l.name.toLowerCase().includes(parsed.name.toLowerCase()));
        if (match) ws.selectLayout(match.id);
        close();
        return;
      }
      case "theme":
        ws.setTheme(parsed.theme);
        close();
        return;
      case "quote":
        ws.selectSymbol("A", { exchange: parsed.exchange, tradingsymbol: parsed.tradingsymbol });
        close();
        return;
      case "error":
        return;
    }
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-label="Command palette" onClick={close}>
      <div className="modal" onClick={(e) => e.stopPropagation()}>
        <div className="row" style={{ justifyContent: "space-between" }}>
          <strong>Command Palette</strong>
          <button type="button" className="btn-xs" onClick={close}>Esc</button>
        </div>
        <input
          autoFocus
          aria-label="Command input"
          placeholder="e.g. BUY INFY 10 LIMIT 1500 | HALT | FLATTEN | THEME light | LAYOUT Options"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Escape") close();
            if (e.key === "Enter") void execute();
          }}
        />
        {parsed && parsed.kind === "error" && (
          <div className="alert err">{parsed.message}</div>
        )}
        {parsed && parsed.kind === "order_prefill" && (
          <div className="alert ok">
            Opens pre-filled ticket (preview first — does NOT send):{" "}
            <strong className="mono">
              {parsed.side.toUpperCase()} {parsed.exchange}:{parsed.tradingsymbol} {parsed.quantity}{" "}
              {parsed.orderType} {parsed.price || ""} {parsed.product} {formatValidity(parsed.validity)}
            </strong>
          </div>
        )}
        {parsed && parsed.kind !== "error" && parsed.kind !== "order_prefill" && (
          <div className="alert ok">
            Action ready: <strong>{parsed.kind.toUpperCase()}</strong>
          </div>
        )}
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <button
            type="button"
            className="btn-primary"
            disabled={!parsed || parsed.kind === "error"}
            onClick={() => void execute()}
          >
            Run
          </button>
        </div>
      </div>
    </div>
  );
}
