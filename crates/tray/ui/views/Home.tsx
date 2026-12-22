import { signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { api } from "../api";
import { CARD } from "../components/Card";
import { Chip, Dot } from "../components/Chip";
import { CLICKABLE } from "../components/clickable";
import { Icon, type IconName } from "../components/Icon";
import { activeModeName, refreshModes } from "../state/audio";
import { view, type View as ViewName } from "../state/nav";
import { poll } from "../state/poll";
import { assignedCount, monitors } from "../state/wallpapers";

const time = new Intl.DateTimeFormat("en-GB", { hour: "2-digit", minute: "2-digit" });
const date = new Intl.DateTimeFormat("en-US", { weekday: "long", month: "long", day: "numeric" });

function Tile(props: { to: ViewName; icon: IconName; name: string; children: string }) {
  return (
    <Button
      onPress={() => view.set(props.to)}
      class={`min-h-[152px] w-[272px] justify-between gap-6 px-[22px] py-5 transition hover:-translate-y-0.5 hover:border-primary/35 ${CLICKABLE} ${CARD}`}
    >
      <Icon name={props.icon} class="size-6 tint-primary" />
      <View class="gap-0.5">
        <Text class="text-lg font-semibold text-foreground">{props.name}</Text>
        <Text class="text-[13px] text-muted-foreground">{props.children}</Text>
      </View>
    </Button>
  );
}

export function Home() {
  const now = signal(new Date());
  const online = signal<boolean | null>(null);
  poll(async () => void now.set(new Date()), 5000);
  poll(async () => {
    const [health] = await Promise.all([api.health().catch(() => null), refreshModes().catch(() => {})]);
    online.set(Boolean(health?.ok));
  }, 10000);

  return (
    <View class="flex-1 items-center justify-center gap-9">
      <View class="items-center gap-1">
        <Text class="text-[72px] leading-[72px] font-[150] text-foreground tabular-nums">{time.format(now())}</Text>
        <Text class="text-[17px] text-muted-foreground">{date.format(now())}</Text>
      </View>
      <View class="flex-row gap-2.5">
        <Chip dot={<Dot on={online() === true} />}>
          {online() === null ? "Checking service…" : online() ? "Service online" : "Service unreachable"}
        </Chip>
        <If when={activeModeName()}>{(name) => <Chip>{`Audio · ${name()}`}</Chip>}</If>
      </View>
      <View class="flex-row gap-4">
        <Tile to="audio" icon="headphones" name="Audio">
          {activeModeName() ? `Now: ${activeModeName()}` : "Output routing and levels"}
        </Tile>
        <Tile to="wallpapers" icon="monitor" name="Wallpapers">
          {monitors().length
            ? `${assignedCount()} of ${monitors().length} monitors set`
            : "Per-monitor wallpapers and presets"}
        </Tile>
      </View>
    </View>
  );
}
