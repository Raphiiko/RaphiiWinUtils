import { Button } from "../components/Button";
import { Chip } from "../components/Chip";
import { Icon } from "../components/Icon";
import { Page } from "../components/Page";
import { applying, applyWallpapers, assignedCount, monitors } from "../state/wallpapers";
import { CropEditor } from "./wallpapers/CropEditor";
import { Library } from "./wallpapers/Library";
import { Monitors } from "./wallpapers/Monitors";

export function Wallpapers() {
  return (
    <Page
      title="Wallpapers"
      aside={
        <>
          <Chip>{`${assignedCount()} of ${monitors().length} set`}</Chip>
          <Button
            label="Set wallpapers"
            variant="primary"
            icon={<Icon name="check" class="size-4 tint-foreground" />}
            disabled={applying()}
            onPress={applyWallpapers}
          />
        </>
      }
    >
      <Library />
      <Monitors />
      <CropEditor />
    </Page>
  );
}
