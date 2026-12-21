import { Text, View } from "nsh";
import { Button } from "nsh/base";
import type { Mic, Mode } from "../api";
import { AppIcon } from "../components/AppIcon";
import { Card, CARD, Label } from "../components/Card";
import { CHIP, Dot } from "../components/Chip";
import { Icon, type IconName } from "../components/Icon";
import { Page } from "../components/Page";
import { VolumeSlider } from "../components/VolumeSlider";
import { channelOf, homeChannel, loadRouting, newestFirst, routing } from "../state/apps";
import {
  activeMic,
  activeMode,
  channels,
  dictation,
  dictationBusy,
  mics,
  modes,
  refreshAudio,
  switching,
  switchMic,
  switchMode,
  toggleDictationMute,
} from "../state/audio";
import { view } from "../state/nav";
import { poll } from "../state/poll";

function DictationToggle() {
  const on = () => Boolean(dictation()?.enabled);
  return (
    <If when={dictation()?.available}>
      <Button
        disabled={dictationBusy()}
        onPress={toggleDictationMute}
        accessibilityState={{ pressed: on() }}
        class={`transition-colors hover:border-(--edge-hi) focus-visible:outline-2 focus-visible:outline-primary disabled:opacity-50 aria-pressed:border-primary/70 aria-pressed:bg-primary/15 ${CHIP}`}
      >
        <Dot on={on() && Boolean(dictation()?.connected)} />
        <Text class="text-[13px] text-foreground">
          {!on() ? "Dictation mute off" : dictation()?.connected ? "Dictation mute on" : "Dictation mute · Discord offline"}
        </Text>
      </Button>
    </If>
  );
}

function iconOf(mode: Mode): IconName {
  const text = `${mode.id} ${mode.name}`.toLowerCase();
  if (/beyond|steam/.test(text)) return "vr";
  if (/iem|tws|ear/.test(text)) return "buds";
  return text.includes("speaker") ? "speaker" : "headphones";
}

function ModeButton(props: { mode: Mode }) {
  const active = () => props.mode.id === activeMode();
  return (
    <Button
      disabled={switching() !== null}
      onPress={() => switchMode(props.mode)}
      accessibilityState={{ pressed: active() }}
      class={`group flex-row items-center gap-3 rounded-[14px] border px-3 py-[9px] transition-colors focus-visible:outline-2 focus-visible:outline-primary disabled:opacity-55 ${
        active() ? "border-primary/25 bg-linear-165 from-primary/15 to-primary/5" : "border-transparent hover:bg-(--glass-hi)"
      }`}
    >
      <Icon name={iconOf(props.mode)} class={`size-5 ${active() ? "tint-primary" : "tint-muted-foreground"}`} />
      <View class="flex-1">
        <Text class="text-[15px] font-semibold text-foreground">{props.mode.name}</Text>
        <Text class={`truncate text-[11.5px] ${active() ? "text-primary" : "text-muted-foreground"}`}>
          {props.mode.outputDeviceName}
        </Text>
      </View>
      <If when={switching() === props.mode.id}>
        <Text class="text-[9px] tracking-[1.6px] text-muted-foreground">SWITCHING…</Text>
      </If>
      <If when={active() && switching() !== props.mode.id}>
        <Dot on />
      </If>
    </Button>
  );
}

function MicButton(props: { mic: Mic }) {
  return (
    <Button
      disabled={switching() !== null}
      onPress={() => switchMic(props.mic)}
      accessibilityState={{ pressed: props.mic.id === activeMic() }}
      class="group h-9 flex-1 items-center justify-center rounded-[10px] border border-transparent transition-colors focus-visible:outline-2 focus-visible:outline-primary disabled:opacity-55 aria-pressed:border-primary/40 aria-pressed:bg-primary/20"
    >
      <Text class="text-[13px] font-semibold text-muted-foreground group-hover:text-foreground group-aria-pressed:text-foreground">
        {props.mic.name}
      </Text>
    </Button>
  );
}

function AppRoutingLink() {
  const newest = () => [...routing().apps].sort(newestFirst);
  const atHome = () => routing().apps.filter((app) => channelOf(app) === homeChannel()).length;
  return (
    <Button
      onPress={() => view.set("apps")}
      class={`gap-3.5 px-[22px] py-5 transition-colors hover:border-(--edge-hi) focus-visible:outline-2 focus-visible:outline-primary ${CARD}`}
    >
      <Label>App routing</Label>
      <View class="flex-row items-center gap-3">
        <View class="flex-row">
          <Each of={newest().slice(0, 3)} key={(app) => app.path}>
            {(app, index) => (
              <AppIcon
                app={app()}
                class={`size-[26px] rounded-[7px] ring-2 ring-(--popover) ${index() ? "-ml-2" : ""}`}
              />
            )}
          </Each>
        </View>
        <View class="flex-1">
          <Text class="truncate text-sm font-semibold text-foreground">
            {newest().length ? `Newest: ${newest()[0].name} on ${channelOf(newest()[0])}` : "Assign apps to channels"}
          </Text>
          <Text class="text-[11.5px] text-muted-foreground">
            {newest().length
              ? `${atHome()} on ${homeChannel()} · ${newest().length - atHome()} on other channels`
              : "No app is playing audio yet"}
          </Text>
        </View>
        <Icon name="right" class="size-[18px] tint-muted-foreground" />
      </View>
    </Button>
  );
}

export function Audio() {
  poll(async () => void (await Promise.all([refreshAudio(), loadRouting().catch(() => {})])), 5000);
  return (
    <Page title="Audio" aside={<DictationToggle />}>
      <View class="flex-1 flex-row gap-[18px]">
        <Card label="Channel levels" class="flex-1">
          <View class="flex-1 flex-row gap-3">
            <Each of={channels()} key={(channel) => channel.name}>
              {(channel) => <VolumeSlider channel={channel()} />}
            </Each>
          </View>
        </Card>
        <View class="w-[368px] gap-[18px]">
          <Card label="Output">
            <View class="gap-1">
              <Each of={modes()} key={(mode) => mode.id}>
                {(mode) => <ModeButton mode={mode()} />}
              </Each>
            </View>
          </Card>
          <Card label="Microphone">
            <View class="flex-row gap-1 rounded-[14px] border border-border bg-(--well) p-1">
              <Each of={mics()} key={(mic) => mic.id}>
                {(mic) => <MicButton mic={mic()} />}
              </Each>
            </View>
          </Card>
          <AppRoutingLink />
        </View>
      </View>
    </Page>
  );
}
