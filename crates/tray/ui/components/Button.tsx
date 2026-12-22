import { Text, type JSX } from "nsh";
import { Button as BaseButton } from "nsh/base";
import { CLICKABLE } from "./clickable";

const VARIANTS = {
  plain: "border-border bg-(--glass) hover:border-(--edge-hi) hover:bg-(--glass-hi)",
  primary:
    "border-primary/35 bg-linear-150 from-primary/20 to-(--primary-deep)/20 hover:border-primary/55 hover:from-primary/30 hover:to-(--primary-deep)/30",
  ghost: "border-transparent hover:bg-(--glass-hi)",
};

export function Button(props: {
  label: string;
  onPress: () => void;
  variant?: keyof typeof VARIANTS;
  small?: boolean;
  disabled?: boolean;
  icon?: JSX.Element;
  accessibilityLabel?: string;
  class?: string;
}) {
  return (
    <BaseButton
      disabled={props.disabled}
      onPress={props.onPress}
      accessibilityLabel={props.accessibilityLabel ?? props.label}
      class={`group shrink-0 flex-row items-center justify-center gap-2 border transition-colors ${CLICKABLE} disabled:opacity-50 ${
        VARIANTS[props.variant ?? "plain"]
      } ${props.small ? "h-8 rounded-[10px] px-3" : "h-10 rounded-[14px] px-[18px]"} ${props.class ?? ""}`}
    >
      {props.icon}
      <Text
        class={`font-semibold ${props.small ? "text-[13px]" : "text-sm"} ${
          props.variant === "ghost" ? "text-muted-foreground group-hover:text-foreground" : "text-foreground"
        }`}
      >
        {props.label}
      </Text>
    </BaseButton>
  );
}
