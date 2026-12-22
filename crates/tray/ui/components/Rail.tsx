import { Text, View } from "nsh";
import { Button } from "nsh/base";
import { view, type View as ViewName } from "../state/nav";
import { CLICKABLE } from "./clickable";
import { Icon, type IconName } from "./Icon";

function RailLink(props: { to: ViewName; icon: IconName; label: string; active: boolean }) {
  return (
    <Button
      onPress={() => view.set(props.to)}
      selected={props.active}
      accessibilityLabel={props.label}
      class={`group size-12 items-center justify-center rounded-2xl border border-transparent transition-colors hover:bg-(--glass-hi) selected:border-(--edge-hi) selected:bg-(--glass-hi) selected:shadow-[0_0_24px_var(--card-shadow),inset_0_1px_0_var(--card-shine)] ${CLICKABLE}`}
    >
      <Icon
        name={props.icon}
        class="size-5 tint-muted-foreground group-hover:tint-foreground group-selected:tint-foreground"
      />
    </Button>
  );
}

export function Rail() {
  return (
    <View class="m-4 mr-0 w-[72px] shrink-0 items-center gap-2.5 rounded-[22px] border border-border bg-(--rail) py-4">
      <View class="mb-3.5 size-10 items-center justify-center rounded-xl border border-(--edge-hi) bg-(--glass-hi)">
        <Text class="text-sm font-bold text-foreground">R</Text>
      </View>
      <RailLink to="home" icon="home" label="Home" active={view() === "home"} />
      <RailLink to="audio" icon="headphones" label="Audio" active={view() === "audio" || view() === "apps"} />
      <RailLink to="wallpapers" icon="monitor" label="Wallpapers" active={view() === "wallpapers"} />
    </View>
  );
}
