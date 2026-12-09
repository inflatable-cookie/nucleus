import type { QueryClient } from "@tanstack/react-query";
import {
  createRustBoardTransport,
  createRustInvalidator,
  type RustBoardTransport,
} from "../../client/web/rust-board";

/**
 * The Rust props the web app always passes to the queue surface
 * (`client/web/app.tsx`): the real invalidator for the mount's query client
 * and a task transport. Pass a fetcher or a ready transport for fixtures with
 * Rust tasks; the default transport reads an empty task list. Mounting
 * without these exercises a path the product never takes.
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
