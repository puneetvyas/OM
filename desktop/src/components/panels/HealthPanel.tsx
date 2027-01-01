import { useEffect, useState } from "react";
import { validateShortcutUpdate } from "../../services/shortcuts";
import { useWorkspace } from "../../state/workspaceStore";
import type { HistorySinkHealthWire } from "../../types/ipc";
import type { ShortcutAction } from "../../types/workspace";

/**
 * Health, OAuth (`ACC-1..2`), Pre-Market (`ACC-3`), Audit, Backup (`SEC-3`), Reconcile
 * & draft-based Shortcuts editor (`WSP-5`, `C1-9`: edits saved on explicit Save only).
 */
export function HealthPanel() {
  const ws = useWorkspace();
  const [subTab, setSubTab] = useState<"health" | "shortcuts">("health");
  const [doctor, setDoctor] = useState<Record<string, unknown> | null>(null);
  const [premarket, setPremarket] = useState<Record<string, unknown> | null>(null);
  const [backupPath, setBackupPath] = useState("");
  const [actionMsg, setActionMsg] = useState<{ ok: boolean; text: string } | null>(null);
  const [drafts, setDrafts] = useState<Record<ShortcutAction, string>>(ws.shortcuts);
  const [shortcutErr, setShortcutErr] = useState<string | null>(null);
  const [shortcutOk, setShortcutOk] = useState<string | null>(null);

  useEffect(() => {
    setDrafts(ws.shortcuts);
  }, [ws.shortcuts]);

  const loadHealth = async () => {
    if (!ws.envReady || !ws.env.account_id) return;
    const scope = { account_id: ws.env.account_id, mode: ws.mode };
    const [d, p] = await Promise.all([
      ws.client.call<Record<string, unknown>>({ op: "doctor", ...scope }),
      ws.client.call<Record<string, unknown>>({ op: "session_premarket", ...scope }),
    ]);
    if (d.ok && d.data) setDoctor(d.data);
    if (p.ok && p.data) setPremarket(p.data);
  };

  useEffect(() => {
    void loadHealth();
  }, [ws.client, ws.envReady, ws.env.account_id, ws.mode]);

  const runAction = async (label: string, fn: () => Promise<{ ok: boolean; error?: { message: string } }>) => {
    const r = await fn();
    setActionMsg({
      ok: r.ok,
      text: r.ok ? `${label}: OK` : `${label} failed: ${r.error?.message || "unknown error"}`,
    });
    await loadHealth();
    await ws.refreshHeaderStatus();
  };

  const commitShortcut = async (action: ShortcutAction) => {
    const res = validateShortcutUpdate(ws.shortcuts, action, drafts[action]);
    if (!res.ok) {
      setShortcutOk(null);
      setShortcutErr(res.reason);
      return;
    }
    const committed = await ws.commitShortcut(action, res.value);
    if (!committed.ok) {
      setShortcutOk(null);
      setShortcutErr(committed.error || "Failed to bind shortcut");
      return;
    }
    setShortcutErr(null);
    setShortcutOk(`Saved ${action} = ${res.value}`);
  };

  const auditChain = doctor?.audit_chain as { ok?: boolean; entries_checked?: number } | undefined;
  const sink = doctor?.history_sink as Partial<HistorySinkHealthWire> | undefined;
  const totalDropped = (sink?.dropped_ticks ?? 0) + (sink?.dropped_candles ?? 0);

  return (
    <>
      <div className="tabs">
        <button type="button" className={`btn-xs tab ${subTab === "health" ? "active" : ""}`} onClick={() => setSubTab("health")}>
          Health &amp; Controls
        </button>
        <button type="button" className={`btn-xs tab ${subTab === "shortcuts" ? "active" : ""}`} onClick={() => setSubTab("shortcuts")}>
          Shortcuts (WSP-5)
        </button>
      </div>

      {subTab === "health" ? (
        <>
          <div className="kv-grid">
            <div className="kv-card"><div className="k">Audit Chain</div><div className="v">{auditChain?.ok ? `OK (${auditChain.entries_checked ?? 0})` : "Check"}</div></div>
            <div className="kv-card"><div className="k">Premarket</div><div className="v">{String(premarket?.verdict ?? "—")}</div></div>
            <div className="kv-card"><div className="k">History Errors</div><div className="v mono">{sink?.write_errors ?? 0}</div></div>
            <div className="kv-card"><div className="k">Dropped (T/C)</div><div className="v mono">{totalDropped} ({sink?.dropped_ticks ?? 0}/{sink?.dropped_candles ?? 0})</div></div>
          </div>

          <div className="row">
            <button type="button" className="btn-xs" disabled={!ws.envReady} onClick={() => void runAction("Reconcile", () => ws.client.call({ op: "reconcile_now", account_id: ws.env.account_id, mode: ws.mode }))}>
              Reconcile Now
            </button>
            <button type="button" className="btn-xs" disabled={!ws.envReady} onClick={() => void runAction("OAuth Login", () => ws.client.call({ op: "session_login", account_id: ws.env.account_id, mode: ws.mode, timeout_secs: 120 }))}>
              OAuth Login
            </button>
            <button type="button" className="btn-xs" disabled={!ws.envReady} onClick={() => void runAction("Logout", () => ws.client.call({ op: "session_logout", account_id: ws.env.account_id, mode: ws.mode }))}>
              Logout
            </button>
            <button type="button" className="btn-xs" disabled={!ws.envReady} onClick={() => void loadHealth()}>
              Refresh Doctor
            </button>
          </div>

          <div className="row">
            <input
              aria-label="Backup path"
              placeholder="/abs/path/backup.ombackup"
              value={backupPath}
              onChange={(e) => setBackupPath(e.target.value)}
              style={{ flex: 1 }}
            />
            <button
              type="button"
              className="btn-xs"
              disabled={!ws.envReady || !backupPath.trim()}
              onClick={() =>
                void runAction("Backup Create", () =>
                  ws.client.call({ op: "backup_create", account_id: ws.env.account_id, mode: ws.mode, out_path: backupPath.trim() }),
                )
              }
            >
              Backup Create
            </button>
            <button
              type="button"
              className="btn-xs"
              disabled={!ws.envReady || !backupPath.trim()}
              onClick={() =>
                void runAction("Backup Verify", () =>
                  ws.client.call({ op: "backup_verify", account_id: ws.env.account_id, mode: ws.mode, path: backupPath.trim() }),
                )
              }
            >
              Backup Verify
            </button>
          </div>

          {actionMsg && <div className={`alert ${actionMsg.ok ? "ok" : "err"}`}>{actionMsg.text}</div>}
          <div className="muted mono" style={{ fontSize: 10 }}>Socket: {ws.env.socket_path}</div>
        </>
      ) : (
        <>
          {shortcutErr && <div className="alert err" role="alert">{shortcutErr}</div>}
          {shortcutOk && <div className="alert ok">{shortcutOk}</div>}
          <table className="grid-table">
            <thead><tr><th>Action</th><th>Shortcut</th><th /></tr></thead>
            <tbody>
              {(Object.keys(ws.shortcuts) as ShortcutAction[]).map((action) => (
                <tr key={action}>
                  <td className="mono">{action}</td>
                  <td>
                    <input
                      aria-label={`Shortcut for ${action}`}
                      className="mono"
                      value={drafts[action]}
                      onChange={(e) => setDrafts((prev) => ({ ...prev, [action]: e.target.value }))}
                    />
                  </td>
                  <td>
                    <button type="button" className="btn-xs btn-primary" onClick={() => void commitShortcut(action)}>
                      Save
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
    </>
  );
}
