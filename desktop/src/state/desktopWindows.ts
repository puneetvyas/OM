import { invoke } from "@tauri-apps/api/core";
import { isTauriRuntime } from "../services/ipcClient";

/**
 * Cross-window owner proof.
 * Production holds an OS file lock so another desktop process can see the owner.
 * Tests supply their own registry; the default one is synchronous and same-realm.
 */
export interface WindowRegistry {
  register(windowId: string): Promise<void>;
  /** May be async so a later register cannot start before the native lock is released. */
  unregister(windowId: string): void | Promise<void>;
  /** True when some process still holds this owner's lock. Throw if that cannot be known. */
  alive(windowId: string): Promise<boolean>;
}

const localIds = new Set<string>();

const localRegistry: WindowRegistry = {
  async register(windowId: string) {
    localIds.add(windowId);
  },
  unregister(windowId: string) {
    localIds.delete(windowId);
  },
  async alive(windowId: string) {
    return localIds.has(windowId);
  },
};

const nativeRegistry: WindowRegistry = {
  async register(windowId: string) {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await invoke("register_desktop_window", { windowId, label: getCurrentWindow().label });
  },
  async unregister(windowId: string) {
    try {
      await invoke("unregister_desktop_window", { windowId });
    } catch {
      // Process exit still drops the OS lock. A later register of this id is idempotent in-process.
    }
  },
  async alive(windowId: string) {
    // A thrown probe is not proof the owner exited. Keep the reservation.
    return await invoke<boolean>("desktop_window_alive", { windowId });
  },
};

let registryOverride: WindowRegistry | null = null;
const registrations = new Map<string, Promise<void>>();
const generation = new Map<string, number>();
const tails = new Map<string, Promise<void>>();

export function setWindowRegistryForTests(next: WindowRegistry | null): void {
  registryOverride = next;
  localIds.clear();
  generation.clear();
  tails.clear();
  registrations.clear();
}

function registry(): WindowRegistry {
  if (isTauriRuntime()) return nativeRegistry;
  return registryOverride ?? localRegistry;
}

function enqueue(windowId: string, op: () => Promise<void>): Promise<void> {
  const prev = tails.get(windowId) ?? Promise.resolve();
  const next = prev.then(op, op);
  tails.set(
    windowId,
    next.then(
      () => {},
      () => {},
    ),
  );
  return next;
}

export function registerLiveWindow(windowId: string): Promise<void> {
  const gen = (generation.get(windowId) ?? 0) + 1;
  generation.set(windowId, gen);
  const pending = enqueue(windowId, async () => {
    if (generation.get(windowId) !== gen) {
      throw new Error("window registration was superseded");
    }
    await registry().register(windowId);
    if (generation.get(windowId) !== gen) {
      await registry().unregister(windowId);
      throw new Error("window registration was superseded");
    }
  });
  // Callers await this promise. Attach a catch so a rejection is not unhandled before they do.
  pending.catch(() => {});
  registrations.set(windowId, pending);
  return pending;
}

export function unregisterLiveWindow(windowId: string): void {
  const gen = (generation.get(windowId) ?? 0) + 1;
  generation.set(windowId, gen);
  registrations.delete(windowId);
  void enqueue(windowId, async () => {
    if (generation.get(windowId) !== gen) return;
    await registry().unregister(windowId);
  });
}

export function windowRegistration(windowId: string): Promise<void> {
  return (
    registrations.get(windowId) ?? Promise.reject(new Error("window registration has not started"))
  );
}

export async function ownerWindowIsAlive(ownerId: string | undefined): Promise<boolean> {
  if (!ownerId) return false;
  try {
    return await registry().alive(ownerId);
  } catch {
    return true;
  }
}
