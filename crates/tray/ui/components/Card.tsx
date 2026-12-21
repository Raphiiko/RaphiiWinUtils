import { Text, View, type JSX } from "nsh";

export const CARD =
  "rounded-[22px] border border-border bg-linear-165 from-(--card-from) to-(--card-to) to-55% shadow-[inset_0_1px_0_var(--card-shine),0_20px_50px_var(--card-shadow)]";

export function Label(props: { children: string }) {
  return (
    <Text class="text-[11px] font-semibold tracking-[2.4px] text-muted-foreground uppercase">{props.children}</Text>
  );
}

/** A panel with a small heading over its content. */
export function Card(props: { label: string; class?: string; children: JSX.Element }) {
  return (
    <View class={`gap-3.5 px-[22px] py-5 ${CARD} ${props.class ?? ""}`}>
      <Label>{props.label}</Label>
      {props.children}
    </View>
  );
}
