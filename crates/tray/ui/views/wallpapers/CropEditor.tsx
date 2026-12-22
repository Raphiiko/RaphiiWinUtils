import { Image, signal, Text, View } from "nsh";
import { Slider } from "nsh/base";
import { api, type Crop, type Monitor } from "../../api";
import { Button } from "../../components/Button";
import { CARD } from "../../components/Card";
import { Chip } from "../../components/Chip";
import { centeredCrop, cropScale, moveCrop, resizeCrop, type Size } from "../../crop";
import { aspectOf, assignments, monitors, selectedMonitor, setCrop, sizes, unassign } from "../../state/wallpapers";

const NUDGE: Record<string, [number, number]> = {
  ArrowLeft: [-1, 0],
  ArrowRight: [1, 0],
  ArrowUp: [0, -1],
  ArrowDown: [0, 1],
};

/** The image with the crop on it: drag the box or use the arrow keys. */
function CropStage(props: { file: string; crop: Crop; size: Size; onChange: (crop: Crop) => void }) {
  const width = signal(0);
  const scale = () => props.size.width / width();
  const points = (pixels: number) => (width() ? pixels / scale() : 0);
  let start = { pageX: 0, pageY: 0, crop: { x: 0, y: 0, width: 0, height: 0 } };
  const box = () => ({
    left: points(props.crop.x),
    top: points(props.crop.y),
    width: points(props.crop.width),
    height: points(props.crop.height),
  });
  const height = () => points(props.size.height);
  return (
    <View
      onLayout={({ bounds }) => width.set(bounds.size.width)}
      class="w-full overflow-hidden rounded-2xl bg-(--stage)"
      style={{ aspectRatio: props.size.width / props.size.height }}
    >
      <Image src={api.imageUrl(props.file)} class="absolute inset-0" style={{ objectFit: "fill" }} />
      <View class="pointer-events-none absolute inset-x-0 top-0 bg-[#060a1499]" style={{ height: box().top }} />
      <View
        class="pointer-events-none absolute inset-x-0 bottom-0 bg-[#060a1499]"
        style={{ height: height() - box().top - box().height }}
      />
      <View
        class="pointer-events-none absolute left-0 bg-[#060a1499]"
        style={{ top: box().top, height: box().height, width: box().left }}
      />
      <View
        class="pointer-events-none absolute right-0 bg-[#060a1499]"
        style={{ top: box().top, height: box().height, left: box().left + box().width }}
      />
      <View
        focusable
        role="adjustable"
        accessibilityLabel="Crop region. Drag, or use the arrow keys."
        onStartShouldSetResponder={() => true}
        onResponderGrant={(event) => {
          start = { pageX: event.pageX, pageY: event.pageY, crop: props.crop };
          return true;
        }}
        onResponderMove={(event) =>
          props.onChange(
            moveCrop(
              start.crop,
              (event.pageX - start.pageX) * scale(),
              (event.pageY - start.pageY) * scale(),
              props.size,
            ),
          )
        }
        captureKeys={["up", "down", "left", "right", "shift+up", "shift+down", "shift+left", "shift+right"]}
        onKeyDown={({ key, modifiers }) => {
          const step = NUDGE[key];
          const distance = modifiers.shift ? 50 : 10;
          if (step) props.onChange(moveCrop(props.crop, step[0] * distance, step[1] * distance, props.size));
        }}
        class="absolute cursor-grab rounded-[3px] border-2 border-[#f4f6ff] shadow-[0_0_0_1px_#00000080] active:cursor-grabbing active:border-primary focus-visible:outline-2 focus-visible:outline-primary"
        style={box()}
      >
        <View class="pointer-events-none absolute inset-y-0 left-1/3 w-1/3 border-x border-white/30" />
        <View class="pointer-events-none absolute inset-x-0 top-1/3 h-1/3 border-y border-white/30" />
      </View>
    </View>
  );
}

function Cropper(props: { monitor: Monitor; file: string; crop: Crop }) {
  const size = () => sizes()[props.file];
  const percent = () => Math.round(cropScale(props.crop, aspectOf(props.monitor), size()) * 100);
  const change = (crop: Crop) => setCrop(props.monitor.id, crop);
  const resize = (value: number) => change(resizeCrop(props.crop, aspectOf(props.monitor), value / 100, size()));
  return (
    <>
      <View class="flex-row items-center gap-3">
        <Text class="text-sm font-semibold text-foreground">{`Crop for monitor ${monitors().indexOf(props.monitor) + 1}`}</Text>
        <Text class="flex-1 text-sm text-muted-foreground">
          {`${props.monitor.name} · ${props.monitor.width}×${props.monitor.height}`}
        </Text>
        <Button small variant="ghost" label="Remove" onPress={() => unassign(props.monitor.id)} />
      </View>
      <If when={size()} else={<Text class="text-sm text-muted-foreground">Reading the image…</Text>}>
        <CropStage file={props.file} crop={props.crop} size={size()} onChange={change} />
        <View class="flex-row items-center gap-3">
          <Text class="text-sm text-foreground">Crop size</Text>
          <Slider
            value={percent()}
            min={20}
            max={100}
            onChange={({ value }) => resize(value as number)}
            accessibilityLabel="Crop size"
            class="w-56"
            trackClass="h-1.5 rounded-full bg-(--well) px-2"
            indicatorClass="h-full"
            rangeClass="-ml-2 rounded-full bg-primary"
            thumbClass="size-4 rounded-full border-2 border-primary bg-(--grip)"
          />
          <Chip>{`${props.crop.width}×${props.crop.height} of ${size().width}×${size().height}`}</Chip>
          <Button
            small
            label="Center"
            onPress={() => change(centeredCrop(size(), aspectOf(props.monitor), percent() / 100))}
          />
        </View>
      </If>
    </>
  );
}

export function CropEditor() {
  const assignment = () => assignments()[selectedMonitor()?.id ?? ""];
  return (
    <View class={`gap-4 px-[22px] py-5 ${CARD}`}>
      <If
        when={assignment()}
        else={
          <Text class="py-6 text-center text-sm text-muted-foreground">
            {selectedMonitor()
              ? "Pick an image from the library to crop it for this monitor."
              : "Pick a monitor, then an image."}
          </Text>
        }
      >
        {(current) => <Cropper monitor={selectedMonitor()!} file={current().file} crop={current().crop} />}
      </If>
    </View>
  );
}
