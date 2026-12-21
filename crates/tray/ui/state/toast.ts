import { signal } from "nsh";

export const toast = signal<{ message: string; error: boolean } | null>(null);
let timer: number | undefined;

/** Shows `message` for a few seconds; an error stays until the next message. */
export function say(message: string, error = false) {
  clearTimeout(timer);
  toast.set(message ? { message, error } : null);
  if (message && !error) timer = setTimeout(() => toast.set(null), 6000);
}

/** Runs `action` and shows its failure. Resolves to whether it succeeded. */
export async function attempt(action: () => Promise<void>): Promise<boolean> {
  try {
    await action();
    return true;
  } catch (error) {
    say((error as Error).message, true);
    return false;
  }
}
