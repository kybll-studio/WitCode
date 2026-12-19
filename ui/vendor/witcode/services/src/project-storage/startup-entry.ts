export {
  prepareTasksIndexStorage,
  verifyTasksIndexStorageIntegrity,
} from "#src/project-storage/startup.js";
export { hasTasksIndexWalFrames } from "#src/project-storage/startup-integrity.js";
export { markTasksStoragePrepared } from "#src/session/tasksDatabase/prepared.js";
export { getTasksIndexDatabasePath } from "#src/paths.js";
export { resolveDefaultWitCodeAgentCommand } from "#src/agent/agentProcessManager.js";
export { resolveWitCodeAgentSpawnCwd } from "#src/agent/agentSpawnCwd.js";

export {
  createSettingService,
  verifyConfiguredDataDirectoryMigrationOnStartup,
} from "#src/setting/settingService.js";
