// Monitors, the image library, presets and the wallpapers being set up.
import { Image, computed, signal } from "nsh";
import { AlertDialog } from "nsh/base";
import { api, type Assignment, type Crop, type LibraryFile, type Monitor } from "../api";
import { centeredCrop, type Size } from "../crop";
import { attempt, say } from "./toast";

export const allMonitors = signal<Monitor[]>([]);
export const hidden = signal<string[]>([]);
export const monitors = computed(() => allMonitors().filter((monitor) => !hidden().includes(monitor.id)));
export const library = signal<LibraryFile[]>([]);
export const presets = signal<Record<string, Assignment[]>>({});
export const loadedPreset = signal("");
/** Sizes in pixels of the images seen so far. */
export const sizes = signal<Record<string, Size>>({});
/** False until the first load, so "no monitors" is not claimed too early. */
export const loaded = signal(false);
export const applying = signal(false);

type Assignments = Record<string, { file: string; crop: Crop }>;
const chosen = signal<Assignments>({});
/** What each visible monitor shows. */
export const assignments = computed(
  () => Object.fromEntries(Object.entries(chosen()).filter(([id]) => !hidden().includes(id))) as Assignments,
);

const picked = signal<string | null>(null);
export const selectedMonitor = computed(
  () => monitors().find((monitor) => monitor.id === picked()) ?? monitors()[0] ?? null,
);
export const selectMonitor = (id: string) => picked.set(id);

export const aspectOf = (monitor: Monitor) => monitor.width / monitor.height;

async function loadSize(file: string): Promise<Size> {
  const known = sizes()[file];
  if (known) return known;
  const size = await Image.getSize(api.imageUrl(file)).catch(() => {
    throw new Error(`Could not read ${file}`);
  });
  sizes.update((all) => ({ ...all, [file]: size }));
  return size;
}

/** Shows `entries` on their monitors. An image that cannot be read has no preview. */
function show(entries: Assignment[]) {
  chosen.set(Object.fromEntries(entries.map(({ monitorId, file, crop }) => [monitorId, { file, crop }])));
  for (const { file } of entries) loadSize(file).catch(() => {});
}

const refreshLibrary = async () => library.set((await api.library()).files);
const refreshPresets = async () => presets.set((await api.presets()).presets);

export const refreshWallpapers = () =>
  attempt(async () => {
    const layout = await api.monitors();
    allMonitors.set(layout.monitors);
    hidden.set(layout.hidden ?? []);
    await refreshLibrary();
    await refreshPresets();
    if (loaded()) return;
    loaded.set(true);
    await restoreCurrent();
  });

/** Starts from what is on the desktop, less what no longer resolves. */
async function restoreCurrent() {
  const { assignments: current = [] } = await api.current();
  const known = current.filter(
    ({ monitorId, file }) =>
      monitors().some((monitor) => monitor.id === monitorId) && library().some((entry) => entry.file === file),
  );
  show(known);
  const skipped = current.length - known.length;
  if (skipped) say(`Loaded the wallpapers currently set. Skipped ${skipped} that no longer resolve.`);
}

export const assignedCount = () => monitors().filter((monitor) => assignments()[monitor.id]).length;

export const assignmentList = (): Assignment[] =>
  Object.entries(assignments()).map(([monitorId, assignment]) => ({ monitorId, ...assignment }));

export async function assign(file: string) {
  const monitor = selectedMonitor();
  if (!monitor) return say("Pick a monitor first.", true);
  await attempt(async () => {
    const crop = centeredCrop(await loadSize(file), aspectOf(monitor));
    chosen.update((all) => ({ ...all, [monitor.id]: { file, crop } }));
  });
}

export const setCrop = (monitorId: string, crop: Crop) =>
  chosen.update((all) => ({ ...all, [monitorId]: { ...all[monitorId], crop } }));

export const unassign = (monitorId: string) =>
  chosen.update(({ [monitorId]: _, ...rest }) => rest);

export const toggleHidden = (id: string) =>
  attempt(async () => {
    const next = hidden().includes(id) ? hidden().filter((other) => other !== id) : [...hidden(), id];
    hidden.set((await api.setHidden(next)).hidden);
  });

export async function addImages(files: { name: string; file: File | null }[]) {
  for (const { name, file } of files) {
    try {
      if (!file) throw new Error("the file is too large.");
      await api.addImage(name, file);
      say(`Added ${name}.`);
    } catch (error) {
      say(`${name}: ${(error as Error).message}`, true);
    }
  }
  await attempt(refreshLibrary);
}

export async function removeImage(file: string) {
  const { action } = await AlertDialog.show({
    title: `Delete "${file}" from the wallpaper library?`,
    actions: [
      { id: "cancel", label: "Cancel", role: "cancel" },
      { id: "delete", label: "Delete", role: "destructive" },
    ],
  });
  if (action !== "delete") return;
  await attempt(async () => {
    await api.deleteImage(file);
    chosen.update((all) => Object.fromEntries(Object.entries(all).filter(([, entry]) => entry.file !== file)));
    sizes.update(({ [file]: _, ...rest }) => rest);
    await refreshLibrary();
    say(`Deleted ${file}. Saved presets that use it will need another image.`);
  });
}

export function loadPreset(name: string) {
  const preset = presets()[name];
  loadedPreset.set(name);
  show(preset);
  const missing = preset.filter((entry) => !monitors().some((monitor) => monitor.id === entry.monitorId)).length;
  say(
    missing
      ? `Loaded "${name}". ${missing} assignment(s) target monitors that are not shown and will be skipped.`
      : `Loaded "${name}". Set wallpapers to apply it.`,
  );
}

export const savePreset = (name: string) =>
  attempt(async () => {
    await api.savePreset(name, assignmentList());
    loadedPreset.set(name);
    await refreshPresets();
    say(`Saved "${name}".`);
  });

export async function applyWallpapers() {
  const list = assignmentList();
  if (!list.length) return say("Assign a wallpaper to at least one monitor.", true);
  applying.set(true);
  say("Setting wallpapers…");
  await attempt(async () => {
    const { applied, errors } = await api.apply(list);
    if (errors.length) {
      say(`Set ${applied.length} monitor(s). Failed: ${errors.map((entry) => entry.error).join("; ")}`, true);
    } else {
      say(`Wallpapers set on ${applied.length} monitor(s).`);
    }
  });
  applying.set(false);
}
