import React, { createContext, useCallback, useContext } from "react";
import * as icons from "lucide-react";
import type { BoardIconProps, BoardRpc } from "../shell/types";
import type { BoardTransport } from "./transport";

export const WebContext = createContext<{ transport: BoardTransport; settings: boolean } | null>(
  null,
);

export const useRpc: BoardRpc = (contract) => {
  const context = useContext(WebContext);
  if (!context) throw new Error("Missing web board context");
  return useCallback(
    (input) => context.transport.rpc(contract, input, context.settings),
    [context, contract],
  );
};
function isIcon(value: unknown): value is React.ComponentType<{ size?: number; color?: string }> {
  return (
    value !== null &&
    typeof value === "object" &&
    "$$typeof" in value &&
    value.$$typeof === Symbol.for("react.forward_ref") &&
    "render" in value &&
    typeof value.render === "function"
  );
}
export function Icon({ name, ...props }: BoardIconProps) {
  const exports: Record<string, unknown> = icons;
  const Component = exports[name];
  return isIcon(Component) ? <Component {...props} /> : null;
}
export type * from "../shell/types";
