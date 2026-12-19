import {
  WITCODE_AGENT_PROVIDER,
  WITCODE_COMMAND_AGENT_SOURCES,
  type WitCodeProvider,
  type CommandAgentSource,
} from "@witcode/shared";

export const COMMAND_AGENT_SOURCES = [
  ...WITCODE_COMMAND_AGENT_SOURCES,
] as const satisfies readonly CommandAgentSource[];

export const COMMAND_AGENT_SOURCE_META: Record<
  CommandAgentSource,
  {
    labelId: string;
    provider: WitCodeProvider;
    pathHint: string;
  }
> = {
  witcodeAgent: {
    labelId: "settings.commands.source.witcodeAgent",
    pathHint: "~/.witcode/commands",
    provider: WITCODE_AGENT_PROVIDER,
  },
};
