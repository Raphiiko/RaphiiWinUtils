// What `crop.ts` answers, shown as text for the tests to read.
import { mount, Text, View } from "nsh";
import { centeredCrop, cropScale, moveCrop, resizeCrop } from "../ui/crop";

const size = { width: 4000, height: 2000 };
const square = centeredCrop(size, 1);
const half = resizeCrop(moveCrop(square, -1000, 0, size), 1, 0.5, size);
const results: Record<string, unknown> = {
  square,
  wide: centeredCrop(size, 4),
  moved: moveCrop(square, 5000, 10, size),
  half,
  scale: cropScale(half, 1, size),
};

mount(() => (
  <View>
    <Each of={Object.keys(results)}>{(name) => <Text>{`${name()} ${JSON.stringify(results[name()])}`}</Text>}</Each>
  </View>
));
