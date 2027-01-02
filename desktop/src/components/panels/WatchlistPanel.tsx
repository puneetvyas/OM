import { useEffect, useMemo, useRef, useState } from "react";
import { decimalChange, formatPrice, formatPercent } from "../../services/format";
import { useWorkspace } from "../../state/workspaceStore";
import type { Exchange, InstrumentRow, QuoteSnapshot } from "../../types/ipc";
import type { LinkGroup } from "../../types/workspace";

const BATCH_LIMIT = 200;

/**
 * Unlimited named watchlists (`MKT-3`) + full `MKT-2` instrument search.
 * Chunks `quotes_batch` requests to `<= 200` items, drops symbols reported `missing` (never
 * keeping stale `Fresh` values!), and guards against out-of-order poll responses.
 */
export function WatchlistPanel({ linkGroup }: { linkGroup: LinkGroup }) {
  const ws = useWorkspace();
  const wl = ws.activeWatchlist;
  const [quotes, setQuotes] = useState<Record<string, QuoteSnapshot>>({});
  const [pollError, setPollError] = useState<string | null>(null);
  const [failedKeys, setFailedKeys] = useState<Set<string>>(new Set());
  /** Monotonic receipt timestamp per symbol key recorded when THAT symbol's chunk arrived. */
  const [quoteReceivedAt, setQuoteReceivedAt] = useState<Record<string, number>>({});
  const [nowMs, setNowMs] = useState<number>(() => performance.now());
  const pollSeqRef = useRef(0);
  const [newWlName, setNewWlName] = useState("");
  const [searchText, setSearchText] = useState("");
  const [searchEx, setSearchEx] = useState<Exchange | "">("");
  const [searchType, setSearchType] = useState("");
  const [searchExpiry, setSearchExpiry] = useState("");
  const [searchStrike, setSearchStrike] = useState("");
  const [results, setResults] = useState<InstrumentRow[]>([]);
  const [noteEdit, setNoteEdit] = useState("");

  // Stable key so unrelated prefs writes (e.g., dragging a window) never restart the poll.
  const watchlistKey = useMemo(
    () =>
      wl.items
        .map((i) => `${i.exchange}:${i.tradingsymbol}`)
        .sort()
        .join("|"),
    [wl.items],
  );
  const itemsRef = useRef(wl.items);
  itemsRef.current = wl.items;

  useEffect(() => {
    const id = window.setInterval(() => setNowMs(performance.now()), 1000);
    return () => window.clearInterval(id);
  }, []);

  useEffect(() => {
    // Allow at most ONE poll in flight per watchlist scope; schedule the next AFTER completion.
    // Commit each chunk immediately with its own receipt timestamp so slow later chunks never refresh earlier ones.
    let active = true;
    let timer: number | undefined;
    const seq = ++pollSeqRef.current;

    const scheduleNext = () => {
      if (!active || seq !== pollSeqRef.current) return;
      timer = window.setTimeout(() => void poll(), 2000);
    };

    const poll = async () => {
      const items = itemsRef.current;
      if (items.length === 0) {
        setQuotes({});
        setQuoteReceivedAt({});
        setPollError(null);
        setFailedKeys(new Set());
        scheduleNext();
        return;
      }
      const nextFailed = new Set<string>();
      let firstErr: string | null = null;
      for (let i = 0; i < items.length; i += BATCH_LIMIT) {
        const chunk = items.slice(i, i + BATCH_LIMIT);
        const chunkKeys = chunk.map((item) => `${item.exchange}:${item.tradingsymbol}`);
        const resp = await ws.client.call<{ quotes?: QuoteSnapshot[]; missing?: string[] }>({
          op: "quotes_batch",
          instruments: chunk.map((item) => [item.exchange, item.tradingsymbol]),
          include_depth: false,
        });
        if (!active || seq !== pollSeqRef.current) return;
        const receiptTs = performance.now();
        if (resp.ok && resp.data?.quotes) {
          const chunkQuotes: Record<string, QuoteSnapshot> = {};
          for (const q of resp.data.quotes) {
            chunkQuotes[`${q.exchange}:${q.tradingsymbol}`] = q;
          }
          // Every key in a successful chunk is authoritative — omitted/missing keys drop old values.
          setQuotes((prev) => {
            const next = { ...prev };
            for (const k of chunkKeys) {
              if (chunkQuotes[k]) next[k] = chunkQuotes[k];
              else delete next[k];
            }
            return next;
          });
          setQuoteReceivedAt((prev) => {
            const next = { ...prev };
            for (const k of chunkKeys) {
              if (chunkQuotes[k]) next[k] = receiptTs;
              else delete next[k];
            }
            return next;
          });
          setNowMs(receiptTs);
        } else {
          firstErr = firstErr ?? (resp.error?.message || "Quote poll failed");
          for (const k of chunkKeys) nextFailed.add(k);
        }
      }
      if (!active || seq !== pollSeqRef.current) return;
      setFailedKeys(nextFailed);
      setPollError(firstErr);
      scheduleNext();
    };
    void poll();
    return () => {
      active = false;
      pollSeqRef.current += 1;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [ws.client, watchlistKey]);

  const anySymbolAgedStale = wl.items.some((item) => {
    const k = `${item.exchange}:${item.tradingsymbol}`;
    const ts = quoteReceivedAt[k];
    return ts !== undefined && nowMs - ts > 10_000;
  });

  const sortedItems = useMemo(() => {
    const copy = [...wl.items];
    copy.sort((a, b) => {
      if (wl.sortBy === "group") return a.group.localeCompare(b.group) || a.tradingsymbol.localeCompare(b.tradingsymbol);
      if (wl.sortBy === "note") return a.note.localeCompare(b.note) || a.tradingsymbol.localeCompare(b.tradingsymbol);
      return a.tradingsymbol.localeCompare(b.tradingsymbol);
    });
    return copy;
  }, [wl.items, wl.sortBy]);

  const runSearch = async () => {
    const resp = await ws.client.call<{ instruments?: InstrumentRow[] }>({
      op: "instruments_search",
      query: searchText.trim(),
      exchange: searchEx || null,
      instrument_type: searchType.trim().toUpperCase() || null,
      expiry: searchExpiry.trim() || null,
      strike: searchStrike.trim() || null,
      limit: 25,
    });
    if (resp.ok && resp.data?.instruments) setResults(resp.data.instruments);
  };

  const addWatchlist = () => {
    const clean = newWlName.trim();
    if (!clean) return;
    const id = `wl-${Date.now()}`;
    ws.updateWatchlists([
      ...ws.watchlists,
      { id, name: clean, items: [], showColumns: ["ltp", "chg", "vol", "note", "fresh"], sortBy: "symbol" },
    ]);
    ws.setActiveWatchlistId(id);
    setNewWlName("");
  };

  const addInstrument = (inst: InstrumentRow) => {
    const exists = wl.items.some((i) => i.exchange === inst.exchange && i.tradingsymbol === inst.tradingsymbol);
    if (exists) return;
    ws.updateWatchlists(
      ws.watchlists.map((w) =>
        w.id === wl.id
          ? {
              ...w,
              items: [
                ...w.items,
                { exchange: inst.exchange, tradingsymbol: inst.tradingsymbol, note: noteEdit.trim(), group: inst.segment },
              ],
            }
          : w,
      ),
    );
    setNoteEdit("");
  };

  const removeItem = (exchange: Exchange, tradingsymbol: string) => {
    ws.updateWatchlists(
      ws.watchlists.map((w) =>
        w.id === wl.id
          ? { ...w, items: w.items.filter((i) => !(i.exchange === exchange && i.tradingsymbol === tradingsymbol)) }
          : w,
      ),
    );
  };

  return (
    <>
      <div className="row">
        <select
          aria-label="Active watchlist"
          value={wl.id}
          onChange={(e) => ws.setActiveWatchlistId(e.target.value)}
        >
          {ws.watchlists.map((w) => (
            <option key={w.id} value={w.id}>{w.name} ({w.items.length})</option>
          ))}
        </select>
        <input
          aria-label="New watchlist name"
          placeholder="New watchlist"
          value={newWlName}
          onChange={(e) => setNewWlName(e.target.value)}
          style={{ width: 110 }}
        />
        <button type="button" className="btn-xs" onClick={addWatchlist}>+ List</button>
        <select
          aria-label="Sort watchlist"
          value={wl.sortBy}
          onChange={(e) =>
            ws.updateWatchlists(
              ws.watchlists.map((w) =>
                w.id === wl.id ? { ...w, sortBy: e.target.value as "symbol" | "note" | "group" } : w,
              ),
            )
          }
        >
          <option value="symbol">Sort: Symbol</option>
          <option value="group">Sort: Group</option>
          <option value="note">Sort: Note</option>
        </select>
      </div>

      <div className="row">
        <input
          aria-label="Search symbol"
          placeholder="Symbol / name"
          value={searchText}
          onChange={(e) => setSearchText(e.target.value)}
          onKeyDown={(e) => e.key === "Enter" && void runSearch()}
          style={{ flex: 1, minWidth: 90 }}
        />
        <select aria-label="Search exchange" value={searchEx} onChange={(e) => setSearchEx(e.target.value as Exchange | "")}>
          <option value="">All Ex</option>
          <option value="NSE">NSE</option><option value="BSE">BSE</option>
          <option value="NFO">NFO</option><option value="BFO">BFO</option>
          <option value="CDS">CDS</option><option value="MCX">MCX</option>
        </select>
        <input aria-label="Search type" placeholder="EQ/CE/PE/FUT" value={searchType} onChange={(e) => setSearchType(e.target.value)} style={{ width: 118 }} />
        <input aria-label="Search expiry" placeholder="YYYY-MM-DD" value={searchExpiry} onChange={(e) => setSearchExpiry(e.target.value)} style={{ width: 112 }} />
        <input aria-label="Search strike" placeholder="Strike" value={searchStrike} onChange={(e) => setSearchStrike(e.target.value)} style={{ width: 64 }} />
        <button type="button" className="btn-xs btn-primary" onClick={() => void runSearch()}>Search</button>
      </div>

      {(pollError || anySymbolAgedStale) && (
        <div className="alert warn" role="alert">
          {pollError
            ? `Quote poll error (affected quotes marked Stale/Unavailable): ${pollError}`
            : "Quotes stale (no fresh update in 10s+) — daemon may be slow or unreachable."}
        </div>
      )}

      {results.length > 0 && (
        <div className="alert ok">
          <div className="row" style={{ justifyContent: "space-between", marginBottom: 4 }}>
            <span>Search results ({results.length})</span>
            <input placeholder="Note when adding" value={noteEdit} onChange={(e) => setNoteEdit(e.target.value)} style={{ width: 120 }} />
            <button type="button" className="btn-xs" onClick={() => setResults([])}>Clear</button>
          </div>
          {results.slice(0, 8).map((r) => (
            <div key={r.instrument_token} className="row" style={{ justifyContent: "space-between", padding: "2px 0" }}>
              <span className="mono">{r.exchange}:{r.tradingsymbol} <span className="muted">{r.instrument_type} {r.expiry || ""} {r.strike || ""}</span></span>
              <button type="button" className="btn-xs" onClick={() => addInstrument(r)}>Add</button>
            </div>
          ))}
        </div>
      )}

      <table className="grid-table">
        <thead>
          <tr><th>Symbol</th><th className="num">LTP</th><th className="num from-330">Chg</th><th>Status</th><th className="from-460">Note</th><th /></tr>
        </thead>
        <tbody>
          {sortedItems.map((item) => {
            const key = `${item.exchange}:${item.tradingsymbol}`;
            const q = quotes[key];
            const isFailed = failedKeys.has(key);
            const ts = quoteReceivedAt[key];
            const isAgedStale = ts !== undefined && nowMs - ts > 10_000;
            const chg = q ? decimalChange(q.last_price, q.close) : null;
            const chgFmt = formatPercent(
              chg && q?.close && Number(q.close) > 0
                ? String((Number(chg) / Number(q.close)) * 100)
                : null,
            );
            const stale =
              isFailed ||
              isAgedStale ||
              (q && q.freshness !== "Fresh" && q.freshness !== "MarketClosed");
            return (
              <tr
                key={key}
                className="clickable"
                onClick={() =>
                  ws.selectSymbol(linkGroup, {
                    exchange: item.exchange,
                    tradingsymbol: item.tradingsymbol,
                    instrumentToken: q?.instrument_token,
                  })
                }
              >
                <td className="mono">
                  <strong>{item.tradingsymbol}</strong> <span className="muted stack-below-460">{item.exchange}</span>
                  {item.note && <div className="muted below-460 note">{item.note}</div>}
                </td>
                <td className="num mono">{q ? formatPrice(q.last_price) : "—"}</td>
                <td className={`num mono from-330 tone-${chgFmt.tone}`}>{chgFmt.text}</td>
                <td>
                  {isFailed ? (
                    <span className="badge err">Unavailable</span>
                  ) : !q ? (
                    <span className="badge">No Tick</span>
                  ) : isAgedStale ? (
                    <span className="badge warn">Stale (10s+)</span>
                  ) : stale ? (
                    <span className="badge warn">{q.freshness}</span>
                  ) : (
                    <span className="badge ok">{q.freshness}</span>
                  )}
                </td>
                <td className="muted from-460">{item.note || "—"}</td>
                <td>
                  <button
                    type="button"
                    className="btn-xs btn-ghost"
                    aria-label={`Remove ${item.tradingsymbol}`}
                    onClick={(e) => {
                      e.stopPropagation();
                      removeItem(item.exchange, item.tradingsymbol);
                    }}
                  >
                    ×
                  </button>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </>
  );
}
