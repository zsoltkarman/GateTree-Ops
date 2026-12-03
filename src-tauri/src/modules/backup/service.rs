use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use rusqlite::{
    Connection, params_from_iter,
    types::{Value, ValueRef},
};
use thiserror::Error;

use crate::modules::workspace::{WorkspaceError, WorkspaceState};

use super::model::{
    BACKUP_FORMAT, BACKUP_VERSION, BackupDocument, BackupSummary, BackupValue,
    LEGACY_BACKUP_FORMAT, TableBackup,
};

const TECHNICAL_TABLES: &[&str] = &["schema_migrations", "workspace_metadata"];

pub struct BackupService;

impl BackupService {
    pub fn export_encrypted(state: &WorkspaceState) -> Result<(Vec<u8>, BackupSummary), String> {
        let (key, salt) = state
            .backup_encryption_material()
            .map_err(|error| error.to_string())?;
        let (json, summary) = Self::export_json(state).map_err(|error| error.to_string())?;
        let json = zeroize::Zeroizing::new(json);
        Ok((super::encryption::encrypt(&json, &key, &salt)?, summary))
    }

    pub fn import_bytes(
        state: &WorkspaceState,
        bytes: &[u8],
        password: &str,
    ) -> Result<BackupSummary, String> {
        let json = super::encryption::decode(bytes, password)?;
        Self::import_json(state, &json).map_err(|error| error.user_message())
    }

    pub fn export_json(state: &WorkspaceState) -> Result<(String, BackupSummary), BackupError> {
        let document = state
            .with_connection(load_document)
            .map_err(BackupError::from)?;
        let summary = summary(&document);
        let json = serde_json::to_string_pretty(&document)?;
        Ok((json, summary))
    }

    pub fn import_json(state: &WorkspaceState, json: &str) -> Result<BackupSummary, BackupError> {
        let document: BackupDocument = serde_json::from_str(json)?;
        let current_schema = state
            .with_connection(load_schema)
            .map_err(BackupError::from)?;
        let prepared = validate_and_prepare(&document, &current_schema)?;
        let result = summary(&document);
        state
            .with_connection(|connection| replace_content(connection, &current_schema, &prepared))
            .map_err(BackupError::from)?;
        Ok(result)
    }
}

impl BackupError {
    pub fn user_message(&self) -> String {
        if let Self::Workspace(WorkspaceError::Storage(crate::storage::StorageError::Database(
            rusqlite::Error::SqliteFailure(error, _),
        ))) = self
        {
            if error.code == rusqlite::ErrorCode::SystemIoFailure {
                return format!(
                    "Import could not access the workspace database (SQLite I/O error {}). Close and reopen the app, then retry. If the workspace is in a synced folder such as OneDrive, use a local folder for the active workspace and keep backups in the synced folder. The source JSON backup has not been changed.",
                    error.extended_code
                );
            }
        }
        self.to_string()
    }
}

fn load_document(connection: &Connection) -> rusqlite::Result<BackupDocument> {
    let schema = load_schema(connection)?;
    let schema_version = connection.query_row(
        "SELECT value FROM workspace_metadata WHERE key = 'schema_version'",
        [],
        |row| row.get(0),
    )?;
    let mut tables = BTreeMap::new();

    for (table_name, columns) in schema {
        let selected_columns = columns
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {selected_columns} FROM {}",
            quote_identifier(&table_name)
        );
        let mut statement = connection.prepare(&sql)?;
        let mut query = statement.query([])?;
        let mut rows = Vec::new();
        while let Some(row) = query.next()? {
            let mut values = Vec::with_capacity(columns.len());
            for index in 0..columns.len() {
                values.push(backup_value(row.get_ref(index)?));
            }
            rows.push(values);
        }
        tables.insert(table_name, TableBackup { columns, rows });
    }

    Ok(BackupDocument {
        format: BACKUP_FORMAT.to_owned(),
        version: BACKUP_VERSION,
        schema_version,
        tables,
    })
}

