import { Text, View } from "nsh";
import { toast } from "../state/toast";
import { Icon } from "./Icon";

export function Toast() {
  return (
    <If when={toast()}>
      {(current) => (
        <View
          accessibilityLiveRegion="polite"
          class={`pointer-events-none absolute right-5 bottom-5 max-w-[416px] flex-row gap-3 rounded-2xl border bg-popover px-[18px] py-3.5 shadow-[0_16px_40px_#00000059] ${
            current().error ? "border-destructive/40" : "border-(--edge-hi)"
          }`}
        >
          <Icon name="info" class={`mt-0.5 size-4 ${current().error ? "tint-destructive" : "tint-primary"}`} />
          <Text class={`shrink text-sm ${current().error ? "text-destructive" : "text-foreground"}`}>
            {current().message}
          </Text>
        </View>
      )}
    </If>
  );
}
