// Which app plays on which channel.
import { signal } from "nsh";
import { api, type AppRouting, type RoutedApp } from "../api";
import { attempt, say } from "./toast";

const DAY = 24 * 60 * 60 * 1000;

export const routing = signal<AppRouting>({ channels: [], defaultChannel: null, apps: [] }, {
  equals: (a, b) => JSON.stringify(a) === JSON.stringify(b),
});
/** The path of the app that the next click on a channel moves. */
export const selected = signal<string | null>(null);

export const homeChannel = () => routing().defaultChannel ?? routing().channels[0];
/** The channel an app shows on: the default one when its own is unknown. */
export const channelOf = (app: RoutedApp) =>
  app.channel && routing().channels.includes(app.channel) ? app.channel : homeChannel();

const startedMs = (app: RoutedApp) => Date.parse(app.startedAt ?? "") || 0;
export const newestFirst = (a: RoutedApp, b: RoutedApp) => startedMs(b) - startedMs(a);
export const isNew = (app: RoutedApp) => Date.now() - startedMs(app) < DAY;

const relative = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
const UNITS = [
  ["day", DAY],
  ["hour", DAY / 24],
  ["minute", 60_000],
] as const;

function started(app: RoutedApp) {
  if (!app.startedAt) return "Running";
  const ago = Date.now() - startedMs(app);
  const unit = UNITS.find(([, size]) => ago >= size);
  return unit ? `Started ${relative.format(-Math.round(ago / unit[1]), unit[0])}` : "Started just now";
}

export function describe(app: RoutedApp) {
  if (app.pinnedDevice) return `Fixed to ${app.pinnedDevice}`;
  const elsewhere = app.playsOn.filter((target) => target !== channelOf(app));
  return elsewhere.length ? `Plays on ${elsewhere.join(", ")} (own setting)` : started(app);
}

export const loadRouting = async () => {
  const next = await api.apps();
  routing.set(next);
  if (!next.apps.some((app) => app.path === selected())) selected.set(null);
};
export const refreshApps = async () => void (await attempt(loadRouting));

export async function moveApp(path: string, channel: string) {
  selected.set(null);
  const app = routing().apps.find((candidate) => candidate.path === path);
  if (!app || channelOf(app) === channel) return;
  routing.update((current) => ({
    ...current,
    apps: current.apps.map((other) => (other === app ? { ...app, channel, pinnedDevice: undefined } : other)),
  }));
  await attempt(async () => {
    await api.setAppChannel(path, channel);
    say(`${app.name} now plays on ${channel}. If you still hear it on the old channel, restart it.`);
  });
  await refreshApps();
}
