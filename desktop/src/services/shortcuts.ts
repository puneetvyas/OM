import type { ShortcutAction, ShortcutMap } from "../types/workspace";

export const ORDER_SAFETY_ACTIONS: ReadonlySet<ShortcutAction> = new Set([
  "halt",
  "buy",
  "sell",
  "flatten",
  "cancel_all",
  "lock",
]);

const MODIFIERS = new Set(["CmdOrCtrl", "Alt", "Shift"]);

export function normalizeAccelerator(raw: string): string {
  const parts = raw
    .trim()
    .split("+")
    .map((p) => p.trim())
    .filter(Boolean);
  if (parts.length === 0) return "";
  const mods = new Set<string>();
  let key = "";
  for (const part of parts) {
    const low = part.toLowerCase();
    if (low === "cmdorctrl" || low === "cmd" || low === "meta" || low === "ctrl" || low === "control" || low === "super") {
      mods.add("CmdOrCtrl");
    } else if (low === "shift") {
      mods.add("Shift");
    } else if (low === "alt" || low === "option") {
      mods.add("Alt");
    } else {
      key = part.toUpperCase();
    }
  }
  const ordered = ["CmdOrCtrl", "Alt", "Shift"].filter((m) => mods.has(m));
  if (key) ordered.push(key);
  return ordered.join("+");
}

export function eventToAccelerator(event: KeyboardEvent): string {
  const mods: string[] = [];
  if (event.metaKey || event.ctrlKey) mods.push("CmdOrCtrl");
  if (event.altKey) mods.push("Alt");
  if (event.shiftKey) mods.push("Shift");
  const key = event.key;
  if (["Control", "Meta", "Shift", "Alt"].includes(key)) return "";
  mods.push(key.length === 1 ? key.toUpperCase() : key);
  return mods.join("+");
}

export interface ShortcutConflict {
  action: ShortcutAction;
  conflictingAction: ShortcutAction;
  accelerator: string;
  blocksOrderAction: boolean;
}

export function findShortcutConflicts(
  current: ShortcutMap,
  action: ShortcutAction,
  candidate: string,
): ShortcutConflict[] {
  const norm = normalizeAccelerator(candidate);
  if (!norm) return [];
  const conflicts: ShortcutConflict[] = [];
  for (const [other, bound] of Object.entries(current) as Array<[ShortcutAction, string]>) {
    if (other === action) continue;
    if (normalizeAccelerator(bound) === norm) {
      conflicts.push({
        action,
        conflictingAction: other,
        accelerator: norm,
        blocksOrderAction: ORDER_SAFETY_ACTIONS.has(action) || ORDER_SAFETY_ACTIONS.has(other),
      });
    }
  }
  return conflicts;
}

/**
 * Validates a shortcut update before commit (`WSP-5`, `C1-9`).
 * Requires a modifier + non-modifier key (prevents modifier-only or bare-key safety bindings)
 * and blocks any conflict touching an order/safety action.
 */
export function validateShortcutUpdate(
  current: ShortcutMap,
  action: ShortcutAction,
  candidate: string,
): { ok: true; value: string } | { ok: false; reason: string } {
  const norm = normalizeAccelerator(candidate);
  if (!norm) return { ok: false, reason: "Shortcut cannot be empty" };
  const parts = norm.split("+");
  const hasModifier = parts.some((p) => MODIFIERS.has(p));
  const hasMainKey = parts.some((p) => !MODIFIERS.has(p));
  if (!hasMainKey) {
    return { ok: false, reason: "Shortcut must include a non-modifier key (e.g. H, K, F)" };
  }
  if (!hasModifier) {
    return { ok: false, reason: "Shortcut must include at least one modifier (CmdOrCtrl, Alt, or Shift)" };
  }
  const conflicts = findShortcutConflicts(current, action, norm);
  const blocked = conflicts.find((c) => c.blocksOrderAction);
  if (blocked) {
    return {
      ok: false,
      reason: `Blocked (${norm}): conflicts with order/safety action '${blocked.conflictingAction}'`,
    };
  }
  if (conflicts.length > 0) {
    return {
      ok: false,
      reason: `Conflicts with '${conflicts[0].conflictingAction}' (${norm})`,
    };
  }
  return { ok: true, value: norm };
}
