import { host, Image, mount, signal, Text, View } from "nsh";
import { BELL, PERSON } from "./icons";

type Kind = "ring" | "person";

const TITLES: Record<Kind, string> = {
  ring: "Someone rang the doorbell",
  person: "Someone is at the door",
};

/** Opening the camera usually takes less than this, so only a slow one gets a message. */
const SLOW_CAMERA_SECONDS = 2;

const kind = signal<Kind>("ring");
const seconds = signal(0);
const live = signal(false);
/** The card is hidden without a visit. Nothing may animate then, or the GPU keeps drawing it. */
const visiting = signal(false);
let clock: ReturnType<typeof setInterval> | undefined;

host.on("visit", (data) => {
  kind.set((data as { kind: Kind }).kind);
  seconds.set(0);
  visiting.set(true);
  clearInterval(clock);
  clock = setInterval(() => seconds.set(seconds() + 1), 1000);
});
host.on("video", (data) => live.set((data as { live: boolean }).live));
host.on("gone", () => {
  clearInterval(clock);
  live.set(false);
  visiting.set(false);
});

function ago() {
  if (seconds() < 10) return "Just now";
  if (seconds() < 60) return `${seconds()} seconds ago`;
  const minutes = Math.floor(seconds() / 60);
  return minutes === 1 ? "1 minute ago" : `${minutes} minutes ago`;
}

/** Its place stays open. The program draws the video there, under this UI. */
function Video() {
  return (
    <View testID="video" class="h-[768px]">
      <View
        class={`absolute inset-0 items-center justify-center rounded-t-[36px] bg-background transition-opacity duration-300 ${
          live() ? "opacity-0" : "opacity-100"
        }`}
      >
        <If when={visiting() && !live()}>
          <View class="size-4 animate-ping rounded-full bg-primary" />
          <Text class="mt-8 h-9 text-[26px] text-muted-foreground">
            {seconds() >= SLOW_CAMERA_SECONDS ? "Waiting for the camera" : ""}
          </Text>
        </If>
      </View>
      <If when={live()}>
        <View class="absolute right-6 top-6 h-12 flex-row items-center gap-3 rounded-full bg-black/55 px-5">
          <View class="size-3 rounded-full bg-destructive" />
          <Text class="text-[22px] font-semibold text-white">Live</Text>
        </View>
      </If>
    </View>
  );
}

function Details() {
  return (
    <View class="flex-1 flex-row items-center gap-6 rounded-b-[36px] border-t border-border bg-linear-to-b from-[#121a2e] to-background px-8">
      <View class="size-[76px] items-center justify-center rounded-full bg-primary/15">
        <Image src={kind() === "ring" ? BELL : PERSON} class="size-10 tint-primary" accessible={false} />
      </View>
      <View class="flex-1 gap-1">
        <Text class="text-[36px] font-semibold leading-[44px] text-foreground">{TITLES[kind()]}</Text>
        <Text class="text-[25px] leading-[32px] text-muted-foreground">{ago()}</Text>
      </View>
      <View
        role="button"
        onPress={() => host.call("dismiss").catch((error) => console.error("dismiss", error))}
        class="h-[84px] items-center justify-center rounded-[24px] border-2 border-border bg-white/8 px-10 transition-colors hover:border-primary/60 hover:bg-primary/20 active:scale-[0.97] active:bg-primary/40"
      >
        <Text class="text-[28px] font-semibold text-foreground">Dismiss</Text>
      </View>
    </View>
  );
}

function App() {
  return (
    <View class="flex-1 font-sans">
      <View testID="card" class="absolute left-[48px] top-[48px] h-[900px] w-[1024px]">
        <Video />
        <Details />
        <View class="pointer-events-none absolute inset-0 rounded-[36px] border-2 border-border" />
      </View>
    </View>
  );
}

mount(App);
