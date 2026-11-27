import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type Update = {
  changed: boolean;
  retryAfterMs: number;
  connected: boolean | null;
};

// Long-poll native IDLE; keep a pending notification until foreground work finishes.
export function useMailWatch(
  accountId: string | null,
  folder: string,
  refresh: () => Promise<boolean>,
) {
  const [connected, setConnected] = useState(false);
  const latest = useRef(refresh);
  latest.current = refresh;
  useEffect(() => {
    setConnected(false);
    if (!accountId) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let wake: (() => void) | undefined;
    const delay = (ms: number) =>
      new Promise<void>((resolve) => {
        wake = resolve;
        timer = setTimeout(resolve, ms);
      });
    async function run() {
      while (!stopped) {
        try {
          const update = await invoke<Update>("watch_mailbox", {
            accountId,
            folder,
          });
          if (stopped) return;
          if (update.connected !== null) setConnected(update.connected);
          if (update.changed) {
            while (!stopped && !(await latest.current())) await delay(1000);
          }
          if (!stopped) await delay(update.retryAfterMs);
        } catch {
          if (!stopped) setConnected(false);
          // Reconnect after loss of network, credentials or the IDLE session.
          if (!stopped) await delay(30_000);
        }
      }
    }
    void run();
    return () => {
      stopped = true;
      clearTimeout(timer);
      wake?.();
    };
  }, [accountId, folder]);
  return connected;
}
