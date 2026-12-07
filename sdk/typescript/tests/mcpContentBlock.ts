import type { ContentBlock } from "@modelcontextprotocol/sdk/types.js";
import type { McpToolCallItem } from "../src/items";

type SdkContentBlock = NonNullable<McpToolCallItem["result"]>["content"][number];

// Flatten intersections before comparing so even changes to optional keys show up.
type Flatten<T> = T extends object ? { [K in keyof T]: Flatten<T[K]> } : T;
type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;
type Assert<T extends true> = T;

export type MatchesMcp = Assert<Equal<Flatten<SdkContentBlock>, Flatten<ContentBlock>>>;
