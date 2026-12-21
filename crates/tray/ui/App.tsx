import { Image, mount, View } from "nsh";
import background from "./background";
import { Rail } from "./components/Rail";
import { Toast } from "./components/Toast";
import { view } from "./state/nav";
import { onShown } from "./state/poll";
import { refreshWallpapers } from "./state/wallpapers";
import { Audio } from "./views/Audio";
import { AudioApps } from "./views/AudioApps";
import { Home } from "./views/Home";
import { Wallpapers } from "./views/Wallpapers";

function App() {
  onShown(() => void refreshWallpapers());
  return (
    <View class="flex-1 flex-row bg-background">
      <Image src={background} class="absolute inset-0 hidden object-cover object-bottom dark:flex" />
      <View class="absolute inset-0 bg-[linear-gradient(180deg,#eef2fb,#dde4f6)] dark:bg-[linear-gradient(180deg,#0a1020f2,#080d18d9_38%,#080d1833_70%,transparent)]" />
      <View class="absolute inset-0 dark:bg-[radial-gradient(ellipse_at_50%_118%,#1b3a8a4d,#10214d26_25%,transparent_40%)]" />
      <Rail />
      <If when={view() === "home"}>
        <Home />
      </If>
      <If when={view() === "audio"}>
        <Audio />
      </If>
      <If when={view() === "apps"}>
        <AudioApps />
      </If>
      <If when={view() === "wallpapers"}>
        <Wallpapers />
      </If>
      <Toast />
    </View>
  );
}

mount(App);
