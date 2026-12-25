// The service's HTTP API. Every request of the popup goes through this file.
import { host } from "nsh";

export interface Mode {
  id: string;
  name: string;
  outputDeviceName: string;
  mic: string;
}
export interface Mic {
  id: string;
  name: string;
}
export interface Modes {
  modes: Mode[];
  active: string | null;
  mics: Mic[];
  activeMic: string | null;
}
export interface Channel {
  name: string;
  volumePercent: number;
  muted: boolean;
}
export interface DictationMute {
  available: boolean;
  enabled: boolean;
  connected: boolean;
}
export interface RoutedApp {
  path: string;
  name: string;
  channel: string | null;
  playing: boolean;
  playsOn: string[];
  pinnedDevice?: string;
  startedAt?: string;
}
export interface AppRouting {
  channels: string[];
  defaultChannel: string | null;
  apps: RoutedApp[];
}
export interface Monitor {
  id: string;
  x: number;
  y: number;
  width: number;
  height: number;
  name: string;
  connector: string;
}
export interface Crop {
  x: number;
  y: number;
  width: number;
  height: number;
}
export interface Assignment {
  monitorId: string;
  file: string;
  crop: Crop;
}
export interface LibraryFile {
  file: string;
  sizeBytes: number;
}
export interface ApplyResult {
  applied: string[];
  errors: { monitorId: string; error: string }[];
}
export interface VolumeCommand {
  channel: string;
  volumePercent?: number;
  muted?: boolean;
  sequence: number;
}
export interface VolumeReply {
  type: "volume-applied" | "volume-error";
  channel: string;
  sequence: number;
  error?: string;
}

const base = String(host.params.baseUrl);

async function call<T>(method: string, path: string, body?: unknown): Promise<T> {
  const raw = body instanceof Blob;
  const response = await fetch(base + path, {
    method,
    headers: body === undefined ? {} : { "content-type": raw ? "application/octet-stream" : "application/json" },
    body: body === undefined ? undefined : raw ? body : JSON.stringify(body),
  });
  const payload = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(payload.error ?? `Request failed (${response.status})`);
  return payload;
}

const segment = encodeURIComponent;

export const api = {
  health: () => call<{ ok: boolean }>("GET", "/health"),

  modes: () => call<Modes>("GET", "/audio/modes"),
  setMode: (id: string) => call("POST", `/audio/modes/${segment(id)}`),
  setMic: (id: string) => call("POST", `/audio/mics/${segment(id)}`),
  volumes: () => call<{ channels: Channel[] }>("GET", "/audio/volumes"),
  volumeSocket: () => new WebSocket(`${base.replace(/^http/, "ws")}/audio/volumes/ws`),
  dictationMute: () => call<DictationMute>("GET", "/dictation-mute"),
  setDictationMute: (enabled: boolean) => call<DictationMute>("POST", "/dictation-mute", { enabled }),

  apps: () => call<AppRouting>("GET", "/audio/apps"),
  setAppChannel: (path: string, channel: string) => call("POST", "/audio/apps/channel", { path, channel }),
  appIconUrl: (path: string) => `${base}/audio/apps/icon?path=${segment(path)}`,

  monitors: () => call<{ monitors: Monitor[]; hidden?: string[] }>("GET", "/api/wallpaper/monitors"),
  setHidden: (monitorIds: string[]) => call<{ hidden: string[] }>("PUT", "/api/wallpaper/hidden", { monitorIds }),
  library: () => call<{ files: LibraryFile[] }>("GET", "/api/wallpaper/library"),
  imageUrl: (file: string) => `${base}/api/wallpaper/library/${segment(file)}`,
  addImage: (name: string, file: File) => call("POST", `/api/wallpaper/library?name=${segment(name)}`, file),
  deleteImage: (file: string) => call("DELETE", `/api/wallpaper/library/${segment(file)}`),
  current: () => call<{ assignments: Assignment[] }>("GET", "/api/wallpaper/current"),
  presets: () => call<{ presets: Record<string, Assignment[]> }>("GET", "/api/wallpaper/presets"),
  savePreset: (name: string, assignments: Assignment[]) =>
    call("PUT", `/api/wallpaper/presets/${segment(name)}`, { assignments }),
  apply: (assignments: Assignment[]) => call<ApplyResult>("POST", "/api/wallpaper/apply", { assignments }),
};
