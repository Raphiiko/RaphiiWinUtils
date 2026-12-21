import { effect, Scroll, Text, View, type JSX, type ScrollRef } from "nsh";
import { opened } from "../state/nav";

/** A view's frame: its heading, what stands beside it, and its content. */
export function Page(props: { title: JSX.Element; aside?: JSX.Element; back?: JSX.Element; children: JSX.Element }) {
  let scroll: ScrollRef | undefined;
  effect(() => {
    opened();
    scroll?.scrollTo({ y: 0, animated: false });
  });
  return (
    <Scroll ref={(node) => (scroll = node)} class="flex-1" contentClass="min-h-full gap-[18px] px-[18px] pt-[18px] pb-4">
      <View class="flex-row items-center gap-3.5 px-1">
        {props.back}
        <Text class="text-[26px] font-[250] text-foreground" role="header">
          {props.title}
        </Text>
        <View class="ml-auto flex-row items-center gap-2">{props.aside}</View>
      </View>
      {props.children}
    </Scroll>
  );
}
