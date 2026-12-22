import { signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import type { Channel } from "../api";
import { setDragging, setVolume } from "../state/audio";
import { CLICKABLE } from "./clickable";

const INSET = 3;
const KEYS: Record<string, number> = { ArrowUp: 5, ArrowRight: 5, ArrowDown: -5, ArrowLeft: -5 };

function Step(props: { channel: Channel; sign: string; delta: number }) {
  // On the 5% grid, so repeated presses land on round numbers.
  const press = () => setVolume(props.channel.name, Math.round((props.channel.volumePercent + props.delta) / 5) * 5);
  return (
    <Button
      onPress={press}
      accessibilityLabel={`${props.channel.name} volume ${props.delta > 0 ? "up" : "down"}`}
      class={`group h-8 w-9 items-center justify-center rounded-[10px] border border-border bg-(--glass) transition-colors hover:border-(--edge-hi) hover:bg-(--glass-hi) ${CLICKABLE}`}
    >
      <Text class="text-[17px] text-muted-foreground group-hover:text-foreground">{props.sign}</Text>
    </Button>
  );
}

/** One channel: its level, a track to press or drag anywhere, and 5% steps. */
export function VolumeSlider(props: { channel: Channel }) {
  const height = signal(0);
  const volume = () => Math.round(props.channel.volumePercent);
  // Where the pointer went down in the track, so a drag can go past its ends.
  let grabbed = { pageY: 0, y: 0 };
  const follow = (y: number) => setVolume(props.channel.name, (1 - y / height()) * 100);
  const release = () => setDragging(false);

  return (
    <View class="flex-1 items-center gap-3 rounded-2xl border border-(--line) bg-(--tile) pt-3.5 pb-3">
      <View class="flex-row items-baseline gap-0.5">
        <Text class="text-[26px] leading-[26px] font-[250] text-foreground tabular-nums">{volume()}</Text>
        <Text class="text-xs text-muted-foreground">%</Text>
      </View>
      <View
        focusable
        role="adjustable"
        accessibilityLabel={`${props.channel.name} volume`}
        accessibilityValue={{ min: 0, max: 100, now: volume() }}
        onLayout={({ bounds }) => height.set(bounds.size.height)}
        onStartShouldSetResponder={() => true}
        onResponderGrant={(event) => {
          setDragging(true);
          grabbed = { pageY: event.pageY, y: event.locationY };
          follow(event.locationY);
          return true;
        }}
        onResponderMove={(event) => follow(grabbed.y + event.pageY - grabbed.pageY)}
        onResponderRelease={release}
        onResponderTerminate={release}
        captureKeys={["up", "down", "left", "right"]}
        onKeyDown={({ key }) => {
          if (KEYS[key]) setVolume(props.channel.name, volume() + KEYS[key]);
        }}
        class="min-h-24 w-[46px] flex-1 cursor-pointer overflow-hidden rounded-[14px] border border-border bg-(--well) active:border-primary/60 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary"
      >
        <View
          class={`pointer-events-none absolute rounded-[10px] ${
            props.channel.muted
              ? "bg-muted-foreground/35"
              : "bg-linear-to-t from-(--primary-deep) to-primary shadow-[0_0_18px_var(--primary)]/30"
          }`}
          style={{ left: INSET, right: INSET, bottom: INSET, height: Math.max(4, (volume() / 100) * (height() - 2 * INSET - 2)) }}
        />
        <View class="pointer-events-none absolute inset-[3px]">
          <Each of={[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]}>
            {(step) => <View class={`flex-1 ${step() < 9 ? "border-b border-(--line)" : ""}`} />}
          </Each>
        </View>
        <View
          class="pointer-events-none absolute left-1 h-1.5 w-9 rounded-full bg-(--grip) shadow-[0_0_10px_var(--primary),0_2px_6px_#00000088]"
          style={{ bottom: Math.max(5, Math.min(height() - 13, (volume() / 100) * height() - 3)) }}
        />
      </View>
      <View class="flex-row gap-1.5">
        <Step channel={props.channel} sign="−" delta={-5} />
        <Step channel={props.channel} sign="+" delta={5} />
      </View>
      <View class="flex-row">
        <Text class="text-[13px] font-semibold text-foreground">{props.channel.name}</Text>
        <If when={props.channel.muted}>
          <Text class="text-[13px] text-destructive"> · muted</Text>
        </If>
      </View>
    </View>
  );
}
