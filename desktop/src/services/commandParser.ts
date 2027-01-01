import type { Exchange, OrderType, Product, Side, Validity } from "../types/ipc";
import type { ThemeMode } from "../types/workspace";
import { isPositiveDecimalString, validProductsForExchange } from "./format";

export type ParsedPaletteCommand =
  | {
      kind: "order_prefill";
      exchange: Exchange;
      tradingsymbol: string;
      side: Side;
      quantity: string;
      orderType: OrderType;
      price: string;
      triggerPrice: string;
      product: Product;
      validity: Validity;
    }
  | { kind: "halt" }
  | { kind: "flatten" }
  | { kind: "lock" }
  | { kind: "unlock" }
  | { kind: "reconcile" }
  | { kind: "layout"; name: string }
  | { kind: "theme"; theme: ThemeMode }
  | { kind: "quote"; exchange: Exchange; tradingsymbol: string }
  | { kind: "error"; message: string };

const EXCHANGES: readonly Exchange[] = ["NSE", "BSE", "NFO", "BFO", "CDS", "MCX"];

/**
 * Defaults to `NSE` ONLY when no exchange prefix is supplied (`X1-15`).
 * Rejects unknown explicit prefixes such as `NSEE:INFY` or empty symbol parts.
 */
function parseSymbolToken(raw: string): { exchange: Exchange; tradingsymbol: string } | { error: string } {
  const up = raw.toUpperCase();
  if (up.includes(":")) {
    const parts = up.split(":");
    if (parts.length !== 2 || !parts[0] || !parts[1]) {
      return { error: `Malformed qualified symbol '${raw}' (expected EXCHANGE:SYMBOL)` };
    }
    const [ex, sym] = parts;
    if (!EXCHANGES.includes(ex as Exchange)) {
      return { error: `Unknown exchange '${ex}' (allowed: ${EXCHANGES.join(", ")})` };
    }
    if (!/^[A-Z0-9._&-]+$/.test(sym)) {
      return { error: `Invalid symbol '${sym}'` };
    }
    return { exchange: ex as Exchange, tradingsymbol: sym };
  }
  if (!/^[A-Z0-9._&-]+$/.test(up)) {
    return { error: `Invalid symbol '${raw}'` };
  }
  return { exchange: "NSE", tradingsymbol: up };
}

/**
 * Parses command-palette orders & actions (`WSP-4`), e.g.:
 *   `BUY INFY 10 LIMIT 1500`
 *   `SELL NFO:NIFTY27JAN25000CE 65 MARKET NRML IOC`
 *   `BUY NSE:TCS 5 LIMIT 3900 TTL 15`
 */
