import { Image, signal, Text, View } from "nsh";
import { api, type RoutedApp } from "../api";

/** The app's icon over its initial, which stays when there is no icon. */
export function AppIcon(props: { app: RoutedApp; class: string }) {
  const missing = signal(false);
  return (
    <View class={`shrink-0 items-center justify-center overflow-hidden bg-(--well) ${props.class}`}>
      <Text class="text-sm font-bold text-foreground">{props.app.name.slice(0, 1).toUpperCase()}</Text>
      <If when={!missing()}>
        <Image
          src={api.appIconUrl(props.app.path)}
          onError={() => missing.set(true)}
          class="absolute inset-0 bg-popover object-contain"
        />
      </If>
    </View>
  );
}
