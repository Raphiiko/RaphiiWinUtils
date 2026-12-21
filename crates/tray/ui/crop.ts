// Crop rectangles, in pixels of the source image.
import type { Crop } from "./api";

export interface Size {
  width: number;
  height: number;
}

/** The centred crop of `aspect` that is `scale` times the largest one that fits. */
export function centeredCrop(size: Size, aspect: number, scale = 1): Crop {
  const largest = size.width / size.height > aspect ? Math.round(size.height * aspect) : size.width;
  const width = Math.max(1, Math.round(largest * scale));
  const height = Math.min(size.height, Math.max(1, Math.round(width / aspect)));
  return { x: Math.round((size.width - width) / 2), y: Math.round((size.height - height) / 2), width, height };
}

/** `crop` moved by `dx`, `dy`, kept inside the image. */
export function moveCrop(crop: Crop, dx: number, dy: number, size: Size): Crop {
  return {
    ...crop,
    x: Math.max(0, Math.min(Math.round(crop.x + dx), size.width - crop.width)),
    y: Math.max(0, Math.min(Math.round(crop.y + dy), size.height - crop.height)),
  };
}

/** A crop of `aspect` and `scale` around the centre of `crop`. */
export function resizeCrop(crop: Crop, aspect: number, scale: number, size: Size): Crop {
  const next = centeredCrop(size, aspect, scale);
  return moveCrop(
    next,
    crop.x + crop.width / 2 - next.width / 2 - next.x,
    crop.y + crop.height / 2 - next.height / 2 - next.y,
    size,
  );
}

/** How large `crop` is next to the largest one of its shape, 0 to 1. */
export const cropScale = (crop: Crop, aspect: number, size: Size) => crop.width / centeredCrop(size, aspect).width;
