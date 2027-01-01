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

export function formatMoney(raw: string | number | null | undefined): string {
  if (raw === null || raw === undefined || raw === "") return "—";
  const text = String(raw).trim();
  if (!DECIMAL_RE.test(text)) return text;
  const negative = text.startsWith("-");
  const abs = negative ? text.slice(1) : text;
  const [intRaw, fracRaw = ""] = abs.split(".");
  const frac = (fracRaw + "00").slice(0, 2);
  return `${negative ? "−" : ""}₹${addIndianCommas(intRaw)}.${frac}`;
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

export function validProductsForExchange(exchange: string): Array<"CNC" | "MIS" | "NRML"> {
  if (exchange === "NSE" || exchange === "BSE") {
    return ["CNC", "MIS"];
  }
  return ["NRML", "MIS"];
}

export function decimalChange(last: string, close: string | null | undefined): string | null {
  if (!close || !DECIMAL_RE.test(last) || !DECIMAL_RE.test(close)) return null;
  const toMicros = (s: string): bigint => {
    const neg = s.startsWith("-");
    const abs = neg ? s.slice(1) : s;
    const [i, f = ""] = abs.split(".");
    const scaled = BigInt(i) * 1_000_000n + BigInt((f + "000000").slice(0, 6));
    return neg ? -scaled : scaled;
  };
  const diff = toMicros(last) - toMicros(close);
  const neg = diff < 0n;
  const abs = neg ? -diff : diff;
  const intPart = abs / 1_000_000n;
  const fracPart = String(abs % 1_000_000n).padStart(6, "0").slice(0, 2);
  return `${neg ? "-" : ""}${intPart}.${fracPart}`;
}
