import { describe, expect, it } from "vitest";
import { parsePaletteCommand } from "../services/commandParser";

describe("commandParser (WSP-4)", () => {
  it("parses BUY/SELL LIMIT, MARKET, SL and SL-M orders with exact decimal strings", () => {
    const lim = parsePaletteCommand("BUY INFY 10 LIMIT 1500.25");
    expect(lim).toEqual({
      kind: "order_prefill",
      exchange: "NSE",
      tradingsymbol: "INFY",
      side: "Buy",
      quantity: "10",
      orderType: "Limit",
      price: "1500.25",
      triggerPrice: "",
      product: "CNC",
      validity: "Day",
    });

    const opt = parsePaletteCommand("SELL NFO:NIFTY27JAN25000CE 65 MARKET NRML IOC");
    expect(opt).toEqual({
      kind: "order_prefill",
      exchange: "NFO",
      tradingsymbol: "NIFTY27JAN25000CE",
      side: "Sell",
      quantity: "65",
      orderType: "Market",
      price: "",
      triggerPrice: "",
      product: "NRML",
      validity: "Ioc",
    });

    const ttl = parsePaletteCommand("BUY NSE:INFY 5 LIMIT 1500.00 TTL 15");
    expect(ttl).toMatchObject({
      kind: "order_prefill",
      validity: { TtlMinutes: 15 },
    });

    const sl = parsePaletteCommand("BUY NSE:TCS 5 SL 3900.50 3895.00 MIS");
    expect(sl).toMatchObject({
      kind: "order_prefill",
      orderType: "StopLossLimit",
      price: "3900.50",
      triggerPrice: "3895.00",
      product: "MIS",
    });
  });

  it("rejects zero/negative quantity, invalid exchange prefix, invalid TTL, and non-decimal prices", () => {
    expect(parsePaletteCommand("BUY INFY 0 LIMIT 100")?.kind).toBe("error");
    expect(parsePaletteCommand("BUY INFY 10 LIMIT 1e3")?.kind).toBe("error");
    expect(parsePaletteCommand("BUY NFO:NIFTY 65 MARKET CNC")?.kind).toBe("error");
    expect(parsePaletteCommand("BUY NSE:INFY 10 LIMIT -5")?.kind).toBe("error");
    // Explicit invalid exchange must NOT silently fall back to NSE (`X1-15`).
    expect(parsePaletteCommand("BUY NSEE:INFY 10 LIMIT 1500")?.kind).toBe("error");
    expect(parsePaletteCommand("BUY :INFY 10 LIMIT 1500")?.kind).toBe("error");
    expect(parsePaletteCommand("BUY NSE:INFY 10 LIMIT 1500 TTL 0")?.kind).toBe("error");
    expect(parsePaletteCommand("BUY NSE:INFY 10 LIMIT 1500 TTL 2000")?.kind).toBe("error");
  });

  it("parses workspace and safety actions", () => {
    expect(parsePaletteCommand("HALT")).toEqual({ kind: "halt" });
    expect(parsePaletteCommand("FLATTEN")).toEqual({ kind: "flatten" });
    expect(parsePaletteCommand("LOCK")).toEqual({ kind: "lock" });
    expect(parsePaletteCommand("THEME high-contrast")).toEqual({ kind: "theme", theme: "high-contrast" });
    expect(parsePaletteCommand("LAYOUT Options")).toEqual({ kind: "layout", name: "Options" });
    expect(parsePaletteCommand("QUOTE NSE:TCS")).toEqual({ kind: "quote", exchange: "NSE", tradingsymbol: "TCS" });
  });
});
