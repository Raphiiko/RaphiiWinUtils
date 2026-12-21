import { computed, keymap, Scroll, Text, View } from "nsh";
import { Button, Tooltip } from "nsh/base";
import type { RoutedApp } from "../api";
import { AppIcon } from "../components/AppIcon";
import { CARD } from "../components/Card";
import { Chip } from "../components/Chip";
import { Icon } from "../components/Icon";
import { Page } from "../components/Page";
import { channelOf, describe, homeChannel, isNew, moveApp, newestFirst, refreshApps, routing, selected } from "../state/apps";
import { view } from "../state/nav";
import { poll } from "../state/poll";

const toggle = (app: RoutedApp) => selected.set(selected() === app.path ? null : app.path);
const SELECTED = "border-primary bg-primary/15";

/** Three bars that move while the app plays. */
function Equalizer() {
  return (
    <View class="h-3 flex-row items-end gap-0.5">
      <Each of={[7, 12, 9]}>
        {(height, index) => (
          <View
            class="w-[3px] animate-pulse rounded-sm bg-(--success)"
            style={{ height: height(), animationDuration: 900, animationDelay: index() * 300 }}
          />
        )}
      </Each>
    </View>
  );
}

function AppRow(props: { app: RoutedApp }) {
  return (
    <View
      onPress={() => toggle(props.app)}
      dragValue={props.app.path}
      dragPreview={<AppIcon app={props.app} class="size-[34px] rounded-[9px]" />}
      role="button"
      accessibilityLabel={props.app.name}
      class={`flex-row items-center gap-2.5 rounded-xl border px-2 py-1.5 data-dragging:opacity-40 focus-visible:outline-2 focus-visible:outline-primary ${
        selected() === props.app.path ? SELECTED : "border-transparent hover:bg-(--glass-hi)"
      }`}
    >
      <AppIcon app={props.app} class="size-[34px] rounded-[9px]" />
      <View class="flex-1">
        <Text class="truncate text-sm font-semibold text-foreground">{props.app.name}</Text>
        <View class="flex-row items-center gap-1.5">
          <If when={isNew(props.app)}>
            <Text class="rounded-[5px] bg-primary px-[5px] text-[9.5px] font-bold tracking-[0.8px] text-(--badge-foreground)">
              NEW
            </Text>
          </If>
          <If when={props.app.playing}>
            <Equalizer />
          </If>
          <Text class="shrink truncate text-[11.5px] text-muted-foreground">{describe(props.app)}</Text>
        </View>
      </View>
    </View>
  );
}

function AppChip(props: { app: RoutedApp }) {
  return (
    <View
      onPress={() => toggle(props.app)}
      dragValue={props.app.path}
      dragPreview={<AppIcon app={props.app} class="size-[38px] rounded-[10px]" />}
      role="button"
      accessibilityLabel={props.app.name}
      tooltip={
        <Tooltip delay={120} placement="bottom" class="rounded-[9px] border border-(--edge-hi) bg-popover px-2.5 py-[5px]">
          <Text class="text-xs font-semibold text-foreground">{props.app.name}</Text>
        </Tooltip>
      }
      class={`size-11 items-center justify-center rounded-xl border data-dragging:opacity-40 focus-visible:outline-2 focus-visible:outline-primary ${
        selected() === props.app.path ? SELECTED : "border-transparent"
      }`}
    >
      <AppIcon app={props.app} class="size-[38px] rounded-[10px]" />
      <If when={props.app.playing}>
        <View class="absolute -top-0.5 -right-0.5 size-2 rounded-full bg-(--success) shadow-[0_0_8px_var(--success)]" />
      </If>
    </View>
  );
}

function Column(props: { channel: string }) {
  const home = () => props.channel === homeChannel();
  const members = computed(() => {
    const apps = routing().apps.filter((app) => channelOf(app) === props.channel);
    return home()
      ? apps.sort((a, b) => Number(b.playing) - Number(a.playing) || newestFirst(a, b))
      : apps.sort((a, b) => a.name.localeCompare(b.name));
  });
  /** A click here would move the selected app. */
  const target = () => selected() !== null && !members().some((app) => app.path === selected());
  return (
    <View
      testID={`column-${props.channel}`}
      onPress={() => {
        const path = selected();
        if (path) void moveApp(path, props.channel);
      }}
      focusable={target()}
      accessibilityLabel={`${props.channel} channel`}
      canDrop={(path) => !members().some((app) => app.path === path)}
      onDrop={({ value }) => void moveApp(value as string, props.channel)}
      class={`gap-1.5 rounded-[18px] border p-3 transition-colors data-drag-over:border-primary/60 data-drag-over:bg-primary/10 ${
        home() ? "w-[368px]" : "flex-1"
      } ${home() ? CARD : "bg-(--tile)"} ${
        target() ? "cursor-pointer border-dashed border-primary/40 hover:border-primary/60 hover:bg-primary/10" : "border-border"
      }`}
    >
      <View class="flex-row items-baseline gap-1.5 px-0.5 pb-1.5">
        <Text class="text-sm font-semibold text-foreground">{props.channel}</Text>
        <If when={home()}>
          <Text class="text-sm font-semibold text-muted-foreground">· default</Text>
        </If>
        <Text class="ml-auto text-[11.5px] text-muted-foreground">{members().length}</Text>
      </View>
      <If
        when={home()}
        else={
          <If
            when={members().length}
            else={<Text class="my-auto text-center text-xs text-muted-foreground">Drop apps here</Text>}
          >
            <View class="flex-row flex-wrap justify-center gap-2.5 pt-1">
              <Each of={members()} key={(app) => app.path}>
                {(app) => <AppChip app={app()} />}
              </Each>
            </View>
          </If>
        }
      >
        <Scroll class="flex-1" contentClass="gap-0.5">
          <Each of={members()} key={(app) => app.path}>
            {(app) => <AppRow app={app()} />}
          </Each>
          <If when={!routing().apps.length}>
            <Text class="mt-8 text-center text-xs text-muted-foreground">
              No app is playing audio. Apps show up here once they open a sound device.
            </Text>
          </If>
        </Scroll>
      </If>
    </View>
  );
}

export function AudioApps() {
  poll(refreshApps, 2000);
  keymap.bind("escape", () => selected.set(null));
  const channels = () => [homeChannel(), ...routing().channels.filter((channel) => channel !== homeChannel())];
  return (
    <Page
      title={
        <>
          <Text class="text-muted-foreground">Audio / </Text>Apps
        </>
      }
      back={
        <Button
          onPress={() => view.set("audio")}
          accessibilityLabel="Back to Audio"
          class="group size-9 items-center justify-center rounded-[10px] border border-border bg-(--glass) hover:border-(--edge-hi) hover:bg-(--glass-hi) focus-visible:outline-2 focus-visible:outline-primary"
        >
          <Icon name="left" class="size-4 tint-foreground" />
        </Button>
      }
      aside={<Chip>Drag an app to a channel, or click it, then click the channel</Chip>}
    >
      <If when={routing().channels.length}>
        <View class="flex-1 flex-row gap-2.5">
          <Each of={channels()}>{(channel) => <Column channel={channel()} />}</Each>
        </View>
      </If>
    </Page>
  );
}
