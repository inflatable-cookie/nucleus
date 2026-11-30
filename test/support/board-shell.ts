import React, {
  createContext,
  useCallback,
  useContext,
  useSyncExternalStore,
} from "react";
import type {
  BoardIconProps,
  BoardRpc,
  BoardWorkspace,
} from "../../client/shell/types";

type Invoke = (method: string, input: any) => Promise<any>;
const RpcContext = createContext<Invoke | null>(null);
type WorkspaceSource = {
  subscribe: (listener: () => void) => () => void;
  getWorkspace: (id: string) => BoardWorkspace | null;
};
const WorkspaceContext = createContext<WorkspaceSource | null>(null);

export function PluginRpcProvider({
  invoke,
  children,
}: {
  invoke: Invoke;
  children?: React.ReactNode;
}) {
  return React.createElement(RpcContext.Provider, { value: invoke }, children);
}

export function PluginClientStateProvider({
  source,
  children,
}: {
  source: WorkspaceSource;
  children?: React.ReactNode;
}) {
  return React.createElement(
    WorkspaceContext.Provider,
    { value: source },
    children,
  );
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

export function useWorkspace<Selection>(
  id: string,
  selector: (workspace: BoardWorkspace) => Selection,
): Selection | null {
  const source = useContext(WorkspaceContext);
  if (!source)
    throw new Error("useWorkspace requires a test workspace provider");
  const workspace = useSyncExternalStore(source.subscribe, () =>
    source.getWorkspace(id),
  );
  return workspace ? selector(workspace) : null;
}

export function Icon(props: BoardIconProps) {
  return React.createElement("Icon", props);
}