export function parsePaletteCommand(input: string): ParsedPaletteCommand | null {
  const trimmed = input.trim();
  if (!trimmed) return null;
  const tokens = trimmed.split(/\s+/);
  const verb = tokens[0].toUpperCase();

  if (verb === "HALT") return { kind: "halt" };
  if (verb === "FLATTEN") return { kind: "flatten" };
  if (verb === "LOCK") return { kind: "lock" };
  if (verb === "UNLOCK") return { kind: "unlock" };
  if (verb === "RECONCILE") return { kind: "reconcile" };

  if (verb === "LAYOUT") {
    const name = tokens.slice(1).join(" ").trim();
    return name ? { kind: "layout", name } : { kind: "error", message: "Specify a layout name" };
  }

  if (verb === "THEME") {
    const t = (tokens[1] || "").toLowerCase();
    if (t === "dark" || t === "light" || t === "high-contrast") {
      return { kind: "theme", theme: t };
    }
    return { kind: "error", message: "Theme must be dark, light, or high-contrast" };
  }

  if (verb === "QUOTE") {
    if (!tokens[1]) return { kind: "error", message: "Specify [EXCHANGE:]SYMBOL" };
    const parsedSym = parseSymbolToken(tokens[1]);
    if ("error" in parsedSym) return { kind: "error", message: parsedSym.error };
    return { kind: "quote", exchange: parsedSym.exchange, tradingsymbol: parsedSym.tradingsymbol };
  }

  if (verb === "BUY" || verb === "SELL") {
    if (tokens.length < 3) {
      return {
        kind: "error",
        message: `Usage: ${verb} [EXCHANGE:]SYMBOL QTY [LIMIT PRICE | MARKET | SL PRICE TRIGGER | SL-M TRIGGER] [DAY | IOC | TTL MIN]`,
      };
    }
    const parsedSym = parseSymbolToken(tokens[1]);
    if ("error" in parsedSym) return { kind: "error", message: parsedSym.error };
    const { exchange, tradingsymbol } = parsedSym;

    const qtyRaw = tokens[2];
    if (!/^[1-9]\d*$/.test(qtyRaw)) {
      return { kind: "error", message: `Quantity must be a positive integer (got '${qtyRaw}')` };
    }

    const allowedProducts = validProductsForExchange(exchange);
    let orderType: OrderType = "Market";
    let price = "";
    let triggerPrice = "";
    let product: Product = allowedProducts[0];
    let validity: Validity = "Day";

    let i = 3;
    while (i < tokens.length) {
      const tok = tokens[i].toUpperCase();
      if (tok === "MARKET") {
        orderType = "Market";
        i += 1;
      } else if (tok === "LIMIT") {
        orderType = "Limit";
        const p = tokens[i + 1] ?? "";
        if (!isPositiveDecimalString(p)) {
          return { kind: "error", message: `LIMIT requires a positive decimal price (got '${p}')` };
        }
        price = p;
        i += 2;
      } else if (tok === "SL") {
        orderType = "StopLossLimit";
        const p = tokens[i + 1] ?? "";
        const trig = tokens[i + 2] ?? "";
        if (!isPositiveDecimalString(p) || !isPositiveDecimalString(trig)) {
          return { kind: "error", message: "SL requires positive decimal PRICE and TRIGGER" };
        }
        price = p;
        triggerPrice = trig;
        i += 3;
      } else if (tok === "SL-M" || tok === "SLM") {
        orderType = "StopLossMarket";
        const trig = tokens[i + 1] ?? "";
        if (!isPositiveDecimalString(trig)) {
          return { kind: "error", message: "SL-M requires a positive decimal TRIGGER" };
        }
        triggerPrice = trig;
        i += 2;
      } else if (tok === "CNC" || tok === "MIS" || tok === "NRML") {
        if (!allowedProducts.includes(tok)) {
          return {
            kind: "error",
            message: `Product ${tok} is not valid for ${exchange} (allowed: ${allowedProducts.join(", ")})`,
          };
        }
        product = tok;
        i += 1;
      } else if (tok === "DAY") {
        validity = "Day";
        i += 1;
      } else if (tok === "IOC") {
        validity = "Ioc";
        i += 1;
      } else if (tok === "TTL") {
        const minsRaw = tokens[i + 1] ?? "";
        if (!/^[1-9]\d*$/.test(minsRaw)) {
          return { kind: "error", message: `TTL requires a positive integer minutes (1..=1440), got '${minsRaw}'` };
        }
        const mins = Number(minsRaw);
        if (mins < 1 || mins > 1440) {
          return { kind: "error", message: `TTL minutes must be between 1 and 1440 (got ${mins})` };
        }
        validity = { TtlMinutes: mins };
        i += 2;
      } else {
        return { kind: "error", message: `Unrecognized token '${tokens[i]}'` };
      }
    }

    return {
      kind: "order_prefill",
      exchange,
      tradingsymbol,
      side: verb === "BUY" ? "Buy" : "Sell",
      quantity: qtyRaw,
      orderType,
      price,
      triggerPrice,
      product,
      validity,
    };
  }

  return null;
}
