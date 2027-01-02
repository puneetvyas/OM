/** Exact-string decimal & IST display helpers (`WSP-6`: never colour alone for P&L). */

const DECIMAL_RE = /^-?\d+(?:\.\d+)?$/;

export function isValidDecimalString(value: string): boolean {
  return DECIMAL_RE.test(value.trim());
}

export function isPositiveDecimalString(value: string): boolean {
  const trimmed = value.trim();
  if (!DECIMAL_RE.test(trimmed) || trimmed.startsWith("-")) return false;
  return /[1-9]/.test(trimmed);
}

function addIndianCommas(intPart: string): string {
  if (intPart.length <= 3) return intPart;
  const lastThree = intPart.slice(-3);
  const rest = intPart.slice(0, -3).replace(/\B(?=(\d{2})+(?!\d))/g, ",");
  return `${rest},${lastThree}`;
}

function formatRupees(raw: string | number | null | undefined, decimals: (frac: string) => string): string {
  if (raw === null || raw === undefined || raw === "") return "—";
  const text = String(raw).trim();
  if (!DECIMAL_RE.test(text)) return text;
  const negative = text.startsWith("-");
  const abs = negative ? text.slice(1) : text;
  const [intRaw, fracRaw = ""] = abs.split(".");
  return `${negative ? "−" : ""}₹${addIndianCommas(intRaw)}.${decimals(fracRaw)}`;
}

/** An amount in rupees and paise. Anything finer is cut off, so use `formatPrice` for a price. */
export function formatMoney(raw: string | number | null | undefined): string {
  return formatRupees(raw, (frac) => (frac + "00").slice(0, 2));
}

/** A price with every significant digit. Some contracts move in steps of ₹0.0025. */
export function formatPrice(raw: string | number | null | undefined): string {
  return formatRupees(raw, (frac) => frac.replace(/0+$/, "").padEnd(2, "0"));
}

export function formatSignedPnl(raw: string | number | null | undefined): {
  text: string;
  tone: "pos" | "neg" | "flat";
} {
  if (raw === null || raw === undefined || raw === "") {
    return { text: "—", tone: "flat" };
  }
  const text = String(raw).trim();
  if (!DECIMAL_RE.test(text)) return { text, tone: "flat" };
  const negative = text.startsWith("-");
  const nonZero = /[1-9]/.test(text);
  const abs = negative ? text.slice(1) : text;
  const [intRaw, fracRaw = ""] = abs.split(".");
  const frac = (fracRaw + "00").slice(0, 2);
  const formatted = `₹${addIndianCommas(intRaw)}.${frac}`;
  if (!nonZero) return { text: formatted, tone: "flat" };
  if (negative) return { text: `−${formatted} ▼`, tone: "neg" };
  return { text: `+${formatted} ▲`, tone: "pos" };
}

export function formatPercent(raw: string | number | null | undefined): {
  text: string;
  tone: "pos" | "neg" | "flat";
} {
  if (raw === null || raw === undefined || raw === "") return { text: "—", tone: "flat" };
  const text = String(raw).trim();
  if (!DECIMAL_RE.test(text)) return { text, tone: "flat" };
  const negative = text.startsWith("-");
  const nonZero = /[1-9]/.test(text);
  const abs = negative ? text.slice(1) : text;
  const [intRaw, fracRaw = ""] = abs.split(".");
  const frac = (fracRaw + "00").slice(0, 2);
  if (!nonZero) return { text: `${intRaw}.${frac}%`, tone: "flat" };
  if (negative) return { text: `−${intRaw}.${frac}% ▼`, tone: "neg" };
  return { text: `+${intRaw}.${frac}% ▲`, tone: "pos" };
}

export function formatIst(isoUtc: string | null | undefined): string {
  if (!isoUtc) return "—";
  const dt = new Date(isoUtc);
  if (Number.isNaN(dt.getTime())) return isoUtc;
  return new Intl.DateTimeFormat("en-IN", {
    timeZone: "Asia/Kolkata",
    year: "numeric",
    month: "short",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  }).format(dt) + " IST";
}

/** Day and minute only, for a column headed as IST. */
export function formatIstShort(isoUtc: string): string {
  const dt = new Date(isoUtc);
  if (Number.isNaN(dt.getTime())) return isoUtc;
  return new Intl.DateTimeFormat("en-IN", {
    timeZone: "Asia/Kolkata",
    month: "short",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  }).format(dt);
}

export function validProductsForExchange(exchange: string): Array<"CNC" | "MIS" | "NRML"> {
  if (exchange === "NSE" || exchange === "BSE") {
    return ["CNC", "MIS"];
  }
  return ["NRML", "MIS"];
}

/** Keeps six decimal places. Enough for display; use `isMultipleOf` for tick checks. */
function toMicros(decimal: string): bigint {
  const neg = decimal.startsWith("-");
  const abs = neg ? decimal.slice(1) : decimal;
  const [i, f = ""] = abs.split(".");
  const scaled = BigInt(i) * 1_000_000n + BigInt((f + "000000").slice(0, 6));
  return neg ? -scaled : scaled;
}

/** Exact at any precision. */
export function isMultipleOf(value: string, step: string): boolean {
  if (!DECIMAL_RE.test(value) || !DECIMAL_RE.test(step)) return false;
  const places = (s: string) => s.split(".")[1]?.length ?? 0;
  const scale = Math.max(places(value), places(step));
  const scaled = (s: string) => BigInt(s.replace(".", "") + "0".repeat(scale - places(s)));
  return scaled(step) !== 0n && scaled(value) % scaled(step) === 0n;
}

export function decimalChange(last: string, close: string | null | undefined): string | null {
  if (!close || !DECIMAL_RE.test(last) || !DECIMAL_RE.test(close)) return null;
  const diff = toMicros(last) - toMicros(close);
  const neg = diff < 0n;
  const abs = neg ? -diff : diff;
  const intPart = abs / 1_000_000n;
  const fracPart = String(abs % 1_000_000n).padStart(6, "0").slice(0, 2);
  return `${neg ? "-" : ""}${intPart}.${fracPart}`;
}
