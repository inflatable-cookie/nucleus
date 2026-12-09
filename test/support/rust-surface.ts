import type { QueryClient } from "@tanstack/react-query";
import {
  createRustBoardTransport,
  createRustInvalidator,
  type RustBoardTransport,
} from "../../client/web/rust-board";

/**
 * The Rust surface props a fixture mount needs to follow the product path.
 * The web app passes `rustBoard` explicitly (`client/web/app.tsx`): the real
 * invalidator for the mount's query client. It passes no `boardTransport`;
 * `useRustTasks` supplies its default transport (global fetch) instead.
 * Fixtures inject a transport so task reads stay controlled: pass a fetcher
 * or a ready transport for fixtures with Rust tasks; the default here reads
 * an empty task list. Mounting without the invalidator, or leaving the
 * default transport to reach the real fetch, exercises a path the product
 * never takes.
 */
export function rustSurfaceProps(
  client: QueryClient,
  transport?: RustBoardTransport | typeof fetch,
) {
  return {
    rustBoard: createRustInvalidator(client),
    boardTransport:
      typeof transport === "function"
        ? createRustBoardTransport(transport)
        : (transport ?? createRustBoardTransport(async () => Response.json([]))),
  };
}
