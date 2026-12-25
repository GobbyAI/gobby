export const SOCKET_RECONNECT_MAX_MS = 30_000;
export const SOCKET_STABLE_OPEN_MS = 1_000;

/** One instance per socket owner, shared across its successive connections. */
export function createSocketBackoff(baseMs: number, jitter = 0) {
  let attempts = 0;
  let stableTimer: number | null = null;
  let reconnectTimer: number | null = null;

  function cancelReconnect() {
    if (reconnectTimer !== null) window.clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }

  function cancelStableOpen() {
    if (stableTimer !== null) window.clearTimeout(stableTimer);
    stableTimer = null;
  }

  return {
    opened(isCurrent: () => boolean, onStable?: () => void) {
      cancelReconnect();
      cancelStableOpen();
      // An accept followed by an immediate close must not reset the delay.
      const timer = window.setTimeout(() => {
        if (stableTimer !== timer) return;
        stableTimer = null;
        if (!isCurrent()) return;
        attempts = 0;
        onStable?.();
      }, SOCKET_STABLE_OPEN_MS);
      stableTimer = timer;
    },
    schedule(reconnect: () => void) {
      cancelStableOpen();
      cancelReconnect();
      const delay = Math.min(baseMs * 2 ** attempts, SOCKET_RECONNECT_MAX_MS);
      attempts += 1;
      const offset = jitter ? delay * jitter * (Math.random() * 2 - 1) : 0;
      const timer = window.setTimeout(() => {
        if (reconnectTimer !== timer) return;
        reconnectTimer = null;
        reconnect();
      }, delay + offset);
      reconnectTimer = timer;
    },
    cancelReconnect,
    reset() {
      cancelStableOpen();
      cancelReconnect();
      attempts = 0;
    },
  };
}

export type SocketBackoff = ReturnType<typeof createSocketBackoff>;
