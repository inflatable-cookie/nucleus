import type { ComponentType } from "react";
import type { ZodType, input as ZodInput, output as ZodOutput } from "zod";
import type { RpcContract } from "../../shared/board-contracts";

/*
 * The board's host shell. Components import these types and the hooks from
 * `./index.ts`, never a host package. The host client entry binds its hooks
 * before registering board surfaces; the web bundle supplies its own shell.
 */

/** The theme colours the board paints with. Hosts supply at least these. */
export interface BoardTheme {
  readonly colors: {
    readonly surface0: string;
    readonly surface1: string;
    readonly surface2: string;
    readonly surfaceNavigation?: string;
    readonly surfaceHover?: string;
    readonly surfaceSelected?: string;
    readonly border: string;
    readonly foreground: string;
    readonly foregroundMuted: string;
    readonly foregroundLabel?: string;
    readonly accent: string;
    readonly accentForeground: string;
    readonly statusSuccess: string;
    readonly statusWarning: string;
    readonly statusDanger: string;
  };
}

export interface BoardLayout {
  readonly compact: boolean;
}

/** Host navigation the board uses. Absent on hosts that have no such screens; hide the affordance then. */
export interface BoardNavigation {
  openAgent(input: { agentId: string }): void;
  openWorkspace(input: { workspaceId: string }): void;
}

/** Props every board surface (the main view and the settings screen) receives. */
export interface BoardSurfaceProps {
  readonly theme: BoardTheme;
  readonly layout: BoardLayout;
  readonly navigation?: BoardNavigation;
}

export type BoardWorkspacePanelProps = BoardSurfaceProps & {
  readonly context: "workspace";
  readonly workspaceId: string;
};

export interface BoardIconProps {
  readonly name: string;
  readonly size?: number;
  readonly color?: string;
}

export type BoardRpc = <Input extends ZodType, Output extends ZodType>(
  contract: RpcContract<Input, Output>,
) => (input: ZodInput<Input>) => Promise<ZodOutput<Output>>;

/** The hooks and the icon the components render with. */
export interface BoardShell {
  useRpc: BoardRpc;
  Icon: ComponentType<BoardIconProps>;
}
