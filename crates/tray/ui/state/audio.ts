// Output mode, microphone, channel volumes and the dictation mute.
import { signal } from "nsh";
import { api, type Channel, type DictationMute, type Mic, type Mode, type VolumeCommand, type VolumeReply } from "../api";
import { attempt, say } from "./toast";

const MODE_ORDER = ["desk-speakers", "beyond", "headset", "steam-link", "iems", "tws"];
const rank = (mode: Mode) => (MODE_ORDER.indexOf(mode.id) + MODE_ORDER.length + 1) % (MODE_ORDER.length + 1);

export const modes = signal<Mode[]>([]);
export const activeMode = signal<string | null>(null);
export const mics = signal<Mic[]>([]);
export const activeMic = signal<string | null>(null);
/** The mode or microphone being switched to. */
export const switching = signal<string | null>(null);
export const channels = signal<Channel[]>([]);
export const dictation = signal<DictationMute | null>(null);
export const dictationBusy = signal(false);

export const activeModeName = () => modes().find((mode) => mode.id === activeMode())?.name;

export async function refreshModes() {
  const status = await api.modes();
  if (switching()) return;
  modes.set([...(status.modes ?? [])].sort((a, b) => rank(a) - rank(b)));
  activeMode.set(status.active ?? null);
  mics.set(status.mics ?? []);
  activeMic.set(status.activeMic ?? null);
}

export const refreshAudio = async () => {
  await attempt(async () => {
    const [, volumes, mute] = await Promise.all([
      refreshModes(),
      api.volumes(),
      api.dictationMute().catch(() => null),
    ]);
    dictation.set(mute);
    // A refresh must not pull a slider from under the pointer.
    if (!dragging && pending.size === 0) channels.set(volumes.channels ?? []);
  });
};

export async function switchMode(mode: Mode) {
  switching.set(mode.id);
  say(`Switching to ${mode.name}…`);
  await attempt(async () => {
    await api.setMode(mode.id);
    activeMode.set(mode.id);
    activeMic.set(mode.mic);
    say(`Audio output set to ${mode.name}.`);
  });
  switching.set(null);
  await refreshAudio();
}

export async function switchMic(mic: Mic) {
  switching.set(mic.id);
  say(`Switching mic to ${mic.name}…`);
  await attempt(async () => {
    await api.setMic(mic.id);
    activeMic.set(mic.id);
    say(`Mic set to ${mic.name}.`);
  });
  switching.set(null);
  await refreshAudio();
}

export async function toggleDictationMute() {
  const enabled = !dictation()?.enabled;
  dictationBusy.set(true);
  await attempt(async () => {
    dictation.set(await api.setDictationMute(enabled));
    say(enabled ? "Discord mutes while you dictate." : "Dictation mute off.");
  });
  dictationBusy.set(false);
}

let dragging = false;
export const setDragging = (value: boolean) => void (dragging = value);

let socket: WebSocket | undefined;
let reconnect: number | undefined;
let sequence = 0;
/** The last command of each channel the service has not answered yet. */
const pending = new Map<string, VolumeCommand>();

function connect() {
  if (socket) return;
  const opening = api.volumeSocket();
  socket = opening;
  opening.onopen = () => {
    for (const command of pending.values()) opening.send(JSON.stringify(command));
  };
  opening.onmessage = (event) => {
    const reply: VolumeReply = JSON.parse(String(event.data));
    if (pending.get(reply.channel)?.sequence !== reply.sequence) return;
    pending.delete(reply.channel);
    if (reply.type === "volume-error") say(reply.error ?? "Could not set the volume.", true);
  };
  opening.onclose = () => {
    socket = undefined;
    clearTimeout(reconnect);
    if (pending.size > 0) reconnect = setTimeout(connect, 250);
  };
}

const show = (name: string, level: Partial<Channel>) =>
  channels.update((list) => list.map((channel) => (channel.name === name ? { ...channel, ...level } : channel)));

function send(name: string, level: { volumePercent?: number; muted: boolean }) {
  const command = { ...pending.get(name), ...level, channel: name, sequence: ++sequence };
  pending.set(name, command);
  connect();
  if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(command));
}

const frames = new Map<string, number>();

/** Sets the volume and unmutes the channel. */
export function setVolume(name: string, percent: number) {
  const volumePercent = Math.max(0, Math.min(100, Math.round(percent)));
  show(name, { volumePercent, muted: volumePercent === 0 });
  if (frames.has(name)) return;
  frames.set(
    name,
    requestAnimationFrame(() => {
      frames.delete(name);
      const latest = channels().find((channel) => channel.name === name);
      if (latest) send(name, { volumePercent: latest.volumePercent, muted: false });
    }),
  );
}

export function toggleMute({ name, muted, volumePercent }: Channel) {
  // The service counts 0% as muted, so only a higher volume unmutes it.
  if (muted && volumePercent === 0) return setVolume(name, 5);
  show(name, { muted: !muted });
  send(name, { muted: !muted });
}
