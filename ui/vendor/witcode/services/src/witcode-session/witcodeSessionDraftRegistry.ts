import type { WitCodeSessionStateSnapshot } from "@witcode/shared";
import type {
  WitCodeSessionWorkspaceTarget,
  WitCodeTaskTarget,
} from "#src/witcode-session/witcodeSession.js";

function getWorkspaceKey(target: WitCodeSessionWorkspaceTarget): string {
  return target.workspaceIdentity?.trim() || target.workspacePath;
}

function getSessionScopedKey(target: WitCodeTaskTarget): string {
  return `${getWorkspaceKey(target)}\0${target.sessionId}`;
}

export function createWitCodeDeferredDraftRegistry() {
  const sessionKeys = new Set<string>();

  return {
    remember(params: WitCodeSessionWorkspaceTarget, snapshot: WitCodeSessionStateSnapshot): void {
      sessionKeys.add(
        getSessionScopedKey({
          workspacePath: snapshot.session.workspace.workspacePath,
          workspaceIdentity:
            snapshot.session.workspace.workspaceIdentity ?? params.workspaceIdentity,
          sessionId: snapshot.session.sessionId,
        }),
      );
    },

    has(target: WitCodeTaskTarget): boolean {
      return sessionKeys.has(getSessionScopedKey(target));
    },

    forget(target: WitCodeTaskTarget): void {
      sessionKeys.delete(getSessionScopedKey(target));
    },
  };
}
