import React, { createContext, useCallback, useContext } from "react";
import type { BoardIconProps, BoardRpc } from "../../client/shell/types";

type Invoke = (method: string, input: any) => Promise<any>;
const RpcContext = createContext<Invoke | null>(null);
export function PluginRpcProvider({
  invoke,
  children,
}: {
  invoke: Invoke;
  children?: React.ReactNode;
}) {
  return React.createElement(RpcContext.Provider, { value: invoke }, children);
}

export const useRpc: BoardRpc = (contract) => {
  const invoke = useContext(RpcContext);
  if (!invoke) throw new Error("useRpc requires a test RPC provider");
  return useCallback(
    async (input) => {
      const parsed = await contract.input.parseAsync(input);
      return contract.output.parseAsync(await invoke(contract.name, parsed));
    },
    [invoke, contract],
  );
};

export function Icon(props: BoardIconProps) {
  return React.createElement("Icon", props);
}
