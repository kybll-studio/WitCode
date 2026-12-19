// Extracts SQLite migration files/versions and content hashes from services + CLI storage.

import { readFileSync } from "node:fs";
import path from "node:path";
import posix from "node:path/posix";
import {
  assertFile,
  compareStrings,
  parseTsFile,
  readText,
  relPosix,
  sha256File,
  sortUnique,
  walkFiles,
} from "./common.mjs";

function fileInfo(refRoot, abs, extra = {}) {
  const buf = readFileSync(abs);
  return {
    path: relPosix(refRoot, abs),
    bytes: buf.length,
    sha256: sha256File(abs),
    ...extra,
  };
}

function countCreateTables(sql) {
  return (sql.match(/\bCREATE\s+TABLE\b/gi) ?? []).length;
}

function findPropertyStringValues(ts, sf, propName) {
  const values = [];
  const visit = (node) => {
    if (
      ts.isPropertyAssignment(node) &&
      node.name &&
      node.name.getText(sf) === propName &&
      node.initializer &&
      (ts.isStringLiteral(node.initializer) || ts.isNoSubstitutionTemplateLiteral(node.initializer))
    ) {
      values.push(node.initializer.text);
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return values;
}

function findRange(sf, node) {
  return [node.getStart(sf), node.getEnd()];
}

function extractTasksDatabaseMigrationIds(ts, sf) {
  let definitionsRange = null;
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    for (const decl of stmt.declarationList.declarations) {
      if (ts.isIdentifier(decl.name) && decl.name.text === "definitions" && decl.initializer) {
        let init = decl.initializer;
        while (ts.isAsExpression(init) || ts.isSatisfiesExpression(init)) init = init.expression;
        if (ts.isArrayLiteralExpression(init)) definitionsRange = findRange(sf, init);
      }
    }
  }
  const objects = [];
  const visit = (node) => {
    if (ts.isObjectLiteralExpression(node)) {
      let id = null;
      let touchedTables = [];
      for (const p of node.properties) {
        if (!ts.isPropertyAssignment(p)) continue;
        const name = p.name.getText(sf);
        if (name === "id" && ts.isStringLiteral(p.initializer)) id = p.initializer.text;
        if (name === "touchedTables" && ts.isArrayLiteralExpression(p.initializer)) {
          touchedTables = p.initializer.elements
            .filter((e) => ts.isStringLiteral(e))
            .map((e) => e.text);
        }
      }
      if (id && /^\d{4}_/.test(id)) {
        const start = node.getStart(sf);
        const inBase =
          definitionsRange && start >= definitionsRange[0] && node.getEnd() <= definitionsRange[1];
        objects.push({
          id,
          version: id.slice(0, 4),
          touchedTables,
          scope: inBase ? "base" : "scoped",
        });
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return objects;
}

function extractSimpleMigrationIds(ts, sf) {
  const ids = [];
  const visit = (node) => {
    if (ts.isObjectLiteralExpression(node)) {
      let id = null;
      for (const p of node.properties) {
        if (
          ts.isPropertyAssignment(p) &&
          p.name.getText(sf) === "id" &&
          ts.isStringLiteral(p.initializer)
        ) {
          id = p.initializer.text;
        }
      }
      if (id && /^\d{4}_/.test(id)) ids.push(id);
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return sortUnique(ids).sort(compareStrings);
}

function versionOfId(id) {
  const m = /^(\d{4})_/.exec(id);
  return m ? m[1] : null;
}

function findMissingNumbers(versions) {
  const nums = versions.map((v) => Number.parseInt(v, 10)).filter((n) => Number.isFinite(n));
  if (nums.length === 0) return [];
  const min = Math.min(...nums);
  const max = Math.max(...nums);
  const have = new Set(nums);
  const missing = [];
  for (let i = min; i <= max; i += 1) {
    if (!have.has(i)) missing.push(String(i).padStart(4, "0"));
  }
  return missing;
}

export function extractStorageMigrations({ ts, refRoot }) {
  const tasksDir = path.join(refRoot, "packages/services/src/session/tasksDatabase");
  const tasksMigrationsAbs = path.join(tasksDir, "migrations.ts");
  assertFile(tasksMigrationsAbs, "packages/services/src/session/tasksDatabase/migrations.ts");
  const tasksSf = parseTsFile(ts, tasksMigrationsAbs, readText(tasksMigrationsAbs));
  const tasksObjects = extractTasksDatabaseMigrationIds(ts, tasksSf);
  const baseObjects = tasksObjects
    .filter((o) => o.scope === "base")
    .sort((a, b) => compareStrings(a.id, b.id));
  const scopedObjects = tasksObjects
    .filter((o) => o.scope === "scoped")
    .sort((a, b) => compareStrings(a.id, b.id));
  if (baseObjects.length === 0) {
    throw new Error("No base task database migration ids found in tasksDatabase/migrations.ts");
  }
  const tasksAppVersions = sortUnique(
    findPropertyStringValues(ts, tasksSf, "appVersion").filter((v) => /^\d+\.\d+\.\d+/.test(v)),
  );

  const tasksRelatedPaths = [
    "migrations.ts",
    "schema-v1.ts",
    "provider-selection-v2.ts",
    "official-glm-selection-v3.ts",
    "controller-remote-schema-v4.ts",
    "source-server-schema-v5.ts",
    "prepared.ts",
  ]
    .map((f) => path.join(tasksDir, f))
    .filter((abs) => {
      try {
        readFileSync(abs);
        return true;
      } catch {
        return false;
      }
    });
  const tasksMigrationV6Abs = path.join(refRoot, "packages/services/src/task-groups/migration-v6.ts");

  const cliSessionDir = path.join(refRoot, "apps/zcode-cli/packages/adapters/src/storage/session-store");
  const cliMigrationsAbs = path.join(cliSessionDir, "migrations.ts");
  assertFile(cliMigrationsAbs, "apps/zcode-cli/packages/adapters/src/storage/session-store/migrations.ts");
  const cliSf = parseTsFile(ts, cliMigrationsAbs, readText(cliMigrationsAbs));
  const cliIds = extractSimpleMigrationIds(ts, cliSf);
  if (cliIds.length === 0) throw new Error("No session-store migration ids found in CLI migrations.ts");
  const cliVersions = cliIds.map(versionOfId).filter(Boolean);
  const cliAppVersions = sortUnique(
    findPropertyStringValues(ts, cliSf, "appVersion").filter((v) => /^\d+\.\d+\.\d+/.test(v)),
  );

  const cliMigrationFilesDir = path.join(cliSessionDir, "migrations");
  const cliIndividualMigrationFiles = [];
  try {
    const paths = walkFiles(cliMigrationFilesDir, (abs) => abs.endsWith(".ts"));
    for (const abs of paths) {
      const base = path.basename(abs, ".ts");
      const versionPrefix = base.slice(0, 4);
      cliIndividualMigrationFiles.push(
        fileInfo(refRoot, abs, { version: /^\d{4}$/.test(versionPrefix) ? versionPrefix : null }),
      );
    }
  } catch {
    // directory may not exist in other versions
  }

  // Discover .sql files under relevant source roots.
  const sqlFiles = [];
  const sqlRoots = [
    path.join(refRoot, "packages/services/src"),
    path.join(refRoot, "packages/shared/src"),
    path.join(refRoot, "apps/zcode-cli/packages/adapters/src"),
  ];
  for (const root of sqlRoots) {
    let paths = [];
    try {
      paths = walkFiles(root, (abs) => abs.endsWith(".sql"));
    } catch {
      paths = [];
    }
    for (const abs of paths) {
      const text = readFileSync(abs, "utf8");
      sqlFiles.push(fileInfo(refRoot, abs, { createTableStatements: countCreateTables(text) }));
    }
  }
  sqlFiles.sort((a, b) => compareStrings(a.path, b.path));

  const sharedSqliteMigrationsDir = path.join(refRoot, "packages/shared/src/sqlite-migrations");
  const sharedSqliteMigrationFiles = [];
  try {
    for (const abs of walkFiles(sharedSqliteMigrationsDir, (abs) => abs.endsWith(".ts"))) {
      sharedSqliteMigrationFiles.push(fileInfo(refRoot, abs));
    }
  } catch {
    // ignore
  }

  const projectStorageDir = path.join(refRoot, "packages/services/src/project-storage");
  const projectStorageFiles = [];
  try {
    for (const abs of walkFiles(projectStorageDir, (abs) => abs.endsWith(".ts") || abs.endsWith(".sql"))) {
      if (/(migrat|schema|startup|recovery|baseline)/i.test(path.basename(abs))) {
        const extra = abs.endsWith(".sql")
          ? { createTableStatements: countCreateTables(readFileSync(abs, "utf8")) }
          : {};
        projectStorageFiles.push(fileInfo(refRoot, abs, extra));
      }
    }
  } catch {
    // ignore
  }
  projectStorageFiles.sort((a, b) => compareStrings(a.path, b.path));

  const tasksRelated = tasksRelatedPaths.map((abs) => fileInfo(refRoot, abs));
  try {
    tasksRelated.push(fileInfo(refRoot, tasksMigrationV6Abs));
  } catch {
    // optional
  }
  const cliRelatedPaths = [
    path.join(cliSessionDir, "migration-runner.ts"),
    path.join(cliSessionDir, "schema.baseline.sql"),
    path.join(cliSessionDir, "sqlite-session-store.ts"),
  ];
  const cliRelated = [];
  for (const abs of cliRelatedPaths) {
    try {
      const extra = abs.endsWith(".sql")
        ? { createTableStatements: countCreateTables(readFileSync(abs, "utf8")) }
        : {};
      cliRelated.push(fileInfo(refRoot, abs, extra));
    } catch {
      // ignore
    }
  }

  const filesHashed = sortUnique([
    relPosix(refRoot, tasksMigrationsAbs),
    ...tasksRelated.map((f) => f.path),
    relPosix(refRoot, cliMigrationsAbs),
    ...cliIndividualMigrationFiles.map((f) => f.path),
    ...cliRelated.map((f) => f.path),
    ...sqlFiles.map((f) => f.path),
    ...sharedSqliteMigrationFiles.map((f) => f.path),
    ...projectStorageFiles.map((f) => f.path),
  ]);

  const output = {
    schemaVersion: 1,
    summary: {
      tasksDatabaseBaseVersions: baseObjects.length,
      tasksDatabaseScopedVersions: scopedObjects.length,
      tasksDatabaseBaseVersionList: baseObjects.map((o) => o.version),
      tasksDatabaseScopedVersionList: scopedObjects.map((o) => `${o.scope}:${o.id}`),
      sessionStoreVersions: cliIds.length,
      sessionStoreVersionList: cliVersions,
      sessionStoreMissingNumbers: findMissingNumbers(cliVersions),
      sqlFiles: sqlFiles.length,
      filesHashed: filesHashed.length,
    },
    tasksDatabase: {
      database: "tasks-index.sqlite",
      migrationsFile: fileInfo(refRoot, tasksMigrationsAbs, {
        appVersions: tasksAppVersions,
      }),
      journalTable: "tasks_schema_migration",
      baseMigrations: baseObjects,
      scopedMigrations: scopedObjects,
      relatedFiles: tasksRelated,
    },
    sessionStore: {
      database: "db.sqlite (CLI session store)",
      migrationsFile: fileInfo(refRoot, cliMigrationsAbs, {
        appVersions: cliAppVersions,
      }),
      ids: cliIds,
      versions: cliVersions,
      individualMigrationFiles: cliIndividualMigrationFiles,
      relatedFiles: cliRelated,
    },
    sharedSqliteMigrations: {
      directory: relPosix(refRoot, sharedSqliteMigrationsDir),
      files: sharedSqliteMigrationFiles,
    },
    projectStorage: {
      directory: relPosix(refRoot, projectStorageDir),
      files: projectStorageFiles,
    },
    sqlFiles,
    sourceFiles: filesHashed,
  };
  return { output };
}
