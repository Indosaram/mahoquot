import { createContext, useContext, useSyncExternalStore } from "react";
import type { TelemetrySample } from "./telemetry";

/** What every successful gateway round replaces even when the gateway reports
 * nothing new. Held outside React state so an idle poll does not re-render the
 * whole console. */
export interface PollLive {
  readonly fetchedAt: number | null;
  readonly telemetry: readonly TelemetrySample[];
}

export interface PollLiveStore {
  readonly getSnapshot: () => PollLive;
  readonly subscribe: (listener: () => void) => () => void;
  readonly publish: (next: PollLive) => void;
}

export const EMPTY_POLL_LIVE: PollLive = { fetchedAt: null, telemetry: [] };

export const createPollLiveStore = (initial: PollLive = EMPTY_POLL_LIVE): PollLiveStore => {
  let current = initial;
  const listeners = new Set<() => void>();
  return {
    getSnapshot: () => current,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    publish: (next) => {
      current = next;
      for (const listener of listeners) listener();
    },
  };
};

export const PollLiveContext = createContext<PollLiveStore>(createPollLiveStore());

/**
 * Re-evaluates `read` after every successful round and re-renders the caller
 * only when the result changes. Anything derived from the current time (a
 * countdown, a lapsed deadline) needs this: the poll no longer re-renders the
 * console when the payload is unchanged. `read` must return a primitive.
 */
export const usePollValue = <T extends string | number | null>(
  store: PollLiveStore,
  read: () => T,
): T => useSyncExternalStore(store.subscribe, read);

/** `usePollValue` against the console's own poll, for components below `App`. */
export const usePollText = (read: () => string): string =>
  usePollValue(useContext(PollLiveContext), read);
