import { wantsNativeMenu } from "@/lib/context-menu";
import { useEffect, useRef } from "react";

interface TauriEventBridge {
  readonly listen: (
    event: string,
    handler: (message: { payload: unknown }) => void,
  ) => Promise<() => void>;
}

/**
 * Subscribes to one native shell event for the lifetime of the component. A
 * browser without the bridge, or a shell that rejects the subscription, keeps
 * the surface's own state.
 */
export function useTauriEvent(event: string, handler: (payload: unknown) => void) {
  const latest = useRef(handler);
  useEffect(() => {
    latest.current = handler;
  }, [handler]);
  useEffect(() => {
    const bridge = (window as { __TAURI__?: { event?: TauriEventBridge } }).__TAURI__?.event;
    if (!bridge) return;
    let cancelled = false;
    let release: (() => void) | undefined;
    void bridge
      .listen(event, (message) => latest.current(message.payload))
      .then((unlisten) => {
        if (cancelled) unlisten();
        else release = unlisten;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      release?.();
    };
  }, [event]);
}

/** Keeps the webview's default menu for editable targets and text selections only. */
export function useContextMenuGuard() {
  useEffect(() => {
    const onContextMenu = (event: MouseEvent) => {
      if (!wantsNativeMenu(event.target)) event.preventDefault();
    };
    document.addEventListener("contextmenu", onContextMenu);
    return () => document.removeEventListener("contextmenu", onContextMenu);
  }, []);
}
