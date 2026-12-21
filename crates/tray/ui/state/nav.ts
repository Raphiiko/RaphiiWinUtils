import { host, signal } from "nsh";

export type View = "home" | "audio" | "apps" | "wallpapers";

export const view = signal<View>("home");
/** Counts the popup's openings: the view scrolls to its top at each. */
export const opened = signal(0);

host.on<{ view: View }>("open", (event) => {
  view.set(event.view);
  opened.update((n) => n + 1);
});
