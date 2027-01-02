import { listen, type Event } from "@tauri-apps/api/event";

/**
 * Subscribes to one Tauri event.
 * The returned function removes the listener even when cleanup runs before `listen` resolves.
 * A listener that arrives after cleanup is removed immediately and never stays live.
 */
export function subscribeUntilCleanup<T>(
  eventName: string,
  handler: (event: Event<T>) => void,
  onSubscribed?: () => void,
): () => void {
  let unlisten: (() => void) | undefined;
  let stopped = false;
  void listen<T>(eventName, handler).then((fn) => {
    if (stopped) {
      fn();
      return;
    }
    unlisten = fn;
    onSubscribed?.();
  });
  return () => {
    stopped = true;
    const fn = unlisten;
    unlisten = undefined;
    fn?.();
  };
}
