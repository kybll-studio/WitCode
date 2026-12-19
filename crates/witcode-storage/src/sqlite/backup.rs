use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::types::Value;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::migrations::SqliteMigration;
use crate::error::{Result, StorageError};

pub const BACKUP_DATABASE_FILE: &str = "tables.sqlite";
const BACKUPS_TO_KEEP: usize = 2;
const SPACE_MARGIN_BYTES: u64 = 1024 * 1024;
const HASH_PREFIX: &[u8] = b"sqlite-table-v2\0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationBackupTable {
    pub name: String,
    pub columns: Vec<String>,
    pub rows: u64,
    pub hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationBackup {
    pub version: u8,
    pub database: String,
    #[serde(rename = "journalTable", skip_serializing_if = "Option::is_none")]
    pub journal_table: Option<String>,
    pub migrations: Vec<String>,
    pub tables: Vec<MigrationBackupTable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BackupOutcome {
    pub path: Option<PathBuf>,
    pub skipped: bool,
}

#[derive(Debug, Clone)]
struct TableColumns {
    name: String,
    columns: Vec<String>,
}

fn identifier(value: &str) -> Result<String> {
    let mut chars = value.chars();
    let valid = match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    };
    if !valid {
        return Err(StorageError::InvalidMigration {
            message: format!("Invalid SQL identifier: {value}"),
        });
    }
    Ok(format!("\"{value}\""))
}

fn describe_table(conn: &Connection, name: &str) -> Result<TableColumns> {
    let quoted = identifier(name)?;
    let mut statement = conn
        .prepare(&format!("pragma table_info({quoted})"))
        .map_err(StorageError::Sqlite)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(StorageError::Sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::Sqlite)?;
    Ok(TableColumns {
        name: name.to_string(),
        columns,
    })
}

fn estimate_table_bytes(conn: &Connection, table: &TableColumns) -> Result<u64> {
    if table.columns.is_empty() {
        return Ok(0);
    }
    let quoted_name = identifier(&table.name)?;
    let column_list = table
        .columns
        .iter()
        .map(|c| identifier(c))
        .collect::<Result<Vec<_>>>()?
        .join(",");
    let mut statement = conn
        .prepare(&format!("select {column_list} from {quoted_name}"))
        .map_err(StorageError::Sqlite)?;
    let mut rows = statement.query([]).map_err(StorageError::Sqlite)?;
    let mut bytes: u64 = 0;
    while let Some(row) = rows.next().map_err(StorageError::Sqlite)? {
        for index in 0..table.columns.len() {
            let value: Value = row.get(index).map_err(StorageError::Sqlite)?;
            let size = match value {
                Value::Null => 0,
                Value::Integer(_) => 1,
                Value::Real(_) => 8,
                Value::Text(text) => text.len() as u64,
                Value::Blob(blob) => blob.len() as u64,
            };
            bytes = bytes.saturating_add(size + 32);
        }
    }
    Ok(bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn js_number_json(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string())
}

fn encode_row(row: &[Value]) -> String {
    let mut out = String::from("[");
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        match value {
            Value::Null => out.push_str("null"),
            Value::Integer(int) => out.push_str(&format!("{{\"integer\":\"{int}\"}}")),
            Value::Real(real) => out.push_str(&js_number_json(*real)),
            Value::Text(text) => {
                out.push_str(&serde_json::to_string(text).unwrap_or_else(|_| "null".to_string()));
            }
            Value::Blob(blob) => {
                out.push_str(&format!("{{\"blob\":\"{}\"}}", hex_encode(blob)));
            }
        }
    }
    out.push(']');
    out
}

