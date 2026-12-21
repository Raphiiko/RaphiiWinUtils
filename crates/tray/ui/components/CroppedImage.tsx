import { Image, View } from "nsh";
import { api, type Crop } from "../api";
import type { Size } from "../crop";

const percent = (part: number, whole: number) => `${(part / whole) * 100}%` as const;

/** The part of a library image that `crop` cuts out, filling its parent. */
export function CroppedImage(props: { file: string; crop: Crop; size: Size }) {
  return (
    <View class="absolute inset-0 overflow-hidden">
      <Image
        src={api.imageUrl(props.file)}
        class="absolute"
        style={{
          left: percent(-props.crop.x, props.crop.width),
          top: percent(-props.crop.y, props.crop.height),
          width: percent(props.size.width, props.crop.width),
          height: percent(props.size.height, props.crop.height),
          objectFit: "fill",
        }}
      />
    </View>
  );
}
