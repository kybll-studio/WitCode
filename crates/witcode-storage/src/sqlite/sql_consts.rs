// @generated from WitCode v4.2.0 reference sources (read-only extraction).
// Historical SQL is frozen checksum input: do not edit by hand.

#![allow(clippy::all)]

/// 0001 TASK_INDEX_SCHEMA
pub const TASK_INDEX_SCHEMA: &str = r####"
      CREATE TABLE IF NOT EXISTS tasks (
        workspace_key TEXT NOT NULL,
        workspace_path TEXT NOT NULL,
        workspace_identity TEXT,
        task_id TEXT NOT NULL,
        title TEXT NOT NULL DEFAULT '',
        task_status TEXT,
        provider TEXT,
        mode TEXT NOT NULL DEFAULT 'build',
        model TEXT,
        migration_source TEXT,
        forked_from_task_id TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        unread_at INTEGER,
        last_unread_at INTEGER NOT NULL DEFAULT 0,
        pinned INTEGER NOT NULL DEFAULT 0,
        archived INTEGER NOT NULL DEFAULT 0,
        deleted INTEGER NOT NULL DEFAULT 0,
        title_overridden INTEGER NOT NULL DEFAULT 0,
        meta_json TEXT NOT NULL DEFAULT '{}',
        PRIMARY KEY (workspace_key, task_id)
      );

      CREATE INDEX IF NOT EXISTS idx_tasks_workspace_archived_updated
      ON tasks (workspace_key, archived, updated_at DESC)
      WHERE deleted = 0;

      CREATE INDEX IF NOT EXISTS idx_tasks_workspace_pinned_updated
      ON tasks (workspace_key, pinned, updated_at DESC)
      WHERE deleted = 0;

      CREATE TABLE IF NOT EXISTS task_groups (
        group_id TEXT PRIMARY KEY,
        title TEXT NOT NULL,
        color TEXT NOT NULL DEFAULT 'gray',
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );

      CREATE TABLE IF NOT EXISTS task_group_members (
        group_id TEXT NOT NULL,
        workspace_key TEXT NOT NULL,
        workspace_path TEXT NOT NULL,
        workspace_identity TEXT,
        task_id TEXT NOT NULL,
        sort_order INTEGER,
        added_at INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (workspace_key, task_id),
        FOREIGN KEY (group_id) REFERENCES task_groups(group_id) ON DELETE CASCADE
      );

      CREATE TABLE IF NOT EXISTS task_group_view_node_orders (
        node_type TEXT NOT NULL,
        node_key TEXT NOT NULL,
        sort_order INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (node_type, node_key)
      );

      CREATE TABLE IF NOT EXISTS task_group_workspace_bootstraps (
        workspace_key TEXT PRIMARY KEY,
        group_id TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_task_group_members_group_order
      ON task_group_members (group_id, sort_order, added_at);

      CREATE INDEX IF NOT EXISTS idx_task_group_view_node_orders_order
      ON task_group_view_node_orders (sort_order, created_at);
    "####;
/// 0001 AUTOMATION_SCHEMA
pub const AUTOMATION_SCHEMA: &str = r####"
      CREATE TABLE IF NOT EXISTS automations (
        automation_id TEXT PRIMARY KEY,
        title TEXT NOT NULL DEFAULT '',
        cron_expr TEXT NOT NULL,
        prompt TEXT NOT NULL,
        model TEXT,
        provider TEXT,
        mode TEXT,
        thought_level TEXT,
        model_selection TEXT,
        workspace_key TEXT NOT NULL,
        workspace_path TEXT NOT NULL,
        workspace_identity TEXT,
        target_task_id TEXT,
        bot_delivery_target TEXT,
        location_kind TEXT NOT NULL DEFAULT 'local',
        recurring INTEGER NOT NULL DEFAULT 1,
        max_runs INTEGER,
        end_at INTEGER,
        schedule_rule TEXT,
        schedule_edited_by_user INTEGER NOT NULL DEFAULT 0,
        run_count INTEGER NOT NULL DEFAULT 0,
        scheduled_run_count INTEGER NOT NULL DEFAULT 0,
        enabled INTEGER NOT NULL DEFAULT 1,
        lifecycle_status TEXT NOT NULL DEFAULT 'active',
        next_run_at INTEGER,
        last_run_at INTEGER,
        running INTEGER NOT NULL DEFAULT 0,
        claimed_at INTEGER,
        dispatch_status TEXT NOT NULL DEFAULT 'idle',
        dispatch_attempts INTEGER NOT NULL DEFAULT 0,
        retry_at INTEGER,
        last_error TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_automations_due
      ON automations (enabled, next_run_at);

      CREATE INDEX IF NOT EXISTS idx_automations_retry
      ON automations (enabled, retry_at);

      CREATE INDEX IF NOT EXISTS idx_automations_workspace
      ON automations (workspace_key);

      CREATE TABLE IF NOT EXISTS automation_runs (
        run_id TEXT PRIMARY KEY,
        automation_id TEXT NOT NULL,
        workspace_key TEXT NOT NULL,
        scheduled_at INTEGER,
        trigger TEXT NOT NULL DEFAULT 'schedule',
        model_selection TEXT,
        dispatch_status TEXT NOT NULL DEFAULT 'claimed',
        outcome TEXT,
        session_id TEXT,
        error TEXT,
        attempts INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_automation_runs_by_automation
      ON automation_runs (automation_id, created_at DESC);
    "####;
/// 0001 OFF_PEAK_SCHEMA
pub const OFF_PEAK_SCHEMA: &str = r####"
      CREATE TABLE IF NOT EXISTS off_peak_tasks (
        off_peak_task_id   TEXT PRIMARY KEY,
        server_ticket_id   TEXT,
        title              TEXT NOT NULL DEFAULT '',
        conversation_id    TEXT,
        session_id         TEXT,
        prompt             TEXT NOT NULL,
        permission_mode    TEXT NOT NULL,
        model              TEXT,
        thought_level      TEXT,
        model_selection    TEXT,
        workspace_key      TEXT NOT NULL,
        workspace_path     TEXT NOT NULL,
        workspace_identity TEXT,
        status             TEXT NOT NULL,
        queued_at          INTEGER NOT NULL,
        started_at         INTEGER,
        ended_at           INTEGER,
        failure_reason     TEXT,
        files_changed      INTEGER,
        settled_at         INTEGER,
        history_deleted_at INTEGER,
        registered_at      INTEGER,
        schedulable        INTEGER NOT NULL DEFAULT 0,
        queue_position     INTEGER,
        next_poll_at       INTEGER,
        claim_running      INTEGER NOT NULL DEFAULT 0,
        claimed_at         INTEGER,
        attempt_count      INTEGER NOT NULL DEFAULT 0,
        last_error         TEXT,
        created_at         INTEGER NOT NULL,
        updated_at         INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_off_peak_pick
      ON off_peak_tasks (status, queued_at);

      CREATE INDEX IF NOT EXISTS idx_off_peak_ws
      ON off_peak_tasks (workspace_key, status);
    "####;
/// 0001 indexes
pub const TASK_INDEXES_SQL: &str = r####"
  CREATE INDEX IF NOT EXISTS idx_tasks_cron_automation ON tasks(cron_automation_id, updated_at DESC)
    WHERE cron_automation_id IS NOT NULL AND deleted=0;
  CREATE INDEX IF NOT EXISTS idx_tasks_off_peak_task ON tasks(off_peak_task_id, updated_at DESC)
    WHERE off_peak_task_id IS NOT NULL AND deleted=0;
  CREATE INDEX IF NOT EXISTS idx_automations_target_task ON automations(target_task_id) WHERE target_task_id IS NOT NULL;
"####;
/// 0001 bound index
pub const TASK_OFF_PEAK_BOUND_INDEX_SQL: &str = r####"CREATE UNIQUE INDEX IF NOT EXISTS idx_off_peak_bound_active ON off_peak_tasks(workspace_key,session_id) WHERE session_id IS NOT NULL AND status NOT IN ('completed','failed','cancelled')"####;
pub const TASK_0003_OFFICIAL_GLM_SQL: &str = r####"
UPDATE automations
SET model_selection = json_set(model_selection, '$.modelId',
  CASE lower(json_extract(model_selection, '$.modelId'))
    WHEN 'glm-5.3' THEN 'GLM-5.3'
    WHEN 'glm-5.3-flash' THEN 'GLM-5.3-Flash'
    WHEN 'glm-5v-turbo' THEN 'GLM-5V-Turbo'
    WHEN 'glm-5.2' THEN 'GLM-5.2'
    WHEN 'glm-5.1' THEN 'GLM-5.1'
    WHEN 'glm-5.1-highspeed' THEN 'GLM-5.1-Highspeed'
    WHEN 'glm-5' THEN 'GLM-5'
    WHEN 'glm-5-turbo' THEN 'GLM-5-Turbo'
    WHEN 'glm-4.7' THEN 'GLM-4.7'
    WHEN 'glm-4.7-flashx' THEN 'GLM-4.7-FlashX'
    WHEN 'glm-4.7-flash' THEN 'GLM-4.7-Flash'
    WHEN 'glm-4.6' THEN 'GLM-4.6'
    WHEN 'glm-4.5-air' THEN 'GLM-4.5-Air'
    WHEN 'glm-4.5' THEN 'GLM-4.5'
    WHEN 'glm-4.6v' THEN 'GLM-4.6V'
    WHEN 'glm-4.6v-flash' THEN 'GLM-4.6V-Flash'
    WHEN 'glm-4.6v-flashx' THEN 'GLM-4.6V-FlashX'
    WHEN 'glm-4.1v-thinking-flashx' THEN 'GLM-4.1V-Thinking-FlashX'
    WHEN 'glm-4.1v-thinking-flash' THEN 'GLM-4.1V-Thinking-Flash'
    WHEN 'glm-4-flashx-250414' THEN 'GLM-4-FlashX-250414'
    WHEN 'glm-4-flash-250414' THEN 'GLM-4-Flash-250414'
    WHEN 'glm-4v-flash' THEN 'GLM-4V-Flash'
    ELSE json_extract(model_selection, '$.modelId')
  END)
WHERE CASE WHEN json_valid(model_selection) THEN
  json_extract(model_selection, '$.providerId') IN ('account:zai-start-plan', 'account:bigmodel-start-plan', 'account:zai-individual-coding-plan', 'account:bigmodel-individual-coding-plan', 'account:zai-team-coding-plan', 'account:bigmodel-team-coding-plan')
  AND lower(json_extract(model_selection, '$.modelId')) IN ('glm-5.3', 'glm-5.3-flash', 'glm-5v-turbo', 'glm-5.2', 'glm-5.1', 'glm-5.1-highspeed', 'glm-5', 'glm-5-turbo', 'glm-4.7', 'glm-4.7-flashx', 'glm-4.7-flash', 'glm-4.6', 'glm-4.5-air', 'glm-4.5', 'glm-4.6v', 'glm-4.6v-flash', 'glm-4.6v-flashx', 'glm-4.1v-thinking-flashx', 'glm-4.1v-thinking-flash', 'glm-4-flashx-250414', 'glm-4-flash-250414', 'glm-4v-flash')
  ELSE 0 END;
"####;
pub const TASK_0006_TASK_GROUP_ADMISSIONS_SQL: &str = r####"
CREATE TABLE IF NOT EXISTS task_group_admissions (
  workspace_key TEXT NOT NULL,
  task_id TEXT NOT NULL,
  system_kind TEXT,
  user_organized INTEGER NOT NULL DEFAULT 0,
  creation_id TEXT,
  PRIMARY KEY (workspace_key, task_id)
);"####;
pub const TASK_COLUMNS_JSON: &str = r####"[["tasks","title_overridden","INTEGER NOT NULL DEFAULT 0"],["tasks","last_unread_at","INTEGER NOT NULL DEFAULT 0"],["tasks","searchable_text","TEXT NOT NULL DEFAULT ''"],["tasks","cron_automation_id","TEXT"],["tasks","off_peak_task_id","TEXT"],["automations","target_task_id","TEXT"],["automations","bot_delivery_target","TEXT"],["automations","mode","TEXT"],["automations","end_at","INTEGER"],["automations","schedule_rule","TEXT"],["automations","schedule_edited_by_user","INTEGER NOT NULL DEFAULT 0"],["automations","thought_level","TEXT"],["automations","model_selection","TEXT"],["automations","scheduled_run_count","INTEGER NOT NULL DEFAULT 0"],["automation_runs","model_selection","TEXT"],["off_peak_tasks","thought_level","TEXT"],["off_peak_tasks","model_selection","TEXT"],["off_peak_tasks","history_deleted_at","INTEGER"]]"####;
pub const TASK_0007_TASK_PURGE_SQL: &str = r####"
      CREATE TABLE task_purge (
        workspace_key TEXT NOT NULL, task_id TEXT NOT NULL,
        state TEXT NOT NULL CHECK(state IN ('pending','deleted')),
        PRIMARY KEY(workspace_key,task_id)
      );
      CREATE TRIGGER task_purge_restore_guard BEFORE UPDATE OF archived ON tasks
      WHEN new.archived=0 AND EXISTS(SELECT 1 FROM task_purge WHERE workspace_key=new.workspace_key AND task_id=new.task_id)
      BEGIN SELECT RAISE(ABORT, 'task.permanent-deletion-pending'); END;
      CREATE TRIGGER task_purge_insert_guard BEFORE INSERT ON tasks
      WHEN EXISTS(SELECT 1 FROM task_purge WHERE workspace_key=new.workspace_key AND task_id=new.task_id AND state='deleted')
      BEGIN SELECT RAISE(ABORT, 'task.permanently-deleted'); END;
    "####;
pub const CONTROLLER_REMOTE_SCHEMA_SQL: &str = r####"
    CREATE TABLE IF NOT EXISTS controller_remote_identity_migrations (
      migration_id TEXT PRIMARY KEY,
      old_workspace_key TEXT NOT NULL,
      new_workspace_key TEXT NOT NULL,
      status TEXT NOT NULL CHECK(status IN ('running', 'completed', 'failed')),
      before_json TEXT NOT NULL,
      after_json TEXT NOT NULL,
      error TEXT,
      created_at INTEGER NOT NULL,
      updated_at INTEGER NOT NULL
    );
    SELECT migration_id, old_workspace_key, new_workspace_key, status,
      before_json, after_json, error, created_at, updated_at
      FROM controller_remote_identity_migrations WHERE 0;
  "####;
pub const SOURCE_SERVER_VERIFY_CURRENT_SCHEMA: &str = r####"
  SELECT path, canonical_key, created_at, updated_at FROM workspace_alias WHERE 0;
  SELECT migration_id, path, canonical_key, variant_keys_json, status, phase,
    task_backup_path, session_backup_path, error, created_at, updated_at,
    abandoned_at, abandoned_trigger, abandoned_activity_json, session_db_generation
    FROM workspace_migration_ledger WHERE 0;
  SELECT migration_id, path, conflict_kind, conflict_key, task_id, relative_path,
    source_key, canonical_key, reason, created_at FROM workspace_migration_conflicts WHERE 0;
"####;
pub const SOURCE_SERVER_ALIAS_AND_LEGACY_VERSION_SCHEMA: &str = r####"
      CREATE TABLE IF NOT EXISTS workspace_alias (
        path TEXT PRIMARY KEY,
        canonical_key TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS workspace_migration_schema_version (
        schema_name TEXT PRIMARY KEY,
        version INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );
    "####;
pub const SOURCE_SERVER_LEDGER_STATUS_INDEX: &str = r####"
        CREATE INDEX IF NOT EXISTS idx_workspace_migration_ledger_status_path
        ON workspace_migration_ledger(status, path);
      "####;
pub const SOURCE_SERVER_STAGED_LEDGER_AND_CONFLICT_SCHEMA: &str = r####"
      CREATE TABLE workspace_migration_ledger_v2 (
        migration_id TEXT PRIMARY KEY,
        path TEXT NOT NULL,
        canonical_key TEXT NOT NULL,
        variant_keys_json TEXT NOT NULL,
        status TEXT NOT NULL CHECK(status IN ('running', 'completed', 'failed', 'abandoned')),
        phase TEXT CHECK(phase IN ('preflight', 'backups-created', 'task-db-merged', 'session-db-merged', 'config-dirs-merged', 'alias-published', 'completed')),
        task_backup_path TEXT NOT NULL,
        session_backup_path TEXT,
        error TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        abandoned_at INTEGER,
        abandoned_trigger TEXT,
        abandoned_activity_json TEXT,
        session_db_generation TEXT
      );
      CREATE TABLE workspace_migration_conflicts_v2 (
        migration_id TEXT NOT NULL,
        path TEXT NOT NULL,
        conflict_kind TEXT NOT NULL CHECK(conflict_kind IN ('task-identity', 'config-file')),
        conflict_key TEXT NOT NULL,
        task_id TEXT,
        relative_path TEXT,
        source_key TEXT NOT NULL,
        canonical_key TEXT NOT NULL,
        reason TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        PRIMARY KEY (migration_id, conflict_kind, conflict_key, source_key)
      );
    "####;
pub const SOURCE_SERVER_PUBLISH_LEDGER_AND_CONFLICT_SCHEMA: &str = r####"
      ALTER TABLE workspace_migration_ledger_v2 RENAME TO workspace_migration_ledger;
      ALTER TABLE workspace_migration_conflicts_v2 RENAME TO workspace_migration_conflicts;
      CREATE INDEX idx_workspace_migration_ledger_status_path
      ON workspace_migration_ledger(status, path);
    "####;
pub const SOURCE_SERVER_ADD_SESSION_GENERATION_COLUMN: &str =
    r####"ALTER TABLE workspace_migration_ledger ADD COLUMN session_db_generation TEXT"####;
pub const PROJECT_SCHEMA_SQL: &str = r####"
CREATE TABLE IF NOT EXISTS hosts (
 host_id TEXT PRIMARY KEY, kind TEXT NOT NULL, target_json TEXT, membership_id TEXT,
 position INTEGER NOT NULL DEFAULT 0, last_connection_status TEXT, last_connection_error TEXT, last_opened_at INTEGER);
CREATE TABLE IF NOT EXISTS projects (
 project_id TEXT PRIMARY KEY, host_id TEXT NOT NULL REFERENCES hosts(host_id), name TEXT NOT NULL,
 name_overridden INTEGER NOT NULL DEFAULT 0, position INTEGER NOT NULL, pinned INTEGER NOT NULL DEFAULT 0,
 pinned_at INTEGER, deleted INTEGER NOT NULL DEFAULT 0, deleted_at INTEGER,
 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS project_roots (
 project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
 root_path TEXT NOT NULL, position INTEGER NOT NULL, is_primary INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(project_id,root_path));
CREATE UNIQUE INDEX IF NOT EXISTS idx_projects_host_name ON projects(host_id,name) WHERE deleted=0;
CREATE TABLE IF NOT EXISTS remote_project_entries (
 entry_id TEXT PRIMARY KEY, host_id TEXT NOT NULL REFERENCES hosts(host_id) ON DELETE CASCADE,
 remote_project_id TEXT, cached_name TEXT NOT NULL, cached_roots_json TEXT NOT NULL DEFAULT '[]',
 legacy_workspace_json TEXT, last_synced_at INTEGER, UNIQUE(host_id,remote_project_id));
"####;
pub const TASK_PROJECT_COLUMNS_JSON: &str = r####"{"host_id":"TEXT","root_path":"TEXT","project_id":"TEXT","execution_directories":"TEXT","sort_order":"INTEGER","cli_title":"TEXT","handoff_pending":"INTEGER NOT NULL DEFAULT 0","cli_title_source":"TEXT","cli_created_at":"INTEGER","cli_updated_at":"INTEGER","cli_last_outcome":"TEXT","cli_deleted":"INTEGER"}"####;
pub const DEFAULT_WORKSPACE_CANDIDATES_SQL: &str = r####"
SELECT p.project_id FROM projects p JOIN project_roots r USING(project_id)
WHERE p.host_id=? AND p.deleted=0 AND p.name_overridden=0
  AND p.updated_at=p.created_at
  AND p.created_at<=(SELECT applied_at FROM schema_migration WHERE id='0005_projects')
  AND (SELECT count(*) FROM project_roots other WHERE other.project_id=p.project_id)=1
  AND replace(r.root_path, char(92), '/') GLOB '*/.witcode/workspace/default'
"####;
pub const INITIAL_WORKSPACE_ORDER_SQL: &str =
    r####"ALTER TABLE remote_project_entries ADD COLUMN initial_position INTEGER"####;
pub const REMOTE_TASK_OWNERSHIP_MIGRATION: &str = r####"remote NULL ownership v1: exact parent first, otherwise unique active root; preserve local and assigned rows"####;
pub const PROJECT_0005_SQL: &str = r####"
CREATE TABLE IF NOT EXISTS hosts (
 host_id TEXT PRIMARY KEY, kind TEXT NOT NULL, target_json TEXT, membership_id TEXT,
 position INTEGER NOT NULL DEFAULT 0, last_connection_status TEXT, last_connection_error TEXT, last_opened_at INTEGER);
CREATE TABLE IF NOT EXISTS projects (
 project_id TEXT PRIMARY KEY, host_id TEXT NOT NULL REFERENCES hosts(host_id), name TEXT NOT NULL,
 name_overridden INTEGER NOT NULL DEFAULT 0, position INTEGER NOT NULL, pinned INTEGER NOT NULL DEFAULT 0,
 pinned_at INTEGER, deleted INTEGER NOT NULL DEFAULT 0, deleted_at INTEGER,
 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS project_roots (
 project_id TEXT NOT NULL REFERENCES projects(project_id) ON DELETE CASCADE,
 root_path TEXT NOT NULL, position INTEGER NOT NULL, is_primary INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(project_id,root_path));
CREATE UNIQUE INDEX IF NOT EXISTS idx_projects_host_name ON projects(host_id,name) WHERE deleted=0;
CREATE TABLE IF NOT EXISTS remote_project_entries (
 entry_id TEXT PRIMARY KEY, host_id TEXT NOT NULL REFERENCES hosts(host_id) ON DELETE CASCADE,
 remote_project_id TEXT, cached_name TEXT NOT NULL, cached_roots_json TEXT NOT NULL DEFAULT '[]',
 legacy_workspace_json TEXT, last_synced_at INTEGER, UNIQUE(host_id,remote_project_id));

-- tasks columns: {"host_id":"TEXT","root_path":"TEXT","project_id":"TEXT","execution_directories":"TEXT","sort_order":"INTEGER","cli_title":"TEXT","handoff_pending":"INTEGER NOT NULL DEFAULT 0","cli_title_source":"TEXT","cli_created_at":"INTEGER","cli_updated_at":"INTEGER","cli_last_outcome":"TEXT","cli_deleted":"INTEGER"}
-- v3 workspace/group first assignment and CLI intent handoff"####;
pub const PROJECT_0006_SQL: &str = r####"
SELECT p.project_id FROM projects p JOIN project_roots r USING(project_id)
WHERE p.host_id=? AND p.deleted=0 AND p.name_overridden=0
  AND p.updated_at=p.created_at
  AND p.created_at<=(SELECT applied_at FROM schema_migration WHERE id='0005_projects')
  AND (SELECT count(*) FROM project_roots other WHERE other.project_id=p.project_id)=1
  AND replace(r.root_path, char(92), '/') GLOB '*/.witcode/workspace/default'

-- v1 clear project ownership and soft-delete the unedited system container; preserve task facts"####;
pub const PROJECT_0007_SQL: &str = r####"ALTER TABLE remote_project_entries ADD COLUMN initial_position INTEGER
-- seed mixed order only when 0005 runs in this transaction"####;
pub const PROJECT_0008_SQL: &str = r####"ALTER TABLE remote_project_entries ADD COLUMN cached_deleted INTEGER NOT NULL DEFAULT 0"####;
pub const PROJECT_0009_SQL: &str = r####"
CREATE TABLE IF NOT EXISTS session_creation_commands (
  workspace_key TEXT NOT NULL,
  client_id TEXT NOT NULL,
  command_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  PRIMARY KEY (workspace_key, client_id, command_id)
);"####;
pub const PROJECT_0010_TASK_WORKTREE_ROOT_SQL: &str = r####"
ALTER TABLE tasks ADD COLUMN worktree_root TEXT;
CREATE INDEX IF NOT EXISTS idx_tasks_host_worktree ON tasks(host_id, worktree_root) WHERE worktree_root IS NOT NULL;"####;
pub const PROJECT_0011_TASK_UNARCHIVED_AT_SQL: &str =
    r####"ALTER TABLE tasks ADD COLUMN unarchived_at INTEGER;"####;
/// 0001_base_session_store
pub const CLI_MIGRATION_0001_SQL: &str = r####"
      create table if not exists session (
        id text primary key,
        project_id text not null,
        workspace_id text,
        parent_id text,
        slug text not null,
        directory text not null,
        path text,
        title text not null,
        version text not null,
        share_url text,
        summary_additions integer,
        summary_deletions integer,
        summary_files integer,
        summary_diffs text,
        revert text,
        permission text,
        time_created integer not null,
        time_updated integer not null,
        time_compacting integer,
        time_archived integer
      );

      create index if not exists session_project_idx on session(project_id);
      create index if not exists session_workspace_idx on session(workspace_id);
      create index if not exists session_parent_idx on session(parent_id);

      create table if not exists message (
        id text primary key,
        session_id text not null references session(id) on delete cascade,
        time_created integer not null,
        time_updated integer not null,
        data text not null
      );

      create index if not exists message_session_time_created_id_idx
        on message(session_id, time_created, id);

      create table if not exists part (
        id text primary key,
        message_id text not null references message(id) on delete cascade,
        session_id text not null,
        time_created integer not null,
        time_updated integer not null,
        data text not null
      );

      create index if not exists part_message_id_id_idx on part(message_id, id);
      create index if not exists part_session_idx on part(session_id);

      create table if not exists todo (
        session_id text not null references session(id) on delete cascade,
        content text not null,
        status text not null,
        priority text not null,
        position integer not null,
        time_created integer not null,
        time_updated integer not null,
        primary key(session_id, position)
      );

      create index if not exists todo_session_idx on todo(session_id);

      create table if not exists session_entry (
        id text primary key,
        session_id text not null references session(id) on delete cascade,
        type text not null,
        time_created integer not null,
        time_updated integer not null,
        data text not null
      );

      create index if not exists session_entry_session_idx on session_entry(session_id);
      create index if not exists session_entry_session_type_idx on session_entry(session_id, type);
      create index if not exists session_entry_time_created_idx on session_entry(time_created);

      create table if not exists permission (
        project_id text primary key,
        time_created integer not null,
        time_updated integer not null,
        data text not null
      );

      create table if not exists input_history (
        id text primary key,
        project_id text not null,
        session_id text,
        text text not null,
        kind text not null,
        time_created integer not null
      );

      create index if not exists input_history_project_time_idx
        on input_history(project_id, time_created desc, id desc);
      create index if not exists input_history_time_idx
        on input_history(time_created desc, id desc);
    "####;
/// 0002_local_setting
pub const CLI_MIGRATION_0002_SQL: &str = r####"
      create table if not exists local_setting (
        scope text not null,
        scope_id text not null,
        namespace text not null,
        key text not null,
        value text not null,
        schema_version integer not null,
        time_created integer not null,
        time_updated integer not null,
        primary key(scope, scope_id, namespace, key)
      );

      create index if not exists local_setting_scope_idx
        on local_setting(scope, scope_id);

      create index if not exists local_setting_namespace_key_idx
        on local_setting(namespace, key);
    "####;
/// 0003_backfill_permission_local_setting
pub const CLI_MIGRATION_0003_SQL: &str = r####"
      insert or ignore into local_setting (
        scope,
        scope_id,
        namespace,
        key,
        value,
        schema_version,
        time_created,
        time_updated
      )
      select
        'project',
        project_id,
        'permission',
        'ruleset',
        data,
        1,
        time_created,
        time_updated
      from permission
      where data is not null;
    "####;
/// 0004_session_target
pub const CLI_MIGRATION_0004_SQL: &str = r####"
      create table if not exists session_target (
        session_id text primary key references session(id) on delete cascade,
        target_id text not null,
        objective text not null,
        status text not null check(status in ('active', 'paused', 'complete')),
        time_created integer not null,
        time_updated integer not null
      );
    "####;
/// 0005_session_target_accounting
pub const CLI_MIGRATION_0005_SQL: &str = r####"
      create table if not exists session_target_next (
        session_id text primary key references session(id) on delete cascade,
        target_id text not null,
        objective text not null,
        status text not null check(status in ('active', 'paused', 'budget_limited', 'complete')),
        token_budget integer,
        tokens_used integer not null default 0,
        time_used_seconds integer not null default 0,
        time_created integer not null,
        time_updated integer not null
      );

      insert into session_target_next (
        session_id,
        target_id,
        objective,
        status,
        token_budget,
        tokens_used,
        time_used_seconds,
        time_created,
        time_updated
      )
      select
        session_id,
        target_id,
        objective,
        status,
        null,
        0,
        0,
        time_created,
        time_updated
      from session_target;

      drop table session_target;
      alter table session_target_next rename to session_target;
    "####;
/// 0006_input_history_attachments
pub const CLI_MIGRATION_0006_SQL: &str = r####"
      alter table input_history add column attachments text;
    "####;
/// 0007_workflow_script_runtime
pub const CLI_MIGRATION_0007_SQL: &str = r####"
      alter table session add column task_type text not null default 'interactive';

      create index if not exists session_task_type_idx on session(task_type);

      create table if not exists workflow_definition (
        id text primary key,
        name text not null,
        source text not null check(source in ('builtin', 'user')),
        trusted integer not null default 0 check(trusted in (0, 1)),
        enabled integer not null default 1 check(enabled in (0, 1)),
        script_path text,
        script_hash text not null,
        meta_json text not null,
        time_created integer not null,
        time_updated integer not null
      );

      create index if not exists workflow_definition_source_idx
        on workflow_definition(source, enabled);

      create table if not exists workflow_run (
        id text primary key,
        definition_id text,
        name text not null,
        kind text not null default 'script',
        parent_session_id text references session(id) on delete set null,
        cwd text not null,
        script_path text,
        script_hash text not null,
        args_json text,
        args_hash text,
        status text not null check(status in (
          'pending',
          'running',
          'paused',
          'completed',
          'failed',
          'cancelled'
        )),
        current_phase text,
        budget_total integer,
        budget_spent integer not null default 0,
        stats_json text,
        failure_json text,
        time_created integer not null,
        time_started integer,
        time_updated integer not null,
        time_completed integer
      );

      create index if not exists workflow_run_parent_session_idx
        on workflow_run(parent_session_id);
      create index if not exists workflow_run_cwd_status_idx
        on workflow_run(cwd, status, time_updated desc);
      create index if not exists workflow_run_definition_idx
        on workflow_run(definition_id);

      create table if not exists workflow_activity (
        id text primary key,
        run_id text not null references workflow_run(id) on delete cascade,
        parent_activity_id text,
        call_index integer not null,
        call_path text not null,
        attempt integer not null default 1,
        type text not null,
        phase text,
        label text,
        input_hash text not null,
        prompt text,
        opts_json text,
        status text not null check(status in (
          'queued',
          'running',
          'completed',
          'failed',
          'skipped',
          'cancelled',
          'cached',
          'lost'
        )),
        child_session_id text references session(id) on delete set null,
        result_json text,
        error_json text,
        time_created integer not null,
        time_started integer,
        time_updated integer not null,
        time_completed integer,
        unique(run_id, call_path, attempt)
      );

      create index if not exists workflow_activity_run_status_idx
        on workflow_activity(run_id, status, call_index);
      create index if not exists workflow_activity_child_session_idx
        on workflow_activity(child_session_id);

      create table if not exists workflow_event (
        id text primary key,
        run_id text not null references workflow_run(id) on delete cascade,
        sequence integer not null,
        type text not null,
        phase text,
        activity_id text references workflow_activity(id) on delete set null,
        payload_json text,
        time_created integer not null,
        unique(run_id, sequence)
      );

      create index if not exists workflow_event_run_sequence_idx
        on workflow_event(run_id, sequence);

      create table if not exists session_task_link (
        id text primary key,
        root_workflow_run_id text references workflow_run(id) on delete cascade,
        parent_link_id text references session_task_link(id) on delete cascade,
        activity_id text references workflow_activity(id) on delete set null,
        parent_session_id text references session(id) on delete set null,
        child_session_id text not null references session(id) on delete cascade,
        role text not null,
        depth integer not null default 0,
        path text not null,
        phase text,
        label text,
        agent_type text,
        model text,
        status text not null,
        time_created integer not null,
        time_updated integer not null,
        unique(child_session_id)
      );

      create index if not exists session_task_link_root_workflow_idx
        on session_task_link(root_workflow_run_id, depth, path);
      create index if not exists session_task_link_parent_idx
        on session_task_link(parent_link_id);
      create index if not exists session_task_link_activity_idx
        on session_task_link(activity_id);
    "####;
/// 0008_workflow_definition_scope
pub const CLI_MIGRATION_0008_SQL: &str = r####"
      alter table workflow_definition
        add column scope text not null default 'explicit'
        check(scope in ('builtin', 'explicit', 'project', 'user'));
    "####;
/// 0009_session_title_metadata
pub const CLI_MIGRATION_0009_SQL: &str = r####"
      alter table session
        add column title_source text not null default 'first_input'
        check(title_source in ('default', 'first_input', 'generated', 'custom'));

      alter table session
        add column title_message_id text;

      alter table session
        add column time_title_updated integer;
    "####;
/// 0010_usage_observability
pub const CLI_MIGRATION_0010_SQL: &str = r####"
      create table if not exists model_usage (
        id text primary key,
        logical_request_id text not null,
        attempt_index integer not null default 0,
        session_id text not null references session(id) on delete cascade,
        turn_id text,
        trace_id text,
        span_id text,
        assistant_message_id text,
        parent_user_message_id text,
        query_source text not null,
        provider_id text not null,
        model_id text not null,
        variant text,
        agent text,
        mode text,
        task_type text,
        status text not null check(status in ('running', 'completed', 'error', 'cancelled')),
        started_at integer not null,
        first_token_at integer,
        completed_at integer,
        duration_ms integer,
        time_to_first_token_ms integer,
        finish_reason text,
        tool_call_count integer not null default 0,
        input_tokens integer not null default 0,
        output_tokens integer not null default 0,
        reasoning_tokens integer not null default 0,
        cache_creation_input_tokens integer not null default 0,
        cache_read_input_tokens integer not null default 0,
        provider_total_tokens integer,
        computed_total_tokens integer not null default 0,
        retry_count integer not null default 0,
        retryable integer not null default 0 check(retryable in (0, 1)),
        cancelled_by_user integer not null default 0 check(cancelled_by_user in (0, 1)),
        context_exceeded integer not null default 0 check(context_exceeded in (0, 1)),
        error_type text,
        error_code text,
        error_message text,
        raw_usage_json text,
        provider_metadata_json text
      );

      create index if not exists model_usage_started_model_idx
        on model_usage(started_at, provider_id, model_id);
      create index if not exists model_usage_session_turn_idx
        on model_usage(session_id, turn_id);
      create index if not exists model_usage_trace_idx
        on model_usage(trace_id);
      create index if not exists model_usage_query_source_idx
        on model_usage(query_source);

      create table if not exists turn_usage (
        session_id text not null references session(id) on delete cascade,
        turn_id text not null,
        trace_id text,
        user_message_id text,
        status text not null check(status in ('running', 'completed', 'error', 'cancelled')),
        started_at integer not null,
        first_model_start_at integer,
        first_token_at integer,
        completed_at integer,
        duration_ms integer,
        time_to_first_token_ms integer,
        model_request_count integer not null default 0,
        model_retry_count integer not null default 0,
        tool_call_count integer not null default 0,
        tool_error_count integer not null default 0,
        input_tokens integer not null default 0,
        output_tokens integer not null default 0,
        reasoning_tokens integer not null default 0,
        cache_creation_input_tokens integer not null default 0,
        cache_read_input_tokens integer not null default 0,
        computed_total_tokens integer not null default 0,
        retryable integer not null default 0 check(retryable in (0, 1)),
        cancelled_by_user integer not null default 0 check(cancelled_by_user in (0, 1)),
        context_exceeded integer not null default 0 check(context_exceeded in (0, 1)),
        error_type text,
        error_code text,
        primary key(session_id, turn_id)
      );

      create index if not exists turn_usage_started_idx
        on turn_usage(started_at);

      create table if not exists tool_usage (
        id text primary key,
        session_id text not null references session(id) on delete cascade,
        turn_id text,
        trace_id text,
        tool_call_id text not null,
        tool_name text not null,
        side_effect_scope text,
        read_only integer check(read_only in (0, 1)),
        destructive integer check(destructive in (0, 1)),
        approval_status text,
        status text not null check(status in ('running', 'completed', 'error', 'cancelled')),
        started_at integer not null,
        first_output_at integer,
        completed_at integer,
        duration_ms integer,
        time_to_first_output_ms integer,
        exit_code integer,
        output_bytes integer not null default 0,
        stdout_bytes integer not null default 0,
        stderr_bytes integer not null default 0,
        truncated integer not null default 0 check(truncated in (0, 1)),
        retry_count integer not null default 0,
        retryable integer not null default 0 check(retryable in (0, 1)),
        cancelled_by_user integer not null default 0 check(cancelled_by_user in (0, 1)),
        error_type text,
        error_code text,
        error_message text
      );

      create unique index if not exists tool_usage_session_tool_call_idx
        on tool_usage(session_id, tool_call_id);
      create index if not exists tool_usage_started_tool_idx
        on tool_usage(started_at, tool_name);
      create index if not exists tool_usage_session_turn_idx
        on tool_usage(session_id, turn_id);
    "####;
/// 0011_session_target_summary_title
pub const CLI_MIGRATION_0011_SQL: &str = r####"
      alter table session_target add column summary_title text;
    "####;
/// 0012_session_trace_id
pub const CLI_MIGRATION_0012_SQL: &str = r####"
      alter table session add column trace_id text;

      create index if not exists session_trace_idx on session(trace_id);
    "####;
/// 0013_session_target_active_run_accounting
pub const CLI_MIGRATION_0013_SQL: &str = r####"
      alter table session_target add column active_input_id text;
      alter table session_target add column active_run_started_at integer;
      alter table session_target add column active_run_last_seen_at integer;
    "####;
/// 0014_message_part_sequence
pub const CLI_MIGRATION_0014_SQL: &str = r####"
      alter table message add column sequence integer;
      alter table part add column sequence integer;

      with ordered_message as (
        select
          id,
          row_number() over (
            partition by session_id
            order by time_created, rowid
          ) - 1 as stable_sequence
        from message
      )
      update message
      set sequence = (
        select stable_sequence
        from ordered_message
        where ordered_message.id = message.id
      )
      where sequence is null;

      with ordered_part as (
        select
          id,
          row_number() over (
            partition by message_id
            order by time_created, rowid
          ) - 1 as stable_sequence
        from part
      )
      update part
      set sequence = (
        select stable_sequence
        from ordered_part
        where ordered_part.id = part.id
      )
      where sequence is null;

      create index if not exists message_session_sequence_idx
        on message(session_id, sequence, time_created, id);

      create index if not exists part_message_sequence_idx
        on part(message_id, sequence, time_created, id);

      create index if not exists part_session_message_sequence_idx
        on part(session_id, message_id, sequence);
    "####;
/// 0015_message_part_sequence_backfill_and_guard
pub const CLI_MIGRATION_0015_SQL: &str = r####"
      with session_max as (
        select session_id, coalesce(max(sequence), -1) as max_sequence
        from message
        group by session_id
      ),
      ordered_null_message as (
        select
          m.id as id,
          sm.max_sequence + row_number() over (
            partition by m.session_id
            order by m.time_created, m.rowid
          ) as stable_sequence
        from message m
        join session_max sm on sm.session_id = m.session_id
        where m.sequence is null
      )
      update message
      set sequence = (
        select stable_sequence
        from ordered_null_message
        where ordered_null_message.id = message.id
      )
      where sequence is null;

      with message_max as (
        select message_id, coalesce(max(sequence), -1) as max_sequence
        from part
        group by message_id
      ),
      ordered_null_part as (
        select
          p.id as id,
          mm.max_sequence + row_number() over (
            partition by p.message_id
            order by p.time_created, p.rowid
          ) as stable_sequence
        from part p
        join message_max mm on mm.message_id = p.message_id
        where p.sequence is null
      )
      update part
      set sequence = (
        select stable_sequence
        from ordered_null_part
        where ordered_null_part.id = part.id
      )
      where sequence is null;

      create trigger if not exists message_sequence_autofill
      after insert on message
      when new.sequence is null
      begin
        update message
        set sequence = (
          select coalesce(max(sequence), -1) + 1
          from message
          where session_id = new.session_id
        )
        where id = new.id;
      end;

      create trigger if not exists part_sequence_autofill
      after insert on part
      when new.sequence is null
      begin
        update part
        set sequence = (
          select coalesce(max(sequence), -1) + 1
          from part
          where message_id = new.message_id
        )
        where id = new.id;
      end;
    "####;
/// 0016_session_input_ledger
pub const CLI_MIGRATION_0016_SQL: &str = r####"
      create table if not exists session_input (
        id text primary key,
        session_id text not null references session(id) on delete cascade,
        kind text not null,
        delivery text not null check(delivery in ('guide', 'queue')),
        payload text not null,
        admitted_sequence integer not null,
        promoted_sequence integer,
        promoted_message_id text,
        status text not null check(status in ('admitted', 'promoted', 'cancelled', 'discarded')),
        status_reason text,
        time_created integer not null,
        time_updated integer not null
      );

      create index if not exists session_input_session_admitted_idx
        on session_input(session_id, admitted_sequence);
      create index if not exists session_input_session_status_idx
        on session_input(session_id, status);
    "####;
/// 0017_session_input_start_now_delivery
pub const CLI_MIGRATION_0017_SQL: &str = r####"
      alter table session_input rename to session_input_before_start_now;

      create table session_input (
        id text primary key,
        session_id text not null references session(id) on delete cascade,
        kind text not null,
        delivery text not null check(delivery in ('startNow', 'guide', 'queue')),
        payload text not null,
        admitted_sequence integer not null,
        promoted_sequence integer,
        promoted_message_id text,
        status text not null check(status in ('admitted', 'promoted', 'cancelled', 'discarded')),
        status_reason text,
        time_created integer not null,
        time_updated integer not null
      );

      insert into session_input (
        id, session_id, kind, delivery, payload, admitted_sequence,
        promoted_sequence, promoted_message_id, status, status_reason,
        time_created, time_updated
      )
      select
        id, session_id, kind, delivery, payload, admitted_sequence,
        promoted_sequence, promoted_message_id, status, status_reason,
        time_created, time_updated
      from session_input_before_start_now;

      drop table session_input_before_start_now;

      create index session_input_session_admitted_idx
        on session_input(session_id, admitted_sequence);
      create index session_input_session_status_idx
        on session_input(session_id, status);
    "####;
/// 0018_session_input_failed_status
pub const CLI_MIGRATION_0018_SQL: &str = r####"
      alter table session_input rename to session_input_before_failed_status;

      create table session_input (
        id text primary key,
        session_id text not null references session(id) on delete cascade,
        kind text not null,
        delivery text not null check(delivery in ('startNow', 'guide', 'queue')),
        payload text not null,
        admitted_sequence integer not null,
        promoted_sequence integer,
        promoted_message_id text,
        status text not null check(status in ('admitted', 'promoted', 'cancelled', 'discarded', 'failed')),
        status_reason text,
        time_created integer not null,
        time_updated integer not null
      );

      insert into session_input (
        id, session_id, kind, delivery, payload, admitted_sequence,
        promoted_sequence, promoted_message_id, status, status_reason,
        time_created, time_updated
      )
      select
        id, session_id, kind, delivery, payload, admitted_sequence,
        promoted_sequence, promoted_message_id, status, status_reason,
        time_created, time_updated
      from session_input_before_failed_status;

      drop table session_input_before_failed_status;

      create index session_input_session_admitted_idx
        on session_input(session_id, admitted_sequence);
      create index session_input_session_status_idx
        on session_input(session_id, status);
    "####;
/// 0019_dwf_journal
pub const CLI_MIGRATION_0019_SQL: &str = r####"
      create table if not exists dwf_run (
        id text primary key,
        parent_session_id text,
        cwd text,
        name text,
        script_text text,
        script_hash text,
        args_json text,
        tool_call_id text,
        resumed_from text,
        caps_max_concurrency integer not null,
        spent_tokens integer not null default 0,
        status text not null check(status in (
          'pending',
          'running',
          'completed',
          'failed',
          'cancelled'
        )),
        result_json text,
        failure_json text,
        time_created integer not null,
        time_updated integer not null
      );

      create index if not exists dwf_run_cwd_idx on dwf_run(cwd, time_updated);

      create table if not exists dwf_actor (
        id integer primary key autoincrement,
        run_id text not null references dwf_run(id) on delete cascade,
        site_id text not null,
        ordinal integer not null,
        name text,
        persona_json text,
        resolved_model text,
        session_id text,
        time_created integer not null,
        time_updated integer not null,
        unique(run_id, site_id, ordinal)
      );

      create index if not exists dwf_actor_run_idx on dwf_actor(run_id);

      create table if not exists dwf_node (
        id integer primary key autoincrement,
        run_id text not null references dwf_run(id) on delete cascade,
        site_id text not null,
        ordinal integer not null,
        kind text not null check(kind in ('ask', 'world-read', 'world-run', 'report', 'artifact')),
        actor_site_id text,
        actor_ordinal integer,
        actor_seq integer,
        input_hash text not null,
        input_json text,
        status text not null check(status in ('running', 'completed', 'failed')),
        result_json text,
        error_json text,
        stats_json text,
        message_boundary integer,
        artifact_id text,
        time_created integer not null,
        time_updated integer not null,
        unique(run_id, site_id, ordinal)
      );

      create index if not exists dwf_node_run_idx on dwf_node(run_id);
      create index if not exists dwf_node_artifact_idx on dwf_node(run_id, artifact_id);

      create table if not exists dwf_event (
        id integer primary key autoincrement,
        run_id text not null references dwf_run(id) on delete cascade,
        sequence integer not null,
        type text not null,
        payload_json text not null,
        time_created integer not null,
        unique(run_id, sequence)
      );

      create index if not exists dwf_event_artifact_idx
        on dwf_event(run_id, json_extract(payload_json, '$.artifactId'), sequence);
    "####;
/// 0020_provider_model_selection
pub const CLI_MIGRATION_0020_SQL: &str = r####"
  -- 无 entry 时沿用既有最后一个明确消息来源规则；不能越过损坏/明确空选择找更早的值。
  with ranked as (
    select message.*, row_number() over (
      partition by session_id order by sequence desc, time_created desc, rowid desc
    ) as rank
    from message
    where json_valid(data) and json_type(data) = 'object'
      and ((json_extract(data, '$.role') = 'user' and (json_type(data, '$.model') is not null or json_type(data, '$.modelSelection') is not null))
        or (json_extract(data, '$.role') = 'assistant' and (json_type(data, '$.providerID') is not null or json_type(data, '$.modelID') is not null
          or json_type(data, '$.providerId') is not null or json_type(data, '$.modelId') is not null or json_type(data, '$.reasoningLevel') is not null)))
      and not exists (select 1 from session_entry e where e.session_id = message.session_id and e.type = 'runtime/model_selection')
  ), candidates as (
    select *, case
  when json_extract(data, '$.role') = 'user' then
    case when json_type(data, '$.modelSelection') is not null
      then case when substr(json_extract(data, '$.modelSelection.providerId'), 1, 8) = 'builtin:'
        then case when (typeof(json_extract(data, '$.modelSelection.providerId')) = 'text' and length(trim(json_extract(data, '$.modelSelection.providerId'))) > 0) and (typeof(json_extract(data, '$.modelSelection.modelId')) = 'text' and length(trim(json_extract(data, '$.modelSelection.modelId'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.modelSelection.providerId'), 'modelId', json_extract(data, '$.modelSelection.modelId')),
        case when (typeof(json_extract(data, '$.modelSelection.options.reasoningLevel')) = 'text' and length(trim(json_extract(data, '$.modelSelection.options.reasoningLevel'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.modelSelection.options.reasoningLevel'))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end
        else NULL end
      else case when (typeof(json_extract(data, '$.model.providerID')) = 'text' and length(trim(json_extract(data, '$.model.providerID'))) > 0) and (typeof(json_extract(data, '$.model.modelID')) = 'text' and length(trim(json_extract(data, '$.model.modelID'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.model.providerID'), 'modelId', json_extract(data, '$.model.modelID')),
        case when (typeof(json_extract(data, '$.model.variant')) = 'text' and length(trim(json_extract(data, '$.model.variant'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.model.variant'))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end end
  else case when json_type(data, '$.providerId') is not null or json_type(data, '$.modelId') is not null or json_type(data, '$.reasoningLevel') is not null
    then case when substr(json_extract(data, '$.providerId'), 1, 8) = 'builtin:'
      then case when (typeof(json_extract(data, '$.providerId')) = 'text' and length(trim(json_extract(data, '$.providerId'))) > 0) and (typeof(json_extract(data, '$.modelId')) = 'text' and length(trim(json_extract(data, '$.modelId'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.providerId'), 'modelId', json_extract(data, '$.modelId')),
        case when (typeof(json_extract(data, '$.reasoningLevel')) = 'text' and length(trim(json_extract(data, '$.reasoningLevel'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.reasoningLevel'))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end else NULL end
    else case when (typeof(json_extract(data, '$.providerID')) = 'text' and length(trim(json_extract(data, '$.providerID'))) > 0) and (typeof(json_extract(data, '$.modelID')) = 'text' and length(trim(json_extract(data, '$.modelID'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.providerID'), 'modelId', json_extract(data, '$.modelID')),
        case when (typeof(json_extract(data, '$.variant')) = 'text' and length(trim(json_extract(data, '$.variant'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.variant'))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end end end as candidate from ranked where rank = 1
  ), migrated as (
    select *, case when (typeof(case trim(json_extract(candidate, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(candidate, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(candidate, '$.providerId')) end end) = 'text' and length(trim(case trim(json_extract(candidate, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(candidate, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(candidate, '$.providerId')) end end)) > 0) and (typeof(trim(json_extract(candidate, '$.modelId'))) = 'text' and length(trim(trim(json_extract(candidate, '$.modelId')))) > 0) then
    json_patch(
      json_patch(json_object('providerId', case trim(json_extract(candidate, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(candidate, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(candidate, '$.providerId')) end end, 'modelId', trim(json_extract(candidate, '$.modelId'))),
        case when (typeof(trim(json_extract(candidate, '$.options.reasoningLevel'))) = 'text' and length(trim(trim(json_extract(candidate, '$.options.reasoningLevel')))) > 0) then json_object('options', json_object('reasoningLevel', trim(json_extract(candidate, '$.options.reasoningLevel')))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end as normalized from candidates
  )
  insert into session_entry(id, session_id, type, time_created, time_updated, data)
    select session_id || ':runtime-model-selection', session_id, 'runtime/model_selection', time_created, time_updated,
      json_object('modelSelection', json(normalized))
    from migrated where normalized is not null
    on conflict(id) do nothing;

  update session_entry set data = json_set(data, '$.modelSelection', json(case when (typeof(case trim(json_extract(data, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(data, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(data, '$.providerId')) end end) = 'text' and length(trim(case trim(json_extract(data, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(data, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(data, '$.providerId')) end end)) > 0) and (typeof(trim(json_extract(data, '$.modelId'))) = 'text' and length(trim(trim(json_extract(data, '$.modelId')))) > 0) then
    json_patch(
      json_patch(json_object('providerId', case trim(json_extract(data, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(data, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(data, '$.providerId')) end end, 'modelId', trim(json_extract(data, '$.modelId'))),
        case when (typeof(trim(json_extract(data, '$.thoughtLevel'))) = 'text' and length(trim(trim(json_extract(data, '$.thoughtLevel')))) > 0) then json_object('options', json_object('reasoningLevel', trim(json_extract(data, '$.thoughtLevel')))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end))
    where type = 'runtime/model_selection' and json_valid(data) and json_type(data) = 'object'
      and (typeof(json_extract(data, '$.providerId')) = 'text' and length(trim(json_extract(data, '$.providerId'))) > 0) and (typeof(json_extract(data, '$.modelId')) = 'text' and length(trim(json_extract(data, '$.modelId'))) > 0) and case when (typeof(case trim(json_extract(data, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(data, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(data, '$.providerId')) end end) = 'text' and length(trim(case trim(json_extract(data, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(data, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(data, '$.providerId')) end end)) > 0) and (typeof(trim(json_extract(data, '$.modelId'))) = 'text' and length(trim(trim(json_extract(data, '$.modelId')))) > 0) then
    json_patch(
      json_patch(json_object('providerId', case trim(json_extract(data, '$.providerId'))
    when 'builtin:bigmodel' then 'bigmodel-api'
    when 'builtin:zai' then 'zai-api'
    when 'builtin:bigmodel-start-plan' then 'account:bigmodel-start-plan'
    when 'builtin:zai-start-plan' then 'account:zai-start-plan'
    when 'builtin:bigmodel-coding-plan' then 'account:bigmodel-individual-coding-plan'
    when 'builtin:zai-coding-plan' then 'account:zai-individual-coding-plan'
    else case when substr(trim(json_extract(data, '$.providerId')), 1, 8) = 'builtin:' then NULL else trim(json_extract(data, '$.providerId')) end end, 'modelId', trim(json_extract(data, '$.modelId'))),
        case when (typeof(trim(json_extract(data, '$.thoughtLevel'))) = 'text' and length(trim(trim(json_extract(data, '$.thoughtLevel')))) > 0) then json_object('options', json_object('reasoningLevel', trim(json_extract(data, '$.thoughtLevel')))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end is not null;

  -- 已发布 User 消息也可能含 modelSelection；它本身不是可覆盖的未发布新目标字段。
  update message set data = json_set(data, '$.modelSelection', json(case when (typeof(json_extract(data, '$.model.providerID')) = 'text' and length(trim(json_extract(data, '$.model.providerID'))) > 0) and (typeof(json_extract(data, '$.model.modelID')) = 'text' and length(trim(json_extract(data, '$.model.modelID'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.model.providerID'), 'modelId', json_extract(data, '$.model.modelID')),
        case when (typeof(json_extract(data, '$.model.variant')) = 'text' and length(trim(json_extract(data, '$.model.variant'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.model.variant'))) else '{}' end),
      case when typeof(NULL) = 'text' then json_object('label', NULL) else '{}' end)
    else NULL end))
    where json_valid(data) and json_type(data) = 'object' and json_extract(data, '$.role') = 'user'
      and json_type(data, '$.modelSelection') is null and json_type(data, '$.model') = 'object';

  update message set data = json_patch(data, json_patch(
      json_object('providerId', json_extract(data, '$.providerID'), 'modelId', json_extract(data, '$.modelID')),
      case when (typeof(json_extract(data, '$.variant')) = 'text' and length(trim(json_extract(data, '$.variant'))) > 0) then json_object('reasoningLevel', json_extract(data, '$.variant')) else '{}' end))
    where json_valid(data) and json_type(data) = 'object' and json_extract(data, '$.role') = 'assistant'
      and (typeof(json_extract(data, '$.providerID')) = 'text' and length(trim(json_extract(data, '$.providerID'))) > 0) and (typeof(json_extract(data, '$.modelID')) = 'text' and length(trim(json_extract(data, '$.modelID'))) > 0);

  update part set data = json_set(data, '$.fromModelSelection', json(case when (typeof(json_extract(data, '$.fromModel.providerID')) = 'text' and length(trim(json_extract(data, '$.fromModel.providerID'))) > 0) and (typeof(json_extract(data, '$.fromModel.modelID')) = 'text' and length(trim(json_extract(data, '$.fromModel.modelID'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.fromModel.providerID'), 'modelId', json_extract(data, '$.fromModel.modelID')),
        case when (typeof(json_extract(data, '$.fromModel.variant')) = 'text' and length(trim(json_extract(data, '$.fromModel.variant'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.fromModel.variant'))) else '{}' end),
      case when typeof(json_extract(data, '$.fromModel.label')) = 'text' then json_object('label', json_extract(data, '$.fromModel.label')) else '{}' end)
    else NULL end))
    where json_valid(data) and json_type(data) = 'object'
      and ((json_extract(data, '$.type') = 'timeline' and json_extract(data, '$.timelineType') = 'model_change' and 'fromModel' in ('fromModel','toModel'))
        or (json_extract(data, '$.type') = 'subtask' and 'fromModel' = 'model'))
      and json_type(data, '$.fromModel') = 'object'
      and (json_type(data, '$.fromModel.providerID') is not null or json_type(data, '$.fromModel.modelID') is not null);
  update part set data = json_set(data, '$.toModelSelection', json(case when (typeof(json_extract(data, '$.toModel.providerID')) = 'text' and length(trim(json_extract(data, '$.toModel.providerID'))) > 0) and (typeof(json_extract(data, '$.toModel.modelID')) = 'text' and length(trim(json_extract(data, '$.toModel.modelID'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.toModel.providerID'), 'modelId', json_extract(data, '$.toModel.modelID')),
        case when (typeof(json_extract(data, '$.toModel.variant')) = 'text' and length(trim(json_extract(data, '$.toModel.variant'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.toModel.variant'))) else '{}' end),
      case when typeof(json_extract(data, '$.toModel.label')) = 'text' then json_object('label', json_extract(data, '$.toModel.label')) else '{}' end)
    else NULL end))
    where json_valid(data) and json_type(data) = 'object'
      and ((json_extract(data, '$.type') = 'timeline' and json_extract(data, '$.timelineType') = 'model_change' and 'toModel' in ('fromModel','toModel'))
        or (json_extract(data, '$.type') = 'subtask' and 'toModel' = 'model'))
      and json_type(data, '$.toModel') = 'object'
      and (json_type(data, '$.toModel.providerID') is not null or json_type(data, '$.toModel.modelID') is not null);
  update part set data = json_set(data, '$.modelSelection', json(case when (typeof(json_extract(data, '$.model.providerID')) = 'text' and length(trim(json_extract(data, '$.model.providerID'))) > 0) and (typeof(json_extract(data, '$.model.modelID')) = 'text' and length(trim(json_extract(data, '$.model.modelID'))) > 0) then
    json_patch(
      json_patch(json_object('providerId', json_extract(data, '$.model.providerID'), 'modelId', json_extract(data, '$.model.modelID')),
        case when (typeof(json_extract(data, '$.model.variant')) = 'text' and length(trim(json_extract(data, '$.model.variant'))) > 0) then json_object('options', json_object('reasoningLevel', json_extract(data, '$.model.variant'))) else '{}' end),
      case when typeof(json_extract(data, '$.model.label')) = 'text' then json_object('label', json_extract(data, '$.model.label')) else '{}' end)
    else NULL end))
    where json_valid(data) and json_type(data) = 'object'
      and ((json_extract(data, '$.type') = 'timeline' and json_extract(data, '$.timelineType') = 'model_change' and 'model' in ('fromModel','toModel'))
        or (json_extract(data, '$.type') = 'subtask' and 'model' = 'model'))
      and json_type(data, '$.model') = 'object'
      and (json_type(data, '$.model.providerID') is not null or json_type(data, '$.model.modelID') is not null);
"####;
/// 0021_official_glm_selection
pub const CLI_MIGRATION_0021_SQL: &str = r####"
UPDATE session_entry
SET data = json_set(data, '$.modelSelection.modelId',
  CASE lower(json_extract(data, '$.modelSelection.modelId'))
    WHEN 'glm-5.3' THEN 'GLM-5.3'
    WHEN 'glm-5.3-flash' THEN 'GLM-5.3-Flash'
    WHEN 'glm-5v-turbo' THEN 'GLM-5V-Turbo'
    WHEN 'glm-5.2' THEN 'GLM-5.2'
    WHEN 'glm-5.1' THEN 'GLM-5.1'
    WHEN 'glm-5.1-highspeed' THEN 'GLM-5.1-Highspeed'
    WHEN 'glm-5' THEN 'GLM-5'
    WHEN 'glm-5-turbo' THEN 'GLM-5-Turbo'
    WHEN 'glm-4.7' THEN 'GLM-4.7'
    WHEN 'glm-4.7-flashx' THEN 'GLM-4.7-FlashX'
    WHEN 'glm-4.7-flash' THEN 'GLM-4.7-Flash'
    WHEN 'glm-4.6' THEN 'GLM-4.6'
    WHEN 'glm-4.5-air' THEN 'GLM-4.5-Air'
    WHEN 'glm-4.5' THEN 'GLM-4.5'
    WHEN 'glm-4.6v' THEN 'GLM-4.6V'
    WHEN 'glm-4.6v-flash' THEN 'GLM-4.6V-Flash'
    WHEN 'glm-4.6v-flashx' THEN 'GLM-4.6V-FlashX'
    WHEN 'glm-4.1v-thinking-flashx' THEN 'GLM-4.1V-Thinking-FlashX'
    WHEN 'glm-4.1v-thinking-flash' THEN 'GLM-4.1V-Thinking-Flash'
    WHEN 'glm-4-flashx-250414' THEN 'GLM-4-FlashX-250414'
    WHEN 'glm-4-flash-250414' THEN 'GLM-4-Flash-250414'
    WHEN 'glm-4v-flash' THEN 'GLM-4V-Flash'
    ELSE json_extract(data, '$.modelSelection.modelId')
  END)
WHERE type = 'runtime/model_selection' AND CASE WHEN json_valid(data) THEN
  json_extract(data, '$.modelSelection.providerId') IN ('account:zai-start-plan', 'account:bigmodel-start-plan', 'account:zai-individual-coding-plan', 'account:bigmodel-individual-coding-plan', 'account:zai-team-coding-plan', 'account:bigmodel-team-coding-plan')
  AND lower(json_extract(data, '$.modelSelection.modelId')) IN ('glm-5.3', 'glm-5.3-flash', 'glm-5v-turbo', 'glm-5.2', 'glm-5.1', 'glm-5.1-highspeed', 'glm-5', 'glm-5-turbo', 'glm-4.7', 'glm-4.7-flashx', 'glm-4.7-flash', 'glm-4.6', 'glm-4.5-air', 'glm-4.5', 'glm-4.6v', 'glm-4.6v-flash', 'glm-4.6v-flashx', 'glm-4.1v-thinking-flashx', 'glm-4.1v-thinking-flash', 'glm-4-flashx-250414', 'glm-4-flash-250414', 'glm-4v-flash')
  ELSE 0 END;
"####;
/// 0022_backfilled_session_reasoning
pub const CLI_MIGRATION_0022_SQL: &str = r####"
WITH last_user AS (
  SELECT session_id, data, row_number() OVER (
    PARTITION BY session_id ORDER BY sequence DESC, time_created DESC, rowid DESC
  ) AS rank
  FROM message
  WHERE CASE WHEN json_valid(data) THEN json_extract(data, '$.role') = 'user' ELSE 0 END
), normalized_user AS (
  SELECT session_id,
    CASE trim(json_extract(data, '$.modelSelection.providerId'))
      WHEN 'builtin:bigmodel' THEN 'bigmodel-api'
      WHEN 'builtin:zai' THEN 'zai-api'
      WHEN 'builtin:bigmodel-start-plan' THEN 'account:bigmodel-start-plan'
      WHEN 'builtin:zai-start-plan' THEN 'account:zai-start-plan'
      WHEN 'builtin:bigmodel-coding-plan' THEN 'account:bigmodel-individual-coding-plan'
      WHEN 'builtin:zai-coding-plan' THEN 'account:zai-individual-coding-plan'
      ELSE CASE WHEN substr(trim(json_extract(data, '$.modelSelection.providerId')), 1, 8) = 'builtin:'
        THEN NULL ELSE trim(json_extract(data, '$.modelSelection.providerId')) END
    END AS provider_id,
    trim(json_extract(data, '$.modelSelection.modelId')) AS model_id,
    json_extract(data, '$.modelSelection.options.reasoningLevel') AS level
  FROM last_user
  WHERE rank = 1
    AND json_type(data, '$.modelSelection.providerId') = 'text'
    AND json_type(data, '$.modelSelection.modelId') = 'text'
    AND json_type(data, '$.modelSelection.options.reasoningLevel') = 'text'
    AND length(trim(json_extract(data, '$.modelSelection.options.reasoningLevel'))) > 0
), canonical_user AS (
  SELECT session_id, provider_id, level,
    CASE WHEN provider_id IN ('account:zai-start-plan', 'account:bigmodel-start-plan', 'account:zai-individual-coding-plan', 'account:bigmodel-individual-coding-plan', 'account:zai-team-coding-plan', 'account:bigmodel-team-coding-plan')
      THEN CASE lower(model_id)
        WHEN 'glm-5.3' THEN 'GLM-5.3'
        WHEN 'glm-5.3-flash' THEN 'GLM-5.3-Flash'
        WHEN 'glm-5v-turbo' THEN 'GLM-5V-Turbo'
        WHEN 'glm-5.2' THEN 'GLM-5.2'
        WHEN 'glm-5.1' THEN 'GLM-5.1'
        WHEN 'glm-5.1-highspeed' THEN 'GLM-5.1-Highspeed'
        WHEN 'glm-5' THEN 'GLM-5'
        WHEN 'glm-5-turbo' THEN 'GLM-5-Turbo'
        WHEN 'glm-4.7' THEN 'GLM-4.7'
        WHEN 'glm-4.7-flashx' THEN 'GLM-4.7-FlashX'
        WHEN 'glm-4.7-flash' THEN 'GLM-4.7-Flash'
        WHEN 'glm-4.6' THEN 'GLM-4.6'
        WHEN 'glm-4.5-air' THEN 'GLM-4.5-Air'
        WHEN 'glm-4.5' THEN 'GLM-4.5'
        WHEN 'glm-4.6v' THEN 'GLM-4.6V'
        WHEN 'glm-4.6v-flash' THEN 'GLM-4.6V-Flash'
        WHEN 'glm-4.6v-flashx' THEN 'GLM-4.6V-FlashX'
        WHEN 'glm-4.1v-thinking-flashx' THEN 'GLM-4.1V-Thinking-FlashX'
        WHEN 'glm-4.1v-thinking-flash' THEN 'GLM-4.1V-Thinking-Flash'
        WHEN 'glm-4-flashx-250414' THEN 'GLM-4-FlashX-250414'
        WHEN 'glm-4-flash-250414' THEN 'GLM-4-Flash-250414'
        WHEN 'glm-4v-flash' THEN 'GLM-4V-Flash'
        ELSE model_id END
      ELSE model_id END AS model_id
  FROM normalized_user
), untouched_entries AS (
  SELECT e.id, CASE WHEN json_valid(e.data) THEN e.data ELSE '{}' END AS data, e.session_id
  FROM session_entry e
  JOIN session s ON s.id = e.session_id
  JOIN schema_migration m ON m.id = '0020_provider_model_selection'
  WHERE e.type = 'runtime/model_selection'
    AND e.id = e.session_id || ':runtime-model-selection'
    AND e.time_updated <= m.time_applied AND s.time_updated <= m.time_applied
), repairs AS (
  SELECT e.id, u.level
  FROM untouched_entries e JOIN canonical_user u ON u.session_id = e.session_id
  WHERE json_type(e.data, '$.providerId') IS NULL
    AND json_type(e.data, '$.modelId') IS NULL
    AND json_type(e.data, '$.thoughtLevel') IS NULL
    AND json_type(e.data, '$.modelSelection.options') IS NULL
    AND json_type(e.data, '$.modelSelection.providerId') = 'text'
    AND json_type(e.data, '$.modelSelection.modelId') = 'text'
    AND length(u.provider_id) > 0 AND length(u.model_id) > 0
    AND json_extract(e.data, '$.modelSelection.providerId') = u.provider_id
    AND json_extract(e.data, '$.modelSelection.modelId') = u.model_id
)
UPDATE session_entry AS e
SET data = json_set(data, '$.modelSelection.options.reasoningLevel',
  (SELECT level FROM repairs WHERE repairs.id = e.id))
WHERE id IN (SELECT id FROM repairs);
"####;
/// 0023_session_soft_delete_outcome
pub const CLI_MIGRATION_0023_SQL: &str = r####"
      alter table session add column time_deleted integer;
      alter table session add column last_outcome text;
    "####;
/// 0024_session_database_identity
pub const CLI_MIGRATION_0024_SQL: &str = r####"
    CREATE TABLE IF NOT EXISTS witcode_database_identity (
      scope TEXT PRIMARY KEY,
      identity TEXT NOT NULL
    );
    SELECT scope, identity FROM witcode_database_identity WHERE 0;
  "####;
/// 0025_session_permanent_deletion
pub const CLI_MIGRATION_0025_SQL: &str = r####"
      create table session_purge (
        session_id text primary key,
        root_id text not null,
        operation_id text not null,
        retained_artifacts text not null,
        workspace_path text not null,
        workspace_identity text,
        state text not null check(state in ('deleting', 'deleted'))
      );
      create index session_purge_root_idx on session_purge(root_id);
      create table session_runtime_presence (
        session_id text not null,
        owner_id text not null,
        process_id integer not null,
        primary key(session_id, owner_id)
      );
      create trigger session_purge_insert_guard before insert on session
      when exists(select 1 from session_purge where session_id=new.id)
      begin select raise(abort, 'session-data.deleting'); end;
      create trigger session_purge_child_guard before insert on session
      when exists(select 1 from session_purge where session_id=new.parent_id)
      begin select raise(abort, 'session-data.deleting'); end;
      create trigger session_purge_update_guard before update on session
      when exists(select 1 from session_purge where session_id=new.id or (new.parent_id is not old.parent_id and session_id=new.parent_id))
      begin select raise(abort, 'session-data.deleting'); end;
      
        create trigger session_purge_link_insert before insert on session_task_link
        when  exists(select 1 from session_purge where session_id=new.parent_session_id or session_id=new.child_session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_link_update before update on session_task_link
        when (new.parent_session_id is not old.parent_session_id or new.child_session_id is not old.child_session_id) and new.parent_session_id is not null and exists(select 1 from session_purge where session_id=new.parent_session_id or session_id=new.child_session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      
      create trigger session_purge_runtime_guard before insert on session_runtime_presence
      when exists(select 1 from session_purge where session_id=new.session_id)
      begin select raise(abort, 'session-data.deleting'); end;
      
        create trigger session_purge_message_insert before insert on message
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_message_update before update on message
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_part_insert before insert on part
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_part_update before update on part
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_session_input_insert before insert on session_input
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_session_input_update before update on session_input
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_session_entry_insert before insert on session_entry
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_session_entry_update before update on session_entry
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_todo_insert before insert on todo
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_todo_update before update on todo
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_model_usage_insert before insert on model_usage
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_model_usage_update before update on model_usage
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_session_target_insert before insert on session_target
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_session_target_update before update on session_target
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_turn_usage_insert before insert on turn_usage
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_turn_usage_update before update on turn_usage
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_tool_usage_insert before insert on tool_usage
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_tool_usage_update before update on tool_usage
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_input_history_insert before insert on input_history
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_input_history_update before update on input_history
        when exists(select 1 from session_purge where session_id=new.session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      
      
        create trigger session_purge_owner_dwf_run_insert before insert on dwf_run
        when new.parent_session_id is not null and exists(select 1 from session_purge where session_id=new.parent_session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_owner_dwf_run_update before update on dwf_run
        when new.parent_session_id is not null and exists(select 1 from session_purge where session_id=new.parent_session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_owner_workflow_run_insert before insert on workflow_run
        when new.parent_session_id is not null and exists(select 1 from session_purge where session_id=new.parent_session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_owner_workflow_run_update before update on workflow_run
        when new.parent_session_id is not null and exists(select 1 from session_purge where session_id=new.parent_session_id)
        begin select raise(abort, 'session-data.deleting'); end;
      
      
        create trigger session_purge_reference_dwf_run_args_json_insert before insert on dwf_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.args_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_run_args_json_update before update of args_json on dwf_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.args_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_run_result_json_insert before insert on dwf_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.result_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_run_result_json_update before update of result_json on dwf_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.result_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_run_failure_json_insert before insert on dwf_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.failure_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_run_failure_json_update before update of failure_json on dwf_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.failure_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_run_args_json_insert before insert on workflow_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.args_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_run_args_json_update before update of args_json on workflow_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.args_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_run_stats_json_insert before insert on workflow_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.stats_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_run_stats_json_update before update of stats_json on workflow_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.stats_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_run_failure_json_insert before insert on workflow_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.failure_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_run_failure_json_update before update of failure_json on workflow_run
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.failure_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_node_input_json_insert before insert on dwf_node
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.input_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_node_input_json_update before update of input_json on dwf_node
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.input_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_node_result_json_insert before insert on dwf_node
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.result_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_node_result_json_update before update of result_json on dwf_node
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.result_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_node_error_json_insert before insert on dwf_node
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.error_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_node_error_json_update before update of error_json on dwf_node
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.error_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_event_payload_json_insert before insert on dwf_event
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.payload_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_event_payload_json_update before update of payload_json on dwf_event
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.payload_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_actor_persona_json_insert before insert on dwf_actor
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.persona_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_dwf_actor_persona_json_update before update of persona_json on dwf_actor
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.persona_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_prompt_insert before insert on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.prompt, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_prompt_update before update of prompt on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.prompt, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_opts_json_insert before insert on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.opts_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_opts_json_update before update of opts_json on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.opts_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_result_json_insert before insert on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.result_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_result_json_update before update of result_json on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.result_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_error_json_insert before insert on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.error_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_activity_error_json_update before update of error_json on workflow_activity
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.error_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_event_payload_json_insert before insert on workflow_event
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.payload_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_workflow_event_payload_json_update before update of payload_json on workflow_event
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.payload_json, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_part_data_insert before insert on part
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.data, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_part_data_update before update of data on part
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.data, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_message_data_insert before insert on message
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.data, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_message_data_update before update of data on message
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.data, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_session_entry_data_insert before insert on session_entry
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.data, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_session_entry_data_update before update of data on session_entry
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.data, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_session_input_payload_insert before insert on session_input
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.payload, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_session_input_payload_update before update of payload on session_input
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.payload, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_session_revert_insert before insert on session
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.revert, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_session_revert_update before update of revert on session
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.revert, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_input_history_attachments_insert before insert on input_history
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.attachments, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      

        create trigger session_purge_reference_input_history_attachments_update before update of attachments on input_history
        when exists(select 1 from session_purge where state='deleting'
          and instr(new.attachments, 'witcode-artifact://' || session_id || '/')>0)
        begin select raise(abort, 'session-data.deleting'); end;
      
    "####;
/// 0026_dwf_run_parent_session_index
pub const CLI_MIGRATION_0026_SQL: &str =
    r####"create index if not exists dwf_run_parent_session_idx on dwf_run(parent_session_id);"####;
/// 0027_session_owner_project_path
pub const CLI_MIGRATION_0027_SQL: &str = r####"alter table session add column owner_project_path text;
          alter table session_purge add column owner_project_path text;"####;

#[cfg(test)]
pub(crate) mod expected_checksums {
    pub const TASKS_BASE: &[(&str, &str)] = &[
        (
            "0001_adopt_task_schema",
            "3e8337b015d94b05dd31a6003f3acc649e821794cfa288bc0af3022698bd4d17",
        ),
        (
            "0002_provider_selection",
            "7244ef7c351f8d02750ab1953fff09f493a71befbf1b6e2d4bab726b0c6b48fc",
        ),
        (
            "0003_official_glm_selection",
            "8987adb50ae412a46c294141c1af89ccfc252f22d41351bdf4c7528f56edc8b4",
        ),
        (
            "0004_project_execution_scopes",
            "caae5e91fc3abfeee6508f782890ad8d67cebeb80611775d39dc13a7e6fea3f0",
        ),
        (
            "0006_task_group_admissions",
            "0af559d04bb3f1a1dab12d6533d59292d232b09ea3ef3ef6ca3c9373bd663019",
        ),
        (
            "0007_task_permanent_deletion",
            "d538105c40bab701c4061024c812486a6c57bb3659306436260ab3ea7307c53b",
        ),
    ];
    pub const TASKS_CONTROLLER_REMOTE: &[(&str, &str)] = &[(
        "0004_controller_remote_identity",
        "16dc0d2cf0df9b4556f8d34afecbc3a7b628522926286d363a4edc039015c09a",
    )];
    pub const TASKS_SOURCE_SERVER: &[(&str, &str)] = &[(
        "0005_source_server_workspace_schema",
        "f9b295f500cfe949e54b77fe512f7d9f2cdd752436ab5f39dae2ceee61d3ed8c",
    )];
    pub const PROJECT_STORAGE: &[(&str, &str)] = &[
        (
            "0005_projects",
            "ac00a61c7c45a5ceb3814b1487901372c5580eb6eb8d31bde5bcdfbd1ed0f0da",
        ),
        (
            "0006_default_workspace_tasks",
            "5bc41a6bc76e591b21ddb0f2365d3213b6f5da99a0c3b0718a0810efdd1c2733",
        ),
        (
            "0007_initial_workspace_order",
            "cac45e440b4b54f588d7611bd1512232e18dda3c87144949568e45251edbcf1b",
        ),
        (
            "0008_remote_entry_deleted_cache",
            "ecb3ae060f6fe3b2e8e40da94055c2b053ef6a0434f3afc4b433c0111c4bedea",
        ),
        (
            "0009_session_creation_commands",
            "961b30b1391ea81139ffda2dc8e42ef1ddc5a5fcc46b20de44b62f53ee5d09fb",
        ),
        (
            "0010_remote_task_ownership",
            "2cdc92772dc930cd037d17a48b95c4c38bbb80701653f92f64a02839fe2b1f75",
        ),
        (
            "0010_task_worktree_root",
            "3aecdd4658f4672147d1e757b6a401bb986daf6590838a8072cb3409a4395d79",
        ),
        (
            "0011_task_unarchived_at",
            "4fc5b6901492771057f4a97eec93ef64f412f554aacd550052ec921519711c28",
        ),
    ];
    pub const CLI_SESSION: &[(&str, &str)] = &[
        (
            "0001_base_session_store",
            "60e2d6a38ab36f31417c4f92c02690c96c7dcaaa0b6abe1741117d62a55c6462",
        ),
        (
            "0002_local_setting",
            "22a6ada9325c9ad55a00a1f0ecf72332c63c1e89fc3d91fec8d155bb0058b465",
        ),
        (
            "0003_backfill_permission_local_setting",
            "bd880375ba7b948c8bcda847e7eb52bc568d065bcba48190f6c3bfb14d11b7dc",
        ),
        (
            "0004_session_target",
            "df670752991c78e38e2f25b0a003abc0e9689bc8d4894351358f2f83335a3ae1",
        ),
        (
            "0005_session_target_accounting",
            "6138ed4562dfdd5b571d39d3b62266c55dd9eb8f2f41948e046441a0e4a954cc",
        ),
        (
            "0006_input_history_attachments",
            "a2eab98649d738e15bdae27de7c5c114713f7777c55aa4111b19e03ee5ced54f",
        ),
        (
            "0007_workflow_script_runtime",
            "0068fc4bcaffe4de4669442a62eee227726e0e8e81b61c7458213a20ac596009",
        ),
        (
            "0008_workflow_definition_scope",
            "f7ee304e4005c291fb8883cfc180005263e6c6b2f94077487443f2c17a71d3eb",
        ),
        (
            "0009_session_title_metadata",
            "3855cf957177ae6319ae91866cdff59e946ca07a10b36b5b59689818bd13fe00",
        ),
        (
            "0010_usage_observability",
            "36918b0a98f465fe844097aa60c65ef73ea9c62cc266f02742bf3fc2cedf860b",
        ),
        (
            "0011_session_target_summary_title",
            "2b7723479426a4e7a1ed9901ed817495c1bbf63e9547eb1c63cd9e24bf9305f8",
        ),
        (
            "0012_session_trace_id",
            "9dcef90998dd00c8ed1b22a2170e180eb15471b93947e65ebe101d41e96bdb60",
        ),
        (
            "0013_session_target_active_run_accounting",
            "7ab185540ebb7d26c5403ca52a50de6cf161c79cb93ccd47ff1b43b87415fe1c",
        ),
        (
            "0014_message_part_sequence",
            "66b45c45e4d3a1a60829f193f38d865dcdbd3de2eb78aa79ba954fe7ef1aab08",
        ),
        (
            "0015_message_part_sequence_backfill_and_guard",
            "da3046bf061ebb5ba253bb772f0fc9e4d1f2856dac4cdbc4cc0a65aae00e8511",
        ),
        (
            "0016_session_input_ledger",
            "18d51ae3f5e1425dc1e5c809282129fdc7430cacb6b1ce517b412ddbc34be790",
        ),
        (
            "0017_session_input_start_now_delivery",
            "8c2da5985ecdf342438a2df713c9e18114276a0e85ce6f2e4f79bdf1596b52f8",
        ),
        (
            "0018_session_input_failed_status",
            "a4d1a7b7c5d4af426b695769ed0f3a031efac8aa7af1f6412a85292c42b5d15b",
        ),
        (
            "0019_dwf_journal",
            "1c8da5568d2357f25c392be486fae80e1f3ad3ebc830dab1bee941634573e8ba",
        ),
        (
            "0020_provider_model_selection",
            "681180b4fcb497e13289b6970021678f24c975efdf3538777541105c5b2b444e",
        ),
        (
            "0021_official_glm_selection",
            "433a8da454682406e962b043f2e0f412e9801bf7e4641ff25760aa16625ebafe",
        ),
        (
            "0022_backfilled_session_reasoning",
            "aee472fe499e9c25d2e71df0fbc68d92e462b30d1d02919ca35d540bf133c99a",
        ),
        (
            "0023_session_soft_delete_outcome",
            "999cc9840e30c94f8a6628440f3e729c24e7ee839720f3e76099b3c3127a8bd8",
        ),
        (
            "0024_session_database_identity",
            "2029879267f33d134a8a6208248ba95ed0724ce8e0205fec6001210c784558c3",
        ),
        (
            "0025_session_permanent_deletion",
            "99180ef071e836e74be09e64f4b950d3cc5ca26e28781a1caef09e8260bdcb6a",
        ),
        (
            "0026_dwf_run_parent_session_index",
            "6d69a28db682619252975fb1113fefb22a5499efefe1249da4b04190830ff48d",
        ),
        (
            "0027_session_owner_project_path",
            "ea9866cacfe9ee4712a4f4fbf2abcdc01d9b4699570cf101e7a4294aa5714947",
        ),
    ];
}
