import { cleanup, computed, effect, lifecycle, untracked } from "nsh";

const visible = computed(() => lifecycle() !== "background");

/** Runs `refresh` now and `interval` ms after each run, while the calling
 * component is mounted and the popup is shown. */
export function poll(refresh: () => Promise<void>, interval: number) {
  effect(() => {
    if (!visible()) return;
    let timer: number | undefined;
    let stopped = false;
    const run = async () => {
      await refresh();
      if (!stopped) timer = setTimeout(run, interval);
    };
    untracked(() => void run());
    cleanup(() => {
      stopped = true;
      clearTimeout(timer);
    });
  });
}

/** Runs `action` each time the popup is shown. */
export function onShown(action: () => void) {
  effect(() => {
    if (visible()) untracked(action);
  });
}
