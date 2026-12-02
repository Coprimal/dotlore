import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import { demoCall, isDemoMode, onDemoModeEnd } from "./demo";

// The only module that imports `invoke` and `listen` (`demo.test.ts` checks
// it): every command and event of the app goes through `call` and `on`, so
// demo mode (the tour) holds for all of them.

export type { UnlistenFn };

/**
 * The one way to the backend. In demo mode (the tour) it answers the tour's
 * reads from `demo.ts` and refuses every other command without `invoke`.
 */
export function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (isDemoMode()) return demoCall<T>(cmd, args);
  return args === undefined ? invoke<T>(cmd) : invoke<T>(cmd, args);
}

/**
 * Attach for good; an event that arrives in demo mode is dropped. With
 * `catchUp`, the last one dropped is delivered once demo mode ends.
 */
export function on<T>(
  event: string,
  handler: (payload: T) => void,
  { catchUp = false }: { catchUp?: boolean } = {},
): Promise<UnlistenFn> {
  let missed: { payload: T } | null = null;
  const stopCatchUp = catchUp
    ? onDemoModeEnd(() => {
        const last = missed;
        missed = null;
        if (last) handler(last.payload);
      })
    : () => {};
  return listen<T>(event, (received) => {
    if (!isDemoMode()) {
      handler(received.payload);
    } else if (catchUp) {
      missed = { payload: received.payload };
    }
  }).then(
    (stop) => () => {
      stopCatchUp();
      stop();
    },
    (err: unknown) => {
      stopCatchUp();
      throw err;
    },
  );
}
