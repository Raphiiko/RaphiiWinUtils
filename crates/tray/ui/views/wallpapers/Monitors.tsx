import { computed, signal, Text, View } from "nsh";
import { Button as BaseButton } from "nsh/base";
import type { Monitor } from "../../api";
import { Button } from "../../components/Button";
import { Card } from "../../components/Card";
import { CroppedImage } from "../../components/CroppedImage";
import {
  allMonitors,
  assignments,
  hidden,
  loaded,
  monitors,
  selectedMonitor,
  selectMonitor,
  sizes,
  toggleHidden,
} from "../../state/wallpapers";

/** The box around all visible monitors, in desktop pixels. */
const span = computed(() => {
  const x = Math.min(...monitors().map((monitor) => monitor.x));
  const y = Math.min(...monitors().map((monitor) => monitor.y));
  return {
    x,
    y,
    width: Math.max(...monitors().map((monitor) => monitor.x + monitor.width)) - x,
    height: Math.max(...monitors().map((monitor) => monitor.y + monitor.height)) - y,
  };
});

const numberOf = (monitor: Monitor) => monitors().indexOf(monitor) + 1;

function MonitorBox(props: { monitor: Monitor }) {
  const assignment = () => assignments()[props.monitor.id];
  const size = () => sizes()[assignment()?.file];
  const active = () => props.monitor.id === selectedMonitor()?.id;
  const percent = (part: number, whole: number) => `${(part / whole) * 100}%` as const;
  return (
    <BaseButton
      onPress={() => selectMonitor(props.monitor.id)}
      accessibilityLabel={`Monitor ${numberOf(props.monitor)}`}
      accessibilityState={{ pressed: active() }}
      class={`absolute justify-end overflow-hidden rounded-[10px] border-[1.5px] bg-(--stage) hover:border-primary/50 focus-visible:outline-2 focus-visible:outline-primary ${
        active() ? "border-primary" : "border-(--edge-hi)"
      }`}
      style={{
        left: percent(props.monitor.x - span().x, span().width),
        top: percent(props.monitor.y - span().y, span().height),
        width: percent(props.monitor.width, span().width),
        height: percent(props.monitor.height, span().height),
      }}
    >
      <If when={assignment() && size()}>
        <CroppedImage file={assignment().file} crop={assignment().crop} size={size()} />
      </If>
      <View
        class={`flex-row items-center gap-1.5 px-1.5 py-1 ${
          assignment() ? "bg-linear-to-t from-[#060a14e6] to-[#060a1466]" : ""
        }`}
      >
        <View class={`size-4 items-center justify-center rounded-[5px] ${assignment() ? "bg-white/15" : "bg-(--well)"}`}>
          <Text class={`text-[10px] font-semibold ${assignment() ? "text-white" : "text-muted-foreground"}`}>
            {numberOf(props.monitor)}
          </Text>
        </View>
        <Text class={`shrink truncate text-[10px] ${assignment() ? "text-white" : "text-muted-foreground"}`}>
          {assignment()?.file ?? props.monitor.name}
        </Text>
      </View>
    </BaseButton>
  );
}

function RosterRow(props: { monitor: Monitor }) {
  const off = () => hidden().includes(props.monitor.id);
  const place = () =>
    props.monitor.x === 0 && props.monitor.y === 0 ? "primary" : `${props.monitor.x}, ${props.monitor.y}`;
  return (
    <View class="flex-row items-center gap-2 rounded-[10px] px-1.5 py-1 hover:bg-(--glass-hi)">
      <View class="size-[18px] items-center justify-center rounded-md bg-(--well)">
        <Text class="text-[11px] font-semibold text-foreground">{off() ? "–" : numberOf(props.monitor)}</Text>
      </View>
      <Text class={`text-[13px] font-medium ${off() ? "text-muted-foreground line-through" : "text-foreground"}`}>
        {props.monitor.name}
      </Text>
      <Text class="flex-1 truncate text-xs text-muted-foreground tabular-nums">
        {`${props.monitor.width}×${props.monitor.height} · ${props.monitor.connector} · ${place()}`}
      </Text>
      <Button
        small
        variant="ghost"
        label={off() ? "Show" : "Hide"}
        accessibilityLabel={`${off() ? "Show" : "Hide"} ${props.monitor.name} at ${place()}`}
        onPress={() => toggleHidden(props.monitor.id)}
      />
    </View>
  );
}

export function Monitors() {
  const managing = signal(false);
  return (
    <Card label="Monitors">
      <If
        when={monitors().length}
        else={
          <Text class="text-sm text-muted-foreground">
            {!loaded()
              ? "Reading your display layout…"
              : hidden().length
                ? "Every monitor is hidden. Show one under Manage monitors."
                : "Windows reported no monitors."}
          </Text>
        }
      >
        <View class="w-full" style={{ aspectRatio: span().width / span().height }}>
          <Each of={monitors()} key={(monitor) => monitor.id}>
            {(monitor) => <MonitorBox monitor={monitor()} />}
          </Each>
        </View>
      </If>
      <View class="gap-2">
        <BaseButton
          onPress={() => managing.update((open) => !open)}
          expanded={managing()}
          accessibilityLabel="Manage monitors"
          class="flex-row items-center gap-1.5 self-start rounded-md focus-visible:outline-2 focus-visible:outline-primary"
        >
          <Text class="text-xs text-muted-foreground">{`${managing() ? "▾" : "▸"} Manage monitors`}</Text>
        </BaseButton>
        <If when={managing()}>
          <View class="gap-0.5">
            <Each of={allMonitors()} key={(monitor) => monitor.id}>
              {(monitor) => <RosterRow monitor={monitor()} />}
            </Each>
          </View>
        </If>
      </View>
    </Card>
  );
}