fn hash_table(
    conn: &Connection,
    table: &TableColumns,
    target: Option<&Connection>,
) -> Result<MigrationBackupTable> {
    if table.columns.is_empty() {
        let mut hasher = Sha256::new();
        hasher.update(HASH_PREFIX);
        let digest = hasher.finalize();
        return Ok(MigrationBackupTable {
            name: table.name.clone(),
            columns: Vec::new(),
            rows: 0,
            hash: hex_encode(&digest),
        });
    }
    let quoted_name = identifier(&table.name)?;
    let column_list = table
        .columns
        .iter()
        .map(|c| identifier(c))
        .collect::<Result<Vec<_>>>()?
        .join(",");
    let mut statement = conn
        .prepare(&format!("select {column_list} from {quoted_name}"))
        .map_err(StorageError::Sqlite)?;
    let mut rows = statement.query([]).map_err(StorageError::Sqlite)?;
    let mut digests: Vec<[u8; 32]> = Vec::new();
    let insert = match target {
        Some(target) => {
            let placeholders = (1..=table.columns.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            Some(
                target
                    .prepare(&format!(
                        "insert into {quoted_name} ({column_list}) values ({placeholders})"
                    ))
                    .map_err(StorageError::Sqlite)?,
            )
        }
        None => None,
    };
    let mut insert = insert;
    while let Some(row) = rows.next().map_err(StorageError::Sqlite)? {
        let mut values = Vec::with_capacity(table.columns.len());
        for index in 0..table.columns.len() {
            values.push(row.get::<_, Value>(index).map_err(StorageError::Sqlite)?);
        }
        if let Some(insert) = insert.as_mut() {
            insert
                .execute(rusqlite::params_from_iter(values.iter()))
                .map_err(StorageError::Sqlite)?;
        }
        let encoded = encode_row(&values);
        let digest = Sha256::digest(encoded.as_bytes());
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&digest);
        digests.push(arr);
    }
    digests.sort();
    let mut hasher = Sha256::new();
    hasher.update(HASH_PREFIX);
    for digest in &digests {
        hasher.update(digest);
    }
    Ok(MigrationBackupTable {
        name: table.name.clone(),
        columns: table.columns.clone(),
        rows: digests.len() as u64,
        hash: hex_encode(&hasher.finalize()),
    })
}

fn is_unavailable_volume(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::NotFound
            | std::io::ErrorKind::AlreadyExists
    ) || matches!(
        error.raw_os_error(),
        Some(28) | Some(30) | Some(112) | Some(122)
    )
}

fn prune_backups(directory: &Path, prefix: &str, current: &Path) -> Result<()> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .map_err(|e| StorageError::io(directory, e))?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            (is_dir && name.starts_with(prefix)).then_some(name)
        })
        .collect();
    names.sort();
    names.reverse();
    let mut kept = 1usize;
    for name in names {
        let path = directory.join(&name);
        if path == current {
            continue;
        }
        let metadata = fs::read_to_string(path.join("backup.json")).ok();
        if metadata.is_none() {
            continue;
        }
        if kept < BACKUPS_TO_KEEP {
            kept += 1;
            continue;
        }
        let _ = fs::remove_dir_all(&path);
    }
    Ok(())
}