fn load_schema(connection: &Connection) -> rusqlite::Result<BTreeMap<String, Vec<String>>> {
    let mut table_statement = connection.prepare(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
         ORDER BY name",
    )?;
    let table_names = table_statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut schema = BTreeMap::new();

    for table_name in table_names {
        if TECHNICAL_TABLES.contains(&table_name.as_str()) {
            continue;
        }
        let sql = format!("PRAGMA table_info({})", quote_identifier(&table_name));
        let mut column_statement = connection.prepare(&sql)?;
        let columns = column_statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        schema.insert(table_name, columns);
    }
    Ok(schema)
}

fn validate_and_prepare(
    document: &BackupDocument,
    current_schema: &BTreeMap<String, Vec<String>>,
) -> Result<BTreeMap<String, PreparedTable>, BackupError> {
    if document.format != BACKUP_FORMAT && document.format != LEGACY_BACKUP_FORMAT {
        return Err(BackupError::InvalidFormat);
    }
    if document.version != BACKUP_VERSION {
        return Err(BackupError::UnsupportedVersion(document.version));
    }

    let mut prepared = BTreeMap::new();
    for (table_name, table) in &document.tables {
        let expected_columns = current_schema
            .get(table_name)
            .ok_or_else(|| BackupError::UnknownTable(table_name.clone()))?;
        if &table.columns != expected_columns {
            return Err(BackupError::SchemaMismatch(table_name.clone()));
        }

        let mut rows = Vec::with_capacity(table.rows.len());
        for row in &table.rows {
            if row.len() != table.columns.len() {
                return Err(BackupError::InvalidRow(table_name.clone()));
            }
            rows.push(
                row.iter()
                    .map(database_value)
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        prepared.insert(
            table_name.clone(),
            PreparedTable {
                columns: table.columns.clone(),
                rows,
            },
        );
    }
    Ok(prepared)
}

fn replace_content(
    connection: &Connection,
    current_schema: &BTreeMap<String, Vec<String>>,
    tables: &BTreeMap<String, PreparedTable>,
) -> rusqlite::Result<()> {
    let transaction = connection.unchecked_transaction()?;
    transaction.execute_batch("PRAGMA defer_foreign_keys = ON")?;

    for table_name in current_schema.keys() {
        transaction.execute(&format!("DELETE FROM {}", quote_identifier(table_name)), [])?;
    }

    for (table_name, table) in tables {
        if table.rows.is_empty() {
            continue;
        }
        let columns = table
            .columns
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", ");
        let placeholders = (1..=table.columns.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "INSERT INTO {} ({columns}) VALUES ({placeholders})",
            quote_identifier(table_name)
        );
        let mut statement = transaction.prepare(&sql)?;
        for row in &table.rows {
            statement.execute(params_from_iter(row.iter()))?;
        }
    }
    transaction.commit()
}

fn backup_value(value: ValueRef<'_>) -> BackupValue {
    match value {
        ValueRef::Null => BackupValue::Null,
        ValueRef::Integer(value) => BackupValue::Integer(value),
        ValueRef::Real(value) => BackupValue::Real(value),
        ValueRef::Text(value) => BackupValue::Text(String::from_utf8_lossy(value).into_owned()),
        ValueRef::Blob(value) => BackupValue::Blob(BASE64.encode(value)),
    }
}

fn database_value(value: &BackupValue) -> Result<Value, BackupError> {
    Ok(match value {
        BackupValue::Null => Value::Null,
        BackupValue::Integer(value) => Value::Integer(*value),
        BackupValue::Real(value) => Value::Real(*value),
        BackupValue::Text(value) => Value::Text(value.clone()),
        BackupValue::Blob(value) => {
            Value::Blob(BASE64.decode(value).map_err(|_| BackupError::InvalidBlob)?)
        }
    })
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn summary(document: &BackupDocument) -> BackupSummary {
    BackupSummary {
        tables: document.tables.len(),
        records: document.tables.values().map(|table| table.rows.len()).sum(),
    }
}

struct PreparedTable {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

#[derive(Debug, Error)]
pub enum BackupError {
    #[error("This is not a GateTree-Ops backup file.")]
    InvalidFormat,
    #[error("GateTree-Ops backup version {0} is not supported.")]
    UnsupportedVersion(u32),
    #[error(
        "The backup contains the unknown table '{0}'. Update GateTree-Ops before importing it."
    )]
    UnknownTable(String),
    #[error("The backup schema for table '{0}' does not match this GateTree-Ops version.")]
    SchemaMismatch(String),
    #[error("The backup contains an invalid row in table '{0}'.")]
    InvalidRow(String),
    #[error("The backup contains invalid binary data.")]
    InvalidBlob,
    #[error("Backup JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::workspace::WorkspaceService;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn import_io_errors_include_recovery_and_extended_code() {
        let error = BackupError::Workspace(WorkspaceError::Storage(
            crate::storage::StorageError::Database(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_WRITE),
                None,
            )),
        ));
        let message = error.user_message();
        assert!(message.contains(&rusqlite::ffi::SQLITE_IOERR_WRITE.to_string()));
        assert!(message.contains("local folder"));
        assert_eq!(
            BackupError::InvalidFormat.user_message(),
            BackupError::InvalidFormat.to_string()
        );
    }

    #[test]
    #[ignore = "Set GATETREE_OPS_BACKUP_TEST_PATH to validate an external backup in an isolated workspace"]
    fn external_backup_round_trip() {
        let source = std::env::var("GATETREE_OPS_BACKUP_TEST_PATH").expect("backup path");
        let json = fs::read_to_string(source).expect("read backup");
        let directory =
            std::env::temp_dir().join(format!("gatetree-ops-import-check-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let state = WorkspaceState::default();
        WorkspaceService::create(
            &state,
            directory.to_string_lossy().into_owned(),
            "isolated-import-test-password",
        )
        .expect("create isolated workspace");
        let result = BackupService::import_json(&state, &json);
        if let Ok(summary) = &result {
            let (_, exported) = BackupService::export_json(&state).expect("export imported data");
            assert_eq!(summary.records, exported.records);
        }
        state.lock().unwrap();
        fs::remove_dir_all(directory).unwrap();
        result.expect("import external backup");
    }

    #[test]
    fn accepts_legacy_backup_format_but_keeps_gate_tree_formats_separate() {
        let mut document = BackupDocument {
            format: LEGACY_BACKUP_FORMAT.into(),
            version: BACKUP_VERSION,
            schema_version: "20".into(),
            tables: BTreeMap::new(),
        };
        assert!(validate_and_prepare(&document, &BTreeMap::new()).is_ok());
        document.format = BACKUP_FORMAT.into();
        assert!(validate_and_prepare(&document, &BTreeMap::new()).is_ok());
        document.format = "gatetree-configuration".into();
        assert!(validate_and_prepare(&document, &BTreeMap::new()).is_err());
    }

    #[test]
    fn encrypted_export_restores_into_another_workspace_without_mutating_on_bad_password() {
        let directory =
            std::env::temp_dir().join(format!("gatetree-encrypted-backup-{}", Uuid::new_v4()));
        let source_dir = directory.join("source");
        let target_dir = directory.join("target");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let source = WorkspaceState::default();
        let target = WorkspaceState::default();
        WorkspaceService::create(
            &source,
            source_dir.to_string_lossy().into_owned(),
            "original-workspace-password",
        )
        .unwrap();
        WorkspaceService::create(
            &target,
            target_dir.to_string_lossy().into_owned(),
            "different-workspace-password",
        )
        .unwrap();
        for (state, text) in [
            (&source, "private source content"),
            (&target, "keep destination untouched"),
        ] {
            state
                .with_connection(|connection| {
                    connection
                        .execute_batch("CREATE TABLE backup_test_data (content TEXT NOT NULL)")?;
                    connection.execute("INSERT INTO backup_test_data VALUES (?1)", [text])?;
                    Ok(())
                })
                .unwrap();
        }
        let read = |state: &WorkspaceState| {
            state
                .with_connection(|connection| {
                    connection.query_row("SELECT content FROM backup_test_data", [], |row| {
                        row.get::<_, String>(0)
                    })
                })
                .unwrap()
        };
        let (bytes, exported) = BackupService::export_encrypted(&source).unwrap();
        assert!(
            BackupService::import_bytes(&target, &bytes, "different-workspace-password").is_err()
        );
        assert_eq!(read(&target), "keep destination untouched");
        let mut damaged = bytes.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(
            BackupService::import_bytes(&target, &damaged, "original-workspace-password").is_err()
        );
        assert_eq!(read(&target), "keep destination untouched");
        let imported =
            BackupService::import_bytes(&target, &bytes, "original-workspace-password").unwrap();
        assert_eq!(imported.records, exported.records);
        assert_eq!(read(&target), "private source content");
        let (legacy, _) = BackupService::export_json(&source).unwrap();
        BackupService::import_bytes(&target, legacy.as_bytes(), "").unwrap();
        target.lock().unwrap();
        WorkspaceService::unlock(
            &target,
            target_dir.to_string_lossy().into_owned(),
            "different-workspace-password",
        )
        .unwrap();
        assert_eq!(read(&target), "private source content");
        source.lock().unwrap();
        assert!(BackupService::export_encrypted(&source).is_err());
        target.lock().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn automatically_exports_and_restores_new_content_tables() {
        let directory =
            std::env::temp_dir().join(format!("gatetree-ops-backup-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).expect("create test directory");
        let state = WorkspaceState::default();
        WorkspaceService::create(
            &state,
            directory.to_string_lossy().into_owned(),
            "a-valid-test-password",
        )
        .expect("create workspace");

        state
            .with_connection(|connection| {
                connection.execute_batch(
                    "CREATE TABLE future_module_content (
                        id INTEGER PRIMARY KEY,
                        title TEXT NOT NULL,
                        payload BLOB
                    );
                    INSERT INTO future_module_content(title, payload)
                    VALUES ('automatic backup', X'001122');
                    INSERT INTO deployment_plans(id,plan_number,name,process_name,definition_yaml)
                    VALUES ('task-plan',1,'Task Plan','Deploy','plan_name: Task Plan');
                    INSERT INTO deployment_tasks(id,jira_key,name) VALUES ('task','GPDM-42','Rollout');
                    INSERT INTO deployment_task_items(id,task_id,role,target_version,position,plan_id)
                    VALUES ('service','task','ping_tool','2026.11.2',0,'task-plan');",
                )
            })
            .expect("create future module data");

        let (json, exported) = BackupService::export_json(&state).expect("export backup");
        assert!(json.contains("future_module_content"));
        assert!(exported.tables >= 5);

        state
            .with_connection(|connection| {
                connection.execute("DELETE FROM future_module_content", [])?;
                Ok(())
            })
            .expect("clear future module data");
        let imported = BackupService::import_json(&state, &json).expect("import backup");
        assert_eq!(imported.records, exported.records);

        let restored: (String, Vec<u8>) = state
            .with_connection(|connection| {
                connection.query_row(
                    "SELECT title, payload FROM future_module_content",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .expect("read restored data");
        assert_eq!(restored.0, "automatic backup");
        assert_eq!(restored.1, vec![0x00, 0x11, 0x22]);
        state.with_connection(|db| {
            let link: (String, String) = db.query_row(
                "SELECT i.target_version,p.name FROM deployment_task_items i JOIN deployment_plans p ON p.id=i.plan_id WHERE i.id='service'",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(link, ("2026.11.2".into(), "Task Plan".into()));
            Ok(())
        }).unwrap();

        state.lock().expect("lock workspace");
        fs::remove_dir_all(directory).expect("remove test directory");
    }
}
