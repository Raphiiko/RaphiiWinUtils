import { Text, View, type JSX } from "nsh";

export const CHIP = "h-9 shrink-0 flex-row items-center gap-2 rounded-full border border-border bg-(--glass) px-3.5";

export function Dot(props: { on: boolean }) {
  return (
    <View
      class={`size-[7px] rounded-full ${
        props.on ? "bg-(--success) shadow-[0_0_10px_var(--success)]" : "bg-muted-foreground"
      }`}
    />
  );
}

export function Chip(props: { children: string; dot?: JSX.Element }) {
  return (
    <View class={CHIP}>
      {props.dot}
      <Text class="text-[13px] text-muted-foreground tabular-nums">{props.children}</Text>
    </View>
  );
}