fn write_private_json(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(content.as_bytes())?;
    file.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn create_migration_backup(
    conn: &Connection,
    migrations: &[SqliteMigration],
    database: &str,
    journal_table: Option<&str>,
    backup_directories: &[PathBuf],
    now_ms: u64,
) -> Result<BackupOutcome> {
    let mut seen = BTreeSet::new();
    let mut table_names = Vec::new();
    for migration in migrations {
        for table in migration.touched_tables {
            if seen.insert(*table) {
                table_names.push(*table);
            }
        }
    }
    let tables = table_names
        .iter()
        .map(|name| describe_table(conn, name))
        .collect::<Result<Vec<_>>>()?;
    if tables.iter().all(|table| table.columns.is_empty()) {
        return Ok(BackupOutcome {
            path: None,
            skipped: false,
        });
    }
    if backup_directories.is_empty() {
        return Err(StorageError::InvalidMigration {
            message: "Migration requires a backup directory".to_string(),
        });
    }
    let metadata = MigrationBackup {
        version: 2,
        database: database.to_string(),
        journal_table: journal_table.map(ToOwned::to_owned),
        migrations: migrations.iter().map(|m| m.id.to_string()).collect(),
        tables: Vec::new(),
        skipped: None,
    };
    let mut estimate = SPACE_MARGIN_BYTES;
    for table in &tables {
        estimate = estimate.saturating_add(estimate_table_bytes(conn, table)?);
    }
    estimate = estimate.saturating_mul(2);
    let prefix = format!("{database}-");
    let mut skipped_path: Option<PathBuf> = None;

    for directory in backup_directories {
        let attempt: Result<Option<PathBuf>> = (|| {
            fs::create_dir_all(directory).map_err(|e| StorageError::io(directory, e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
            }
            match fs2::available_space(directory) {
                Ok(space) if space < estimate => {
                    skipped_path.get_or_insert_with(|| directory.clone());
                    return Ok(None);
                }
                Ok(_) => {}
                Err(error) => {
                    if is_unavailable_volume(&error) {
                        skipped_path.get_or_insert_with(|| directory.clone());
                        return Ok(None);
                    }
                    return Err(StorageError::io(directory, error));
                }
            }
            let dir_path = directory.join(format!("{prefix}{now_ms}-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir_path).map_err(|e| StorageError::io(&dir_path, e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o700));
            }
            let result: Result<()> = (|| {
                let backup_conn = Connection::open(dir_path.join(BACKUP_DATABASE_FILE))
                    .map_err(StorageError::Sqlite)?;
                backup_conn
                    .execute_batch("pragma cache_size=-2048; begin")
                    .map_err(StorageError::Sqlite)?;
                let mut backup_tables = Vec::new();
                for table in &tables {
                    if !table.columns.is_empty() {
                        let quoted_name = identifier(&table.name)?;
                        let columns = table
                            .columns
                            .iter()
                            .map(|c| identifier(c))
                            .collect::<Result<Vec<_>>>()?
                            .join(",");
                        backup_conn
                            .execute_batch(&format!("create table {quoted_name} ({columns})"))
                            .map_err(StorageError::Sqlite)?;
                    }
                    backup_tables.push(hash_table(conn, table, Some(&backup_conn))?);
                }
                backup_conn
                    .execute_batch("commit")
                    .map_err(StorageError::Sqlite)?;
                drop(backup_conn);
                let mut metadata = metadata.clone();
                metadata.tables = backup_tables;
                let json = serde_json::to_string_pretty(&metadata)
                    .map_err(|e| StorageError::json(dir_path.join("backup.json"), e.to_string()))?;
                write_private_json(&dir_path.join("backup.json"), &json)
                    .map_err(|e| StorageError::io(dir_path.join("backup.json"), e))?;
                Ok(())
            })();
            if let Err(error) = result {
                let _ = fs::remove_dir_all(&dir_path);
                return Err(error);
            }
            prune_backups(directory, &prefix, &dir_path)?;
            Ok(Some(dir_path))
        })();
        match attempt {
            Ok(Some(dir_path)) => {
                return Ok(BackupOutcome {
                    path: Some(dir_path),
                    skipped: false,
                });
            }
            Ok(None) => continue,
            Err(error) => {
                if let Some(io_error) = io_error_of(&error) {
                    if is_unavailable_volume(io_error) {
                        skipped_path.get_or_insert_with(|| directory.clone());
                        continue;
                    }
                }
                return Err(error);
            }
        }
    }

    let mut skipped_metadata = metadata;
    skipped_metadata.skipped = Some("insufficient-space".to_string());
    if let Some(directory) = skipped_path {
        let dir_path = directory.join(format!("{prefix}{now_ms}-{}", uuid::Uuid::new_v4()));
        if fs::create_dir_all(&dir_path).is_ok() {
            if let Ok(json) = serde_json::to_string_pretty(&skipped_metadata) {
                let _ = write_private_json(&dir_path.join("backup.json"), &json);
            }
        }
    }
    Ok(BackupOutcome {
        path: None,
        skipped: true,
    })
}

fn io_error_of(error: &StorageError) -> Option<&std::io::Error> {
    match error {
        StorageError::Io { source, .. } => Some(source),
        _ => None,
    }
}
