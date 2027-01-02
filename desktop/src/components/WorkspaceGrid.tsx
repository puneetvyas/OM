import { useWorkspace } from "../state/workspaceStore";
import { LINK_GROUP_META, PANEL_TITLES, type LinkGroup, type PanelSlot, type PanelType } from "../types/workspace";
import { BlotterPanel } from "./panels/BlotterPanel";
import { ChartSlotPanel } from "./panels/ChartSlotPanel";
import { DepthPanel } from "./panels/DepthPanel";
import { HealthPanel } from "./panels/HealthPanel";
import { OrderTicketPanel } from "./panels/OrderTicketPanel";
import { WatchlistPanel } from "./panels/WatchlistPanel";

export function renderPanelContent(type: PanelType, linkGroup: LinkGroup) {
  switch (type) {
    case "watchlist":
      return <WatchlistPanel linkGroup={linkGroup} />;
    case "depth":
      return <DepthPanel linkGroup={linkGroup} />;
    case "order_ticket":
      return <OrderTicketPanel linkGroup={linkGroup} />;
    case "blotter":
      return <BlotterPanel />;
    case "chart":
      return <ChartSlotPanel linkGroup={linkGroup} />;
    case "health":
      return <HealthPanel />;
  }
}

function PanelCard({ slot }: { slot: PanelSlot }) {
  const ws = useWorkspace();
  const link = LINK_GROUP_META[slot.linkGroup];

  return (
    <section
      className="panel"
      style={{ gridColumn: `span ${slot.colSpan}`, gridRow: `span ${slot.rowSpan}` }}
      aria-label={PANEL_TITLES[slot.type]}
    >
      <div className="panel-head">
        <select
          aria-label={`Panel type for ${slot.id}`}
          value={slot.type}
          onChange={(e) => ws.updatePanelType(slot.id, e.target.value as PanelType)}
          style={{ fontWeight: 600, fontSize: 11, padding: "1px 4px" }}
        >
          {(Object.keys(PANEL_TITLES) as PanelType[]).map((t) => (
            <option key={t} value={t}>{PANEL_TITLES[t]}</option>
          ))}
        </select>
        <div className="top-spacer" />
        <select
          aria-label={`Link group for ${slot.id}`}
          value={slot.linkGroup}
          onChange={(e) => ws.updatePanelLink(slot.id, e.target.value as LinkGroup)}
          className="link-pill"
          style={{ color: link.color }}
        >
          {(Object.keys(LINK_GROUP_META) as LinkGroup[]).map((g) => (
            <option key={g} value={g}>
              {LINK_GROUP_META[g].symbol} {LINK_GROUP_META[g].label}
            </option>
          ))}
        </select>
        <button
          type="button"
          className="btn-xs btn-ghost"
          title="Pop out to separate window"
          aria-label={`Pop out ${PANEL_TITLES[slot.type]}`}
          onClick={() => ws.detachPanel(slot)}
        >
          ⧉
        </button>
      </div>
      <div className="panel-body">{renderPanelContent(slot.type, slot.linkGroup)}</div>
    </section>
  );
}

export function WorkspaceGrid() {
  const ws = useWorkspace();
  const detachedSlots = ws.activeLayout.panels.filter((s) => Boolean(s.detached));
  const dockedSlots = ws.activeLayout.panels.filter((s) => !s.detached);
  return (
    <>
      {detachedSlots.length > 0 && (
        <div className="row" style={{ padding: "4px 8px", borderBottom: "1px solid var(--border)", fontSize: 11 }}>
          <span className="muted">Detached:</span>
          {detachedSlots.map((slot) => (
            <button
              key={slot.id}
              type="button"
              className="btn-xs"
              onClick={() => ws.reattachPanel(slot.id)}
            >
              Re-attach {PANEL_TITLES[slot.type]}
            </button>
          ))}
        </div>
      )}
      <main className="workspace-grid">
        {dockedSlots.map((slot) => (
          <PanelCard key={slot.id} slot={slot} />
        ))}
      </main>
    </>
  );
}
