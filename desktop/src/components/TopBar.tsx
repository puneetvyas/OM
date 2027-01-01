import { useState } from "react";
import { useWorkspace } from "../state/workspaceStore";
import type { ThemeMode } from "../types/workspace";

/**
 * Persistent top bar rendered on EVERY window (main and popout):
 * Paper/Live banner (`ACC-6`), account & session (`ACC-2`), FeedHealth 3-state indicator (`NFR-7`),
 * config_error & globalHaltWarning banners (`C1-9`, `C1-15`), layout & theme switchers,
 * command palette, Lock/Unlock, Flatten, and immediate one-click HALT (`STP-1`, `STP-3`).
 */
export function TopBar({ popoutLabel }: { popoutLabel?: string }) {
  const ws = useWorkspace();
  const [savingLayout, setSavingLayout] = useState(false);
  const [layoutName, setLayoutName] = useState("");

  const handleLockClick = async () => {
    if (!ws.envReady || !ws.env.account_id) return;
    if (ws.riskState?.isLocked) {
      ws.setEmergencyModal({ kind: "unlock" });
    } else {
      await ws.client.call({
        op: "risk_lock",
        account_id: ws.env.account_id,
        mode: ws.mode,
        note: "Manual lock from TopBar",
      });
      await ws.refreshHeaderStatus();
    }
  };

  const feedTone =
    ws.feedHealth === "Healthy"
      ? "ok"
      : ws.feedHealth === "DegradedWarning"
        ? "warn"
        : ws.feedHealth === "Unhealthy" || ws.feedHealth === "Unavailable"
          ? "err"
          : "";

  const feedLabel =
    ws.feedHealth === "Healthy"
      ? "Healthy"
      : ws.feedHealth === "DegradedWarning"
        ? "Degraded (5s+)"
        : ws.feedHealth === "Unhealthy"
          ? "Unhealthy"
          : ws.feedHealth === "Unavailable"
            ? "Daemon Unavailable"
            : "Checking";

  return (
    <>
      {ws.client.isPreview && (
        <div className="preview-strip" role="status">
          BROWSER PREVIEW (NO DAEMON) — Run via Tauri with om-core for real Paper IPC
        </div>
      )}
      {ws.env.config_error && (
        <div className="alert err" role="alert" style={{ borderRadius: 0 }}>
          <strong>OM CONFIGURATION ERROR:</strong> {ws.env.config_error}
        </div>
      )}
      {ws.globalHaltWarning && (
        <div className="alert warn" role="alert" style={{ borderRadius: 0 }}>
          <strong>{ws.globalHaltWarning}</strong>
        </div>
      )}
      {ws.daemonConnected === false && (
        <div className="alert err" role="alert" style={{ borderRadius: 0 }}>
          <strong>DAEMON DISCONNECTED:</strong> Displayed account and market values may be stale or unavailable.
        </div>
      )}
      <header className="top-bar" aria-label="OM Terminal controls">
        <span className={`mode-pill ${ws.mode === "Live" ? "live" : "paper"}`}>
          {ws.mode === "Live" ? "LIVE MODE" : "PAPER MODE"}
        </span>
        <span className="badge mono" title={ws.env.socket_path}>
          {ws.envReady ? ws.env.account_id : "Resolving account…"}
          {ws.env.is_demo ? " · DEMO" : ""}
        </span>
        <span className={`badge ${ws.sessionState === "SignedIn" ? "ok" : "warn"}`}>
          Session: {ws.sessionState}
        </span>
        <span className={`badge ${feedTone}`}>Feed: {feedLabel}</span>
        {ws.riskState?.isHalted && <span className="badge err">HALTED</span>}
        {ws.riskState?.isLocked && <span className="badge warn">LOCKED</span>}
        {popoutLabel && <span className="badge">Popout: {popoutLabel}</span>}

        <div className="top-spacer" />

        {!popoutLabel && (
          <>
            <select
              aria-label="Workspace layout"
              value={ws.activeLayout.id}
              onChange={(e) => ws.selectLayout(e.target.value)}
            >
              {ws.layouts.map((l) => (
                <option key={l.id} value={l.id}>
                  {l.name}
                </option>
              ))}
            </select>
            {savingLayout ? (
              <form
                className="row"
                onSubmit={(e) => {
                  e.preventDefault();
                  ws.saveCustomLayout(layoutName);
                  setLayoutName("");
                  setSavingLayout(false);
                }}
              >
                <input
                  aria-label="New layout name"
                  placeholder="Layout name"
                  value={layoutName}
                  onChange={(e) => setLayoutName(e.target.value)}
                  style={{ width: 110 }}
                />
                <button type="submit" className="btn-xs btn-primary">Save</button>
                <button type="button" className="btn-xs" onClick={() => setSavingLayout(false)}>Cancel</button>
              </form>
            ) : (
              <button type="button" className="btn-xs" onClick={() => setSavingLayout(true)}>
                Save Layout
              </button>
            )}
          </>
        )}

        <select
          aria-label="Theme"
          value={ws.theme}
          onChange={(e) => ws.setTheme(e.target.value as ThemeMode)}
        >
          <option value="dark">Dark</option>
          <option value="light">Light</option>
          <option value="high-contrast">High Contrast</option>
        </select>

        <button type="button" onClick={() => ws.setPaletteOpen(true)}>
          ⌘K Palette
        </button>

        <button type="button" className="btn-warn" disabled={!ws.envReady} onClick={() => void handleLockClick()}>
          {ws.riskState?.isLocked ? "Unlock" : "Lock"}
        </button>

        {ws.riskState?.isHalted && (
          <button
            type="button"
            className="btn-warn"
            disabled={!ws.envReady}
            onClick={() => ws.setEmergencyModal({ kind: "resume" })}
          >
            Resume
          </button>
        )}

        <button
          type="button"
          className="btn-warn"
          disabled={!ws.envReady}
          onClick={() => ws.setEmergencyModal({ kind: "flatten" })}
        >
          FLATTEN
        </button>

        <button
          type="button"
          className="btn-halt"
          disabled={!ws.envReady}
          onClick={() => void ws.triggerImmediateHalt("Operator clicked HALT button")}
        >
          HALT
        </button>
      </header>
    </>
  );
}
