import { describe, expect, it } from "vitest";
import { validateShortcutUpdate } from "../services/shortcuts";
import { DEFAULT_SHORTCUTS } from "../types/workspace";

describe("shortcuts conflict guard (WSP-5)", () => {
  it("blocks conflicting shortcuts on order/safety actions", () => {
    const res = validateShortcutUpdate(DEFAULT_SHORTCUTS, "buy", "CmdOrCtrl+Shift+H");
    expect(res.ok).toBe(false);
    if (!res.ok) {
      expect(res.reason).toContain("Blocked");
      expect(res.reason).toContain("halt");
    }
  });

  it("blocks colliding with command palette when assigning an order action", () => {
    const res = validateShortcutUpdate(DEFAULT_SHORTCUTS, "sell", "CmdOrCtrl+K");
    expect(res.ok).toBe(false);
  });

  it("rejects bare keys and modifier-only bindings", () => {
    expect(validateShortcutUpdate(DEFAULT_SHORTCUTS, "halt", "H").ok).toBe(false);
    expect(validateShortcutUpdate(DEFAULT_SHORTCUTS, "halt", "CmdOrCtrl+Shift").ok).toBe(false);
  });

  it("allows unique normalized shortcut updates", () => {
    const res = validateShortcutUpdate(DEFAULT_SHORTCUTS, "buy", "ctrl+alt+b");
    expect(res).toEqual({ ok: true, value: "CmdOrCtrl+Alt+B" });
  });
});
