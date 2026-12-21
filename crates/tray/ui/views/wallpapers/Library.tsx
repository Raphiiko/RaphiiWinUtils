import { Image, Picker, Scroll, signal, Text, View } from "nsh";
import { Button as BaseButton, Input } from "nsh/base";
import { api, type LibraryFile } from "../../api";
import { Button } from "../../components/Button";
import { CARD, Label } from "../../components/Card";
import {
  addImages,
  assign,
  assignments,
  library,
  loadedPreset,
  loadPreset,
  presets,
  removeImage,
  savePreset,
  selectedMonitor,
  sizes,
} from "../../state/wallpapers";

const formatBytes = (bytes: number) =>
  bytes < 1024 * 1024
    ? `${Math.max(1, Math.round(bytes / 1024))} KB`
    : `${(bytes / (1024 * 1024)).toFixed(1)} MB`;

async function pickImages() {
  await addImages(
    await Picker.pickFiles({
      multiple: true,
      filters: [{ name: "Images", extensions: ["png", "jpg", "jpeg", "bmp"] }],
    }),
  );
}

function Tab(props: { label: string; selected: boolean; onPress: () => void }) {
  return (
    <BaseButton
      role="tab"
      selected={props.selected}
      onPress={props.onPress}
      class="group h-8 flex-1 items-center justify-center rounded-[10px] transition-colors hover:bg-(--glass-hi) selected:bg-(--glass-hi) focus-visible:outline-2 focus-visible:outline-primary"
    >
      <Text class="text-[13px] font-semibold text-muted-foreground group-hover:text-foreground group-selected:text-foreground">
        {props.label}
      </Text>
    </BaseButton>
  );
}

function Thumbnail(props: { entry: LibraryFile }) {
  const size = () => sizes()[props.entry.file];
  const active = () => assignments()[selectedMonitor()?.id ?? ""]?.file === props.entry.file;
  return (
    <View class="relative">
      <BaseButton
        onPress={() => assign(props.entry.file)}
        accessibilityLabel={`Use ${props.entry.file}`}
        accessibilityState={{ pressed: active() }}
        class={`overflow-hidden rounded-[14px] border-[1.5px] bg-(--stage) transition-colors hover:border-primary/40 focus-visible:outline-2 focus-visible:outline-primary ${
          active() ? "border-primary" : "border-border"
        }`}
      >
        <Image
          src={api.imageUrl(props.entry.file)}
          onLoad={({ size }) => sizes.update((all) => ({ ...all, [props.entry.file]: size }))}
          class="aspect-16/10 w-full object-cover"
        />
        <View class="gap-0.5 px-2 py-1">
          <Text class="truncate text-[11px] text-muted-foreground">{props.entry.file}</Text>
          <Text class="text-[10px] text-muted-foreground tabular-nums">
            {`${size() ? `${size().width}×${size().height} · ` : ""}${formatBytes(props.entry.sizeBytes)}`}
          </Text>
        </View>
      </BaseButton>
      <BaseButton
        onPress={() => removeImage(props.entry.file)}
        accessibilityLabel={`Delete ${props.entry.file}`}
        class="absolute top-1.5 right-1.5 rounded-lg bg-popover/85 px-2 py-1 hover:bg-popover focus-visible:outline-2 focus-visible:outline-primary"
      >
        <Text class="text-xs font-semibold text-foreground">Delete</Text>
      </BaseButton>
    </View>
  );
}

function PresetRow(props: { name: string }) {
  const entries = () => presets()[props.name] ?? [];
  const files = () => [...new Set(entries().map((entry) => entry.file))].slice(0, 3);
  return (
    <BaseButton
      onPress={() => loadPreset(props.name)}
      accessibilityLabel={props.name}
      accessibilityState={{ pressed: props.name === loadedPreset() }}
      class="h-10 flex-row items-center justify-between overflow-hidden rounded-[14px] border border-border bg-(--glass) px-[18px] transition-colors hover:border-(--edge-hi) focus-visible:outline-2 focus-visible:outline-primary aria-pressed:border-primary/60"
    >
      <View class="pointer-events-none absolute inset-0 flex-row opacity-25">
        <Each of={files()}>{(file) => <Image src={api.imageUrl(file())} class="h-full flex-1 object-cover" />}</Each>
      </View>
      <Text class="text-sm font-semibold text-foreground">{props.name}</Text>
      <Text class="text-sm text-muted-foreground">
        {`${entries().length} monitor${entries().length === 1 ? "" : "s"}`}
      </Text>
    </BaseButton>
  );
}

function PresetForm(props: { onClose: () => void }) {
  const name = signal(loadedPreset());
  const trimmed = () => name().trim();
  const submit = async () => {
    if (trimmed() && (await savePreset(trimmed()))) props.onClose();
  };
  return (
    <View class="gap-2 rounded-[14px] border border-(--edge-hi) bg-(--glass) p-3">
      <Text class="text-xs text-muted-foreground">Preset name</Text>
      <View class="flex-row gap-2">
        <Input
          value={name()}
          onChange={({ value }) => name.set(value)}
          onSubmit={submit}
          autoFocus
          selectTextOnFocus
          placeholder="e.g. RetroAlley"
          accessibilityLabel="Preset name"
          class="h-10 flex-1 rounded-[14px] border border-border bg-(--glass) px-3.5 text-sm text-foreground placeholder:text-muted-foreground focus:border-primary"
        />
        <Button
          variant="primary"
          disabled={!trimmed()}
          onPress={submit}
          label={
            !presets()[trimmed()]
              ? "Save new preset"
              : trimmed() === loadedPreset()
                ? "Update preset"
                : "Overwrite preset"
          }
        />
        <Button label="Cancel" onPress={props.onClose} />
      </View>
    </View>
  );
}

const Empty = (props: { children: string }) => <Text class="text-sm text-muted-foreground">{props.children}</Text>;

export function Library() {
  const tab = signal<"presets" | "images">("presets");
  const saving = signal(false);
  const names = () => Object.keys(presets()).sort();
  return (
    <View class={`gap-3.5 px-[22px] py-5 ${CARD}`}>
      <View class="min-h-8 flex-row items-center justify-between">
        <Label>Library</Label>
        <If when={tab() === "images"}>
          <Button small label="Add images" onPress={pickImages} />
        </If>
        <If when={tab() === "presets" && !saving()}>
          <Button small label="Save preset" onPress={() => saving.set(true)} />
        </If>
      </View>
      <View role="tablist" class="flex-row gap-1">
        <Tab label="Presets" selected={tab() === "presets"} onPress={() => tab.set("presets")} />
        <Tab
          label="Images"
          selected={tab() === "images"}
          onPress={() => {
            tab.set("images");
            saving.set(false);
          }}
        />
      </View>
      <If when={saving()}>
        <PresetForm onClose={() => saving.set(false)} />
      </If>
      <If
        when={tab() === "images"}
        else={
          <If
            when={names().length}
            else={<Empty>No saved presets yet. Set up monitors, then save one here.</Empty>}
          >
            <Scroll class="max-h-64" contentClass="gap-2">
              <Each of={names()}>{(name) => <PresetRow name={name()} />}</Each>
            </Scroll>
          </If>
        }
      >
        <If when={library().length} else={<Empty>No images yet. Add some.</Empty>}>
          <Scroll class="max-h-64" contentClass="grid grid-cols-6 gap-2.5">
            <Each of={library()} key={(entry) => entry.file}>
              {(entry) => <Thumbnail entry={entry()} />}
            </Each>
          </Scroll>
        </If>
      </If>
    </View>
  );
}
