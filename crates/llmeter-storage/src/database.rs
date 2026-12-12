use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::{DateTime, Utc};
use llmeter_core::{FileCursor, Provider, TokenCounts, UsageEvent};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
    types::Value,
};
use thiserror::Error;

use crate::{
    migrations,
    usage_repository::{HourCache, hour_start},
};

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("database mutex was poisoned")]
    MutexPoisoned,
    #[error("numeric value cannot be represented in SQLite")]
    NumericOverflow,
}

#[derive(Clone)]
pub struct Database {
    connection: Arc<Mutex<Connection>>,
    readers: ReadPool,
    pub(crate) usage_hours: Arc<Mutex<HourCache>>,
    path: PathBuf,
}

/// Read side of the database. WAL mode lets readers run concurrently with the
/// writer, so UI queries never queue behind collector write transactions.
/// In-memory databases live per connection, so their readers share the writer.
#[derive(Clone)]
enum ReadPool {
    Shared(Arc<Mutex<Connection>>),
    Pooled(Arc<ReadConnections>),
}

struct ReadConnections {
    slots: Vec<Mutex<Connection>>,
}

impl ReadPool {
    fn with<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        match self {
            ReadPool::Shared(connection) => {
                let guard = connection
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                f(&guard)
            }
            ReadPool::Pooled(pool) => {
                let guard = pool
                    .slots
                    .iter()
                    .find_map(|slot| slot.try_lock().ok())
                    .unwrap_or_else(|| {
                        pool.slots[0]
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                    });
                f(&guard)
            }
        }
    }
}

const READ_POOL_SIZE: usize = 4;

fn open_read_connection(path: &Path) -> Result<Connection, StorageError> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(connection)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InsertSummary {
    pub inserted: usize,
    pub tokens_added: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UpsertSummary {
    pub inserted: usize,
    pub updated: usize,
    pub tokens_added: u64,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(&path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        migrations::run(&connection)?;
        let mut slots = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            slots.push(Mutex::new(open_read_connection(&path)?));
        }
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            readers: ReadPool::Pooled(Arc::new(ReadConnections { slots })),
            usage_hours: Default::default(),
            path,
        })
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let connection = Connection::open_in_memory()?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        migrations::run(&connection)?;
        let connection = Arc::new(Mutex::new(connection));
        Ok(Self {
            readers: ReadPool::Shared(connection.clone()),
            usage_hours: Default::default(),
            connection,
            path: PathBuf::from(":memory:"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
        self.connection
            .lock()
            .map_err(|_| StorageError::MutexPoisoned)
    }

    /// Runs a read-only query against one of the pooled reader connections.
    pub(crate) fn with_reader<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.readers.with(f)
    }

    /// Best-effort WAL checkpoint. Frequent short reads (UI polling on the
    /// reader pool) keep postponing the automatic checkpoint, so the WAL grows
    /// unbounded during active syncs; calling this after a sync run lets the
    /// WAL shrink back toward the autocheckpoint target. PASSIVE mode never
    /// blocks and simply gives up if readers are still active.
    pub fn checkpoint(&self) {
        if let Ok(connection) = self.connection.lock() {
            let _ = connection.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
    }

    pub fn insert_usage_events(&self, events: &[UsageEvent]) -> Result<usize, StorageError> {
        Ok(self.insert_usage_events_with_summary(events)?.inserted)
    }

    pub fn insert_usage_events_with_summary(
        &self,
        events: &[UsageEvent],
    ) -> Result<InsertSummary, StorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let mut statement = transaction.prepare_cached(
            "INSERT OR IGNORE INTO usage_events (
                id, provider, model, session_id, project_path, project_name, timestamp,
                input_tokens, cached_input_tokens, cache_creation_input_tokens, output_tokens,
                reasoning_tokens, total_tokens, reported_cost_usd, estimated_cost_usd,
                source_file, source_event_id, snapshot_scope, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        )?;
        let created_at = chrono::Utc::now().timestamp();
        let mut summary = InsertSummary::default();
        let mut hours = HashSet::new();
        for event in events {
            let inserted = statement.execute(params![
                event.id,
                event.provider.as_str(),
                event.model,
                event.session_id,
                event
                    .project_path
                    .as_ref()
                    .map(|value| value.to_string_lossy()),
                event.project_name,
                event.timestamp.timestamp(),
                to_sqlite_i64(event.input_tokens)?,
                to_sqlite_i64(event.cached_input_tokens)?,
                to_sqlite_i64(event.cache_creation_input_tokens)?,
                to_sqlite_i64(event.output_tokens)?,
                to_sqlite_i64(event.reasoning_tokens)?,
                to_sqlite_i64(event.total_tokens)?,
                event.reported_cost_usd,
                event.estimated_cost_usd,
                event
                    .source_file
                    .as_ref()
                    .map(|value| value.to_string_lossy()),
                event.source_event_id,
                event.snapshot_scope,
                created_at,
            ])?;
            if inserted > 0 {
                summary.inserted += inserted;
                summary.tokens_added = summary.tokens_added.saturating_add(event.total_tokens);
                hours.insert(hour_start(event.timestamp.timestamp()));
            }
        }
        drop(statement);
        touch_usage_hours(&transaction, hours)?;
        transaction.commit()?;
        Ok(summary)
    }

    pub fn upsert_usage_events_with_summary(
        &self,
        events: &[UsageEvent],
    ) -> Result<UpsertSummary, StorageError> {
        if events.is_empty() {
            return Ok(UpsertSummary::default());
        }
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let existing = ExistingEventIndex::load(&transaction, events)?;
        let summary = upsert_usage_events(&transaction, events, &existing)?;
        transaction.commit()?;
        Ok(summary)
    }

    pub fn replace_usage_events_for_source(
        &self,
        provider: Provider,
        source: &Path,
        since: Option<DateTime<Utc>>,
        events: &[UsageEvent],
    ) -> Result<UpsertSummary, StorageError> {
        self.replace_usage_events(provider, Some(source), since, None, events)
    }

    pub fn replace_usage_events_for_provider(
        &self,
        provider: Provider,
        since: Option<DateTime<Utc>>,
        events: &[UsageEvent],
    ) -> Result<UpsertSummary, StorageError> {
        self.replace_usage_events(provider, None, since, None, events)
    }

    pub fn replace_usage_events_for_provider_scoped(
        &self,
        provider: Provider,
        since: Option<DateTime<Utc>>,
        snapshot_scope: Option<&str>,
        events: &[UsageEvent],
    ) -> Result<UpsertSummary, StorageError> {
        self.replace_usage_events(provider, None, since, snapshot_scope, events)
    }

    fn replace_usage_events(
        &self,
        provider: Provider,
        source: Option<&Path>,
        since: Option<DateTime<Utc>>,
        snapshot_scope: Option<&str>,
        events: &[UsageEvent],
    ) -> Result<UpsertSummary, StorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let source = source.map(|value| value.to_string_lossy().to_string());
        if source.is_none()
            && let Some(snapshot_scope) = snapshot_scope
        {
            // Claim unscoped rows for this account before the window delete.
            transaction.execute(
                "UPDATE usage_events
                 SET snapshot_scope = ?2
                 WHERE provider = ?1 AND snapshot_scope IS NULL",
                params![provider.as_str(), snapshot_scope],
            )?;
        }
        // Only include active predicates so the planner can use
        // (provider, source_file) or (provider, timestamp) directly instead of
        // evaluating OR-NULL residuals per row. Predicates are kept as
        // (comparison, value) pairs so the window aggregate and the per-row
        // membership probe below can number their parameters independently.
        let mut predicates: Vec<(&str, Value)> =
            vec![("provider = ", Value::Text(provider.as_str().to_string()))];
        if let Some(source) = &source {
            predicates.push(("source_file = ", Value::Text(source.clone())));
        }
        if let Some(since) = since {
            predicates.push(("timestamp >= ", Value::Integer(since.timestamp())));
        }
        if let Some(snapshot_scope) = snapshot_scope {
            predicates.push(("snapshot_scope = ", Value::Text(snapshot_scope.to_string())));
        }
        let render_clause = |offset: usize| {
            predicates
                .iter()
                .enumerate()
                .map(|(index, (comparison, _))| format!("{comparison}?{}", index + offset))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let where_clause = render_clause(1);
        let params_vec = predicates
            .iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>();

        let identities = ExistingEventIndex::load(&transaction, events)?;
        // Sum the replaced window with one aggregate instead of buffering
        // every row id and token. Rows outside the window that the upsert
        // rewrites by identity also leave the snapshot, so count each
        // distinct one once — they are the only rows needing id probes.
        let window_tokens: i64 = transaction
            .prepare_cached(&format!(
                "SELECT COALESCE(SUM(total_tokens), 0) FROM usage_events WHERE {where_clause}"
            ))?
            .query_row(params_from_iter(params_vec.iter()), |row| row.get(0))?;
        let mut previous_tokens = from_sqlite_u64(window_tokens);
        let mut matched: HashMap<&str, i64> = HashMap::new();
        for event in events {
            if let Some((database_id, total)) = identities.get(event) {
                matched.entry(database_id).or_insert(total);
            }
        }
        if !matched.is_empty() {
            let exists_clause = format!("id = ?1 AND {}", render_clause(2));
            let mut exists_statement = transaction.prepare_cached(&format!(
                "SELECT EXISTS(SELECT 1 FROM usage_events WHERE {exists_clause})"
            ))?;
            let mut outside_ids = Vec::new();
            for database_id in matched.keys() {
                let mut bound = vec![Value::Text(database_id.to_string())];
                bound.extend(params_vec.iter().map(|value| (*value).clone()));
                let inside: bool =
                    exists_statement.query_row(params_from_iter(bound.iter()), |row| row.get(0))?;
                if !inside {
                    outside_ids.push(*database_id);
                }
            }
            for database_id in outside_ids {
                if let Some(total) = matched.get(database_id) {
                    previous_tokens = previous_tokens.saturating_add(from_sqlite_u64(*total));
                }
            }
        }
        transaction
            .prepare_cached(&format!("DELETE FROM usage_events WHERE {where_clause}"))?
            .execute(params_from_iter(params_vec.iter()))?;
        upsert_usage_events(&transaction, events, &identities)?;
        let inserted = events
            .iter()
            .filter(|event| identities.get(event).is_none())
            .count();
        let current_tokens = events.iter().fold(0_u64, |total, event| {
            total.saturating_add(event.total_tokens)
        });
        let summary = UpsertSummary {
            inserted,
            updated: events.len().saturating_sub(inserted),
            tokens_added: current_tokens.saturating_sub(previous_tokens),
        };
        transaction.commit()?;
        Ok(summary)
    }

    pub fn get_cursor(&self, path: &Path) -> Result<Option<FileCursor>, StorageError> {
        self.with_reader(|connection| {
            connection
                .prepare_cached(
                    "SELECT path, provider, file_identity, byte_offset, file_size, modified_at,
                        parser_version, last_event_hash, last_cumulative_json,
                        source_metadata_json, updated_at
                 FROM file_cursors WHERE path = ?1",
                )?
                .query_row(params![path.to_string_lossy()], cursor_from_row)
                .optional()
                .map_err(StorageError::from)
        })
    }

    /// Loads every cursor for one provider in a single query so sync loops do
    /// not pay a lock acquisition and statement run per source file.
    pub fn get_cursors_by_provider(
        &self,
        provider: Provider,
    ) -> Result<HashMap<String, FileCursor>, StorageError> {
        self.with_reader(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT path, provider, file_identity, byte_offset, file_size, modified_at,
                    parser_version, last_event_hash, last_cumulative_json,
                    source_metadata_json, updated_at
             FROM file_cursors WHERE provider = ?1",
            )?;
            let rows = statement.query_map(params![provider.as_str()], |row| {
                Ok((row.get::<_, String>(0)?, cursor_from_row(row)))
            })?;
            let mut cursors = HashMap::new();
            for row in rows {
                let (path, cursor) = row?;
                cursors.insert(path, cursor?);
            }
            Ok(cursors)
        })
    }

    pub fn upsert_cursor(&self, cursor: &FileCursor) -> Result<(), StorageError> {
        let connection = self.lock()?;
        let cumulative_json = cursor
            .last_cumulative
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let source_metadata_json = serde_json::to_string(&cursor.source_metadata)?;
        connection
            .prepare_cached(
                "INSERT INTO file_cursors (
                path, provider, file_identity, byte_offset, file_size, modified_at,
                parser_version, last_event_hash, last_cumulative_json, source_metadata_json,
                updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(path) DO UPDATE SET
                provider = excluded.provider,
                file_identity = excluded.file_identity,
                byte_offset = excluded.byte_offset,
                file_size = excluded.file_size,
                modified_at = excluded.modified_at,
                parser_version = excluded.parser_version,
                last_event_hash = excluded.last_event_hash,
                last_cumulative_json = excluded.last_cumulative_json,
                source_metadata_json = excluded.source_metadata_json,
                updated_at = excluded.updated_at",
            )?
            .execute(params![
                cursor.path.to_string_lossy(),
                cursor.provider.as_str(),
                cursor.file_identity,
                to_sqlite_i64(cursor.byte_offset)?,
                to_sqlite_i64(cursor.file_size)?,
                cursor.modified_at,
                i64::from(cursor.parser_version),
                cursor.last_event_hash,
                cumulative_json,
                source_metadata_json,
                cursor.updated_at,
            ])?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.with_reader(|connection| {
            connection
                .prepare_cached("SELECT value FROM app_settings WHERE key = ?1")?
                .query_row(params![key], |row| row.get(0))
                .optional()
                .map_err(StorageError::from)
        })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let connection = self.lock()?;
        connection
            .prepare_cached(
                "INSERT INTO app_settings(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![key, value])?;
        Ok(())
    }

    pub fn delete_usage_for_source(
        &self,
        path: &Path,
        provider: Provider,
    ) -> Result<usize, StorageError> {
        let connection = self.lock()?;
        connection
            .prepare_cached("DELETE FROM usage_events WHERE provider = ?1 AND source_file = ?2")?
            .execute(params![provider.as_str(), path.to_string_lossy()])
            .map_err(StorageError::from)
    }

    /// Transfer a moved local log without leaving its historical usage under two paths.
    pub fn relocate_usage_source(
        &self,
        provider: Provider,
        old_path: &Path,
        new_path: &Path,
    ) -> Result<(), StorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let old = old_path.to_string_lossy();
        let new = new_path.to_string_lossy();
        let has_origin: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM file_cursors WHERE provider = ?1 AND path = ?2)",
            params![provider.as_str(), old],
            |row| row.get(0),
        )?;
        if old_path == new_path || !has_origin {
            return Ok(());
        }
        // If an earlier sync already imported the destination, rebuild its tail
        // from the original cursor rather than retaining a duplicate snapshot.
        transaction.execute(
            "DELETE FROM usage_events WHERE provider = ?1 AND source_file = ?2",
            params![provider.as_str(), new],
        )?;
        transaction.execute(
            "DELETE FROM file_cursors WHERE provider = ?1 AND path = ?2",
            params![provider.as_str(), new],
        )?;
        transaction.execute(
            "UPDATE usage_events SET source_file = ?3 WHERE provider = ?1 AND source_file = ?2",
            params![provider.as_str(), old, new],
        )?;
        transaction.execute(
            "UPDATE file_cursors SET path = ?3 WHERE provider = ?1 AND path = ?2",
            params![provider.as_str(), old, new],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn clear_usage_and_cursors(&self) -> Result<(), StorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        // Truncate instead of rebuilding revisions for rows about to disappear.
        // The DDL is transactional: other writers never see a missing trigger.
        transaction.execute_batch(
            "DROP TRIGGER usage_hour_delete;
             DELETE FROM usage_events;
             DELETE FROM usage_hours;
             DELETE FROM file_cursors;",
        )?;
        migrations::create_usage_hour_triggers(&transaction)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn clear_usage_and_cursors_for_providers(
        &self,
        providers: &[Provider],
    ) -> Result<(), StorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        {
            let mut delete_usage =
                transaction.prepare_cached("DELETE FROM usage_events WHERE provider = ?1")?;
            let mut delete_cursors =
                transaction.prepare_cached("DELETE FROM file_cursors WHERE provider = ?1")?;
            for provider in providers {
                delete_usage.execute(params![provider.as_str()])?;
                delete_cursors.execute(params![provider.as_str()])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn list_usage_for_pricing(&self) -> Result<Vec<UsagePricingInput>, StorageError> {
        self.with_reader(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, provider, model, input_tokens, cached_input_tokens,
                    cache_creation_input_tokens, output_tokens, reasoning_tokens,
                    estimated_cost_usd
             FROM usage_events",
            )?;
            let rows = statement.query_map([], |row| {
                let provider_text: String = row.get(1)?;
                let provider = provider_text.parse::<Provider>().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
                    )
                })?;
                Ok(UsagePricingInput {
                    id: row.get(0)?,
                    provider,
                    model: row.get(2)?,
                    counts: TokenCounts {
                        input_tokens: from_sqlite_u64(row.get(3)?),
                        cached_input_tokens: from_sqlite_u64(row.get(4)?),
                        cache_creation_input_tokens: from_sqlite_u64(row.get(5)?),
                        output_tokens: from_sqlite_u64(row.get(6)?),
                        reasoning_tokens: from_sqlite_u64(row.get(7)?),
                        total_tokens: 0,
                    },
                    estimated_cost_usd: row.get(8)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from)
        })
    }

    pub fn update_estimated_costs(
        &self,
        updates: &[(String, Option<f64>)],
    ) -> Result<usize, StorageError> {
        if updates.is_empty() {
            return Ok(0);
        }
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // For a large catalog refresh, invalidate all hours once rather than
        // firing the update trigger on almost every turn. Keep small edits local.
        let bulk = updates.len() >= 512
            && updates.len() as i64
                > transaction.query_row("SELECT COUNT(*) / 2 FROM usage_events", [], |r| {
                    r.get::<_, i64>(0)
                })?;
        if bulk {
            transaction.execute("DROP TRIGGER usage_hour_update", [])?;
        }
        let mut changed = false;
        {
            let mut statement = transaction.prepare_cached(
                "UPDATE usage_events SET estimated_cost_usd = ?2
                 WHERE id = ?1 AND estimated_cost_usd IS NOT ?2",
            )?;
            for (id, cost) in updates {
                changed |= statement.execute(params![id, cost])? != 0;
            }
        }
        if bulk {
            if changed {
                transaction.execute(
                    "INSERT OR REPLACE INTO usage_hours(start) SELECT start FROM usage_hours",
                    [],
                )?;
            }
            migrations::create_usage_hour_triggers(&transaction)?;
        }
        transaction.commit()?;
        Ok(updates.len())
    }
}

const IDENTITY_QUERY_CHUNK: usize = 400;

/// (snapshot_scope, id, total_tokens) for one provider + source_event_id pair.
type ScopedEventRow = (Option<String>, String, i64);

struct ExistingEventIndex {
    by_id: HashMap<String, i64>,
    by_source: HashMap<String, HashMap<String, Vec<ScopedEventRow>>>,
}

impl ExistingEventIndex {
    fn load(transaction: &Transaction<'_>, events: &[UsageEvent]) -> Result<Self, StorageError> {
        let mut index = Self {
            by_id: HashMap::new(),
            by_source: HashMap::new(),
        };
        if events.is_empty() {
            return Ok(index);
        }
        let ids = events
            .iter()
            .map(|event| event.id.clone())
            .collect::<Vec<_>>();
        let source_ids = events
            .iter()
            .filter_map(|event| event.source_event_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        for chunk in ids.chunks(IDENTITY_QUERY_CHUNK) {
            index.extend_from_query(transaction, "id", chunk)?;
        }
        for chunk in source_ids.chunks(IDENTITY_QUERY_CHUNK) {
            index.extend_from_query(transaction, "source_event_id", chunk)?;
        }
        Ok(index)
    }

    fn extend_from_query(
        &mut self,
        transaction: &Transaction<'_>,
        column: &str,
        values: &[String],
    ) -> Result<(), StorageError> {
        if values.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "SELECT id, provider, source_event_id, snapshot_scope, total_tokens
             FROM usage_events WHERE {column} IN ({})",
            placeholders(values.len()),
        );
        let mut statement = transaction.prepare_cached(&sql)?;
        let rows = statement.query_map(params_from_iter(values), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (id, provider, source_event_id, snapshot_scope, total) = row?;
            if let Some(source_event_id) = source_event_id {
                self.by_source
                    .entry(provider)
                    .or_default()
                    .entry(source_event_id)
                    .or_default()
                    .push((snapshot_scope, id.clone(), total));
            }
            self.by_id.insert(id, total);
        }
        Ok(())
    }

    fn get<'a>(&'a self, event: &'a UsageEvent) -> Option<(&'a str, i64)> {
        if let Some(total) = self.by_id.get(&event.id) {
            return Some((event.id.as_str(), *total));
        }
        let source_event_id = event.source_event_id.as_deref()?;
        let candidates = self
            .by_source
            .get(event.provider.as_str())?
            .get(source_event_id)?;
        let mut null_scope = None;
        for (scope, id, tokens) in candidates {
            if scope.as_deref() == event.snapshot_scope.as_deref() {
                return Some((id.as_str(), *tokens));
            }
            if scope.is_none() {
                null_scope = Some((id.as_str(), *tokens));
            }
        }
        null_scope
    }
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}

fn cursor_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileCursor> {
    let provider_text: String = row.get(1)?;
    let provider = provider_text.parse::<Provider>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        )
    })?;
    let cumulative_json: Option<String> = row.get(8)?;
    let last_cumulative = cumulative_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    let source_metadata_json: Option<String> = row.get(9)?;
    let source_metadata = source_metadata_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?
        .unwrap_or_default();
    Ok(FileCursor {
        path: PathBuf::from(row.get::<_, String>(0)?),
        provider,
        file_identity: row.get(2)?,
        byte_offset: from_sqlite_u64(row.get(3)?),
        file_size: from_sqlite_u64(row.get(4)?),
        modified_at: row.get(5)?,
        parser_version: row.get::<_, i64>(6)?.max(0) as u32,
        last_event_hash: row.get(7)?,
        last_cumulative,
        source_metadata,
        updated_at: row.get(10)?,
    })
}

// Invalidate once per affected hour, not once for each turn of a long log.
// UPDATE/DELETE triggers also handle the previous timestamps of existing rows.
fn touch_usage_hours(
    transaction: &Transaction<'_>,
    hours: HashSet<i64>,
) -> Result<(), StorageError> {
    let mut statement =
        transaction.prepare_cached("INSERT OR REPLACE INTO usage_hours(start) VALUES (?1)")?;
    for hour in hours {
        statement.execute([hour])?;
    }
    Ok(())
}

fn upsert_usage_events(
    transaction: &Transaction<'_>,
    events: &[UsageEvent],
    existing: &ExistingEventIndex,
) -> Result<UpsertSummary, StorageError> {
    let mut statement = transaction.prepare_cached(
        "INSERT INTO usage_events (
            id, provider, model, session_id, project_path, project_name, timestamp,
            input_tokens, cached_input_tokens, cache_creation_input_tokens, output_tokens,
            reasoning_tokens, total_tokens, reported_cost_usd, estimated_cost_usd,
            source_file, source_event_id, snapshot_scope, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
        ON CONFLICT DO UPDATE SET
            id = excluded.id,
            provider = excluded.provider,
            model = excluded.model,
            session_id = excluded.session_id,
            project_path = excluded.project_path,
            project_name = excluded.project_name,
            timestamp = excluded.timestamp,
            input_tokens = excluded.input_tokens,
            cached_input_tokens = excluded.cached_input_tokens,
            cache_creation_input_tokens = excluded.cache_creation_input_tokens,
            output_tokens = excluded.output_tokens,
            reasoning_tokens = excluded.reasoning_tokens,
            total_tokens = excluded.total_tokens,
            reported_cost_usd = excluded.reported_cost_usd,
            estimated_cost_usd = excluded.estimated_cost_usd,
            source_file = excluded.source_file,
            source_event_id = excluded.source_event_id,
            snapshot_scope = excluded.snapshot_scope
        WHERE (id, provider, model, session_id, project_path, project_name, timestamp,
               input_tokens, cached_input_tokens, cache_creation_input_tokens,
               output_tokens, reasoning_tokens, total_tokens, reported_cost_usd,
               estimated_cost_usd, source_file, source_event_id, snapshot_scope)
          IS NOT (excluded.id, excluded.provider, excluded.model, excluded.session_id,
                  excluded.project_path, excluded.project_name, excluded.timestamp,
                  excluded.input_tokens, excluded.cached_input_tokens,
                  excluded.cache_creation_input_tokens, excluded.output_tokens,
                  excluded.reasoning_tokens, excluded.total_tokens, excluded.reported_cost_usd,
                  excluded.estimated_cost_usd, excluded.source_file, excluded.source_event_id,
                  excluded.snapshot_scope)",
    )?;
    let mut rekey = transaction
        .prepare_cached("UPDATE usage_events SET id = ?1, snapshot_scope = ?2 WHERE id = ?3")?;
    let created_at = chrono::Utc::now().timestamp();
    let mut summary = UpsertSummary::default();
    let mut hours = HashSet::new();
    for event in events {
        let existing_id = existing.get(event).map(|(id, _)| id);
        // Rekey NULL-scope official IDs so the scoped unique index updates in place.
        if let Some(existing_id) = existing_id
            && existing_id != event.id
        {
            rekey.execute(params![event.id, event.snapshot_scope, existing_id])?;
        }
        let changed = statement.execute(params![
            event.id,
            event.provider.as_str(),
            event.model,
            event.session_id,
            event
                .project_path
                .as_ref()
                .map(|value| value.to_string_lossy()),
            event.project_name,
            event.timestamp.timestamp(),
            to_sqlite_i64(event.input_tokens)?,
            to_sqlite_i64(event.cached_input_tokens)?,
            to_sqlite_i64(event.cache_creation_input_tokens)?,
            to_sqlite_i64(event.output_tokens)?,
            to_sqlite_i64(event.reasoning_tokens)?,
            to_sqlite_i64(event.total_tokens)?,
            event.reported_cost_usd,
            event.estimated_cost_usd,
            event
                .source_file
                .as_ref()
                .map(|value| value.to_string_lossy()),
            event.source_event_id,
            event.snapshot_scope,
            created_at,
        ])?;
        // A replay is a logical update for the sync summary, but needn't
        // rewrite the row or invalidate the hour when its values match.
        if changed > 0 {
            hours.insert(hour_start(event.timestamp.timestamp()));
        }
        if existing_id.is_some() {
            summary.updated += 1;
        } else {
            summary.inserted += 1;
            summary.tokens_added = summary.tokens_added.saturating_add(event.total_tokens);
        }
    }
    touch_usage_hours(transaction, hours)?;
    Ok(summary)
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsagePricingInput {
    pub id: String,
    pub provider: Provider,
    pub model: Option<String>,
    pub counts: TokenCounts,
    pub estimated_cost_usd: Option<f64>,
}

fn to_sqlite_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::NumericOverflow)
}

pub(crate) fn from_sqlite_u64(value: i64) -> u64 {
    value.max(0) as u64
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use chrono::Utc;
    use llmeter_core::{Provider, UsageEvent, UsageSnapshot};

    use super::*;
    use crate::{DashboardQuery, SessionLoad, SessionQuery, UsageRepository};

    fn event(id: &str, source_event_id: Option<&str>, total: u64) -> UsageEvent {
        UsageEvent {
            id: id.into(),
            provider: Provider::Codex,
            model: Some("gpt-5.4".into()),
            session_id: Some("session".into()),
            project_path: Some(PathBuf::from("/tmp/project")),
            project_name: Some("project".into()),
            timestamp: Utc::now(),
            input_tokens: total,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: total,
            reported_cost_usd: None,
            estimated_cost_usd: Some(0.1),
            source_file: Some(PathBuf::from("/tmp/session.jsonl")),
            source_event_id: source_event_id.map(str::to_string),
            snapshot_scope: None,
        }
    }

    fn overview(database: &Database) -> crate::Overview {
        UsageRepository::new(database.clone())
            .get_overview(
                chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                Utc::now() + chrono::Duration::days(1),
            )
            .unwrap()
    }

    #[test]
    fn pooled_readers_run_concurrently_with_writes() {
        let directory = std::env::temp_dir().join(format!(
            "llmeter-pool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let database = Database::open(directory.join("pool.db")).unwrap();

        let writer_db = database.clone();
        let writer = std::thread::spawn(move || {
            for round in 0..25_u32 {
                let batch = (0..20)
                    .map(|index| {
                        let mut item = event(
                            &format!("event-{round}-{index}"),
                            Some(&format!("official-{round}-{index}")),
                            10,
                        );
                        item.timestamp = Utc::now();
                        item
                    })
                    .collect::<Vec<_>>();
                writer_db.insert_usage_events_with_summary(&batch).unwrap();
            }
        });

        let reader_db = database.clone();
        let reader = std::thread::spawn(move || {
            let mut last_count = 0_u64;
            for _ in 0..50 {
                let repository = UsageRepository::new(reader_db.clone());
                let (snapshot, days, _, _) = repository
                    .load_overview_range(
                        chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                        Utc::now() + chrono::Duration::days(1),
                    )
                    .unwrap();
                assert_eq!(
                    snapshot.total_tokens,
                    days.iter().map(|d| d.total_tokens).sum::<u64>()
                );
                // Each committed batch is fully visible or not at all, and the
                // monotonic count proves readers never observe torn state.
                assert!(snapshot.event_count >= last_count);
                assert_eq!(snapshot.event_count % 20, 0);
                last_count = snapshot.event_count;
            }
        });

        writer.join().unwrap();
        reader.join().unwrap();
        assert_eq!(overview(&database).event_count, 500);
        let range = || {
            UsageRepository::new(database.clone())
                .load_overview_range(DateTime::UNIX_EPOCH, Utc::now() + chrono::Duration::days(1))
                .unwrap()
                .0
        };
        assert_eq!(range().event_count, 500);
        let other = Database::open(database.path()).unwrap();
        other
            .insert_usage_events(&[event("extra", None, 20)])
            .unwrap();
        assert_eq!(range().event_count, 501);
        // The second writer can also reprice or delete via SQL. Both
        // changes must invalidate the first connection's cached totals.
        other
            .update_estimated_costs(&[("extra".into(), Some(0.5))])
            .unwrap();
        let cost = range().estimated_cost_usd.unwrap();
        {
            let writer = other.lock().unwrap();
            writer
                .execute(
                    "UPDATE usage_events SET estimated_cost_usd = 1.5 WHERE id = 'extra'",
                    [],
                )
                .unwrap();
            assert!((range().estimated_cost_usd.unwrap() - cost - 1.).abs() < 1e-8);
            writer
                .execute("DELETE FROM usage_events WHERE id = 'extra'", [])
                .unwrap();
            assert_eq!(range().event_count, 500);
        }
        other.clear_usage_and_cursors().unwrap();
        assert_eq!(range(), crate::Overview::default());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn duplicate_event_id_and_source_id_do_not_double_count() {
        let database = Database::open_in_memory().unwrap();
        let first = event("one", Some("official-1"), 100);
        let duplicate_id = event("one", Some("official-1"), 100);
        let duplicate_source = event("different-id", Some("official-1"), 100);
        let summary = database
            .insert_usage_events_with_summary(&[first, duplicate_id, duplicate_source])
            .unwrap();
        assert_eq!(summary.inserted, 1);
        assert_eq!(summary.tokens_added, 100);

        let repository = UsageRepository::new(database);
        let start = chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        let overview = repository
            .get_overview(start, Utc::now() + chrono::Duration::seconds(1))
            .unwrap();
        assert_eq!(overview.total_tokens, 100);
        assert_eq!(overview.event_count, 1);
    }

    #[test]
    fn replay_only_invalidates_hours_with_real_changes() {
        let db = Database::open_in_memory().unwrap();
        let revisions = || {
            db.lock()
                .unwrap()
                .prepare("SELECT revision FROM usage_hours ORDER BY start")
                .unwrap()
                .query_map([], |row| row.get::<_, i64>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let mut first = event("one", Some("official-1"), 10);
        first.timestamp = DateTime::UNIX_EPOCH;
        let mut second = event("two", Some("official-2"), 20);
        second.timestamp = first.timestamp + chrono::Duration::hours(1);
        let mut events = vec![first, second];
        db.upsert_usage_events_with_summary(&events).unwrap();
        let before = revisions();
        let mut third = event("three", None, 30);
        third.timestamp = events[1].timestamp;
        events.push(third);
        let summary = db.upsert_usage_events_with_summary(&events).unwrap();
        assert_eq!(
            summary,
            UpsertSummary {
                inserted: 1,
                updated: 2,
                tokens_added: 30
            }
        );
        let after = revisions();
        assert_eq!(after[0], before[0], "unchanged history was rewritten");
        assert_ne!(after[1], before[1]);

        // No token change, but NULL transitions, IDs and costs still matter.
        let repo = UsageRepository::new(db.clone());
        let range = || {
            repo.load_overview_range(
                DateTime::UNIX_EPOCH,
                DateTime::UNIX_EPOCH + chrono::Duration::hours(1),
            )
            .unwrap()
        };
        assert_eq!(range().0.estimated_cost_usd, Some(0.1));
        events[0].model = None;
        events[0].reported_cost_usd = Some(0.5);
        db.upsert_usage_events_with_summary(&events).unwrap();
        assert_eq!(range().0.estimated_cost_usd, Some(0.5));
        assert_eq!(range().3[0].model, "Unknown");
        assert_eq!(revisions()[1], after[1]);
        events[0].source_event_id = Some("new-source".into());
        db.upsert_usage_events_with_summary(&events).unwrap();
        assert_eq!(
            db.insert_usage_events(&[event("alias", Some("new-source"), 10)])
                .unwrap(),
            0
        );
    }

    #[test]
    fn upsert_rekeys_an_existing_official_event_after_its_source_path_changes() {
        let database = Database::open_in_memory().unwrap();
        let mut original = event("legacy-path-id", Some("official-1"), 100);
        original.source_file = Some(PathBuf::from("/old/snapshot.json"));
        database
            .upsert_usage_events_with_summary(&[original])
            .unwrap();

        let mut moved = event("stable-official-id", Some("official-1"), 120);
        moved.source_file = Some(PathBuf::from("/new/snapshot.json"));
        let summary = database.upsert_usage_events_with_summary(&[moved]).unwrap();

        assert_eq!(summary.inserted, 0);
        assert_eq!(summary.updated, 1);
        assert_eq!(summary.tokens_added, 0);
        let usage = database.list_usage_for_pricing().unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].id, "stable-official-id");
        let overview = UsageRepository::new(database)
            .get_overview(
                chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                Utc::now() + chrono::Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(overview.event_count, 1);
        assert_eq!(overview.total_tokens, 120);
    }

    #[test]
    fn bulk_repricing_restores_invalidation_on_rollback_and_commit() {
        let db = Database::open_in_memory().unwrap();
        let events = (0..512)
            .map(|n| {
                let mut turn = event(&n.to_string(), None, 10);
                turn.estimated_cost_usd = None;
                turn
            })
            .collect::<Vec<_>>();
        db.insert_usage_events(&events).unwrap();
        let repo = UsageRepository::new(db.clone());
        let cached_cost = || {
            repo.load_overview_range(DateTime::UNIX_EPOCH, Utc::now() + chrono::Duration::days(1))
                .unwrap()
                .0
                .estimated_cost_usd
        };
        assert_eq!(cached_cost(), None);
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_price BEFORE UPDATE ON usage_events
             WHEN NEW.estimated_cost_usd < 0
             BEGIN SELECT RAISE(ABORT, 'negative test price'); END;",
            )
            .unwrap();
        let mut prices = events
            .into_iter()
            .map(|e| (e.id, Some(0.25)))
            .collect::<Vec<_>>();
        prices[256].1 = Some(-1.0);
        let err = db.update_estimated_costs(&prices).unwrap_err();
        assert!(err.to_string().contains("negative test price"));
        assert_eq!(overview(&db).estimated_cost_usd, None, "no partial write");
        db.update_estimated_costs(&[("0".into(), Some(0.5))])
            .unwrap();
        assert_eq!(cached_cost(), Some(0.5));

        prices[256].1 = Some(0.25);
        db.update_estimated_costs(&prices).unwrap();
        assert_eq!(cached_cost(), Some(128.0));
        db.update_estimated_costs(&[("0".into(), Some(0.5))])
            .unwrap();
        assert_eq!(cached_cost(), Some(128.25));
    }

    #[test]
    fn batch_edits_refresh_shared_hours_and_remove_empty_ones() {
        let db = Database::open_in_memory().unwrap();
        let repo = UsageRepository::new(db.clone());
        let totals = || {
            repo.load_overview_range(
                DateTime::UNIX_EPOCH,
                DateTime::UNIX_EPOCH + chrono::Duration::days(1),
            )
            .unwrap()
            .0
        };
        let mut one = event("one", None, 10);
        one.timestamp = DateTime::UNIX_EPOCH;
        let mut two = event("two", None, 20);
        two.timestamp = DateTime::UNIX_EPOCH;
        two.provider = Provider::Claude;
        let mut three = event("three", None, 30);
        three.timestamp = DateTime::UNIX_EPOCH + chrono::Duration::hours(1);
        db.insert_usage_events(&[one, two, three]).unwrap();
        assert_eq!(totals().total_tokens, 60);
        db.update_estimated_costs(&[
            ("one".into(), Some(0.5)),
            ("two".into(), None),
            ("three".into(), Some(0.25)),
        ])
        .unwrap();
        assert_eq!(totals().estimated_cost_usd, Some(0.75));
        db.clear_usage_and_cursors_for_providers(&[Provider::Codex])
            .unwrap();
        assert_eq!(totals().total_tokens, 20);
        assert_eq!(totals().estimated_cost_usd, None);
        assert_eq!(
            db.delete_usage_for_source(Path::new("/tmp/session.jsonl"), Provider::Claude)
                .unwrap(),
            1
        );
        assert_eq!(totals().event_count, 0);
        let remaining: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM usage_hours", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn provider_scoped_clear_preserves_remote_usage_and_cursors() {
        let database = Database::open_in_memory().unwrap();
        let local_path = PathBuf::from("/tmp/local.jsonl");
        let remote_path = PathBuf::from("/tmp/remote.json");
        let mut local = event("local", Some("local"), 10);
        local.source_file = Some(local_path.clone());
        let mut remote = event("remote", Some("remote"), 20);
        remote.provider = Provider::Trae;
        remote.source_file = Some(remote_path.clone());
        database.insert_usage_events(&[local, remote]).unwrap();
        database
            .upsert_cursor(&FileCursor::new(local_path.clone(), Provider::Codex, 1))
            .unwrap();
        database
            .upsert_cursor(&FileCursor::new(remote_path.clone(), Provider::Trae, 1))
            .unwrap();

        database
            .clear_usage_and_cursors_for_providers(&[Provider::Codex])
            .unwrap();

        assert!(database.get_cursor(&local_path).unwrap().is_none());
        assert!(database.get_cursor(&remote_path).unwrap().is_some());
        let overview = UsageRepository::new(database)
            .get_overview(
                chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                Utc::now() + chrono::Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(overview.event_count, 1);
        assert_eq!(overview.total_tokens, 20);
    }

    #[test]
    fn snapshot_replacement_is_authoritative_for_the_entire_source() {
        let database = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut old = event("old", Some("old"), 10);
        old.timestamp = now - chrono::Duration::days(10);
        let mut covered = event("covered", Some("covered"), 20);
        covered.timestamp = now - chrono::Duration::days(2);
        database.insert_usage_events(&[old, covered]).unwrap();

        let mut replacement = event("replacement", Some("replacement"), 30);
        replacement.timestamp = now - chrono::Duration::days(3);
        let first = database
            .replace_usage_events_for_source(
                Provider::Codex,
                Path::new("/tmp/session.jsonl"),
                None,
                std::slice::from_ref(&replacement),
            )
            .unwrap();
        assert_eq!(first.inserted, 1);
        assert_eq!(first.tokens_added, 0);
        let second = database
            .replace_usage_events_for_source(
                Provider::Codex,
                Path::new("/tmp/session.jsonl"),
                None,
                std::slice::from_ref(&replacement),
            )
            .unwrap();
        assert_eq!(second.inserted, 0);
        assert_eq!(second.updated, 1);
        assert_eq!(second.tokens_added, 0);

        let overview = UsageRepository::new(database.clone())
            .get_overview(
                chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                now + chrono::Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(overview.event_count, 1);
        assert_eq!(overview.total_tokens, 30);

        database
            .replace_usage_events_for_source(
                Provider::Codex,
                Path::new("/tmp/session.jsonl"),
                None,
                &[],
            )
            .unwrap();
        let overview = UsageRepository::new(database)
            .get_overview(
                chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                now + chrono::Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(overview.event_count, 0);
        assert_eq!(overview.total_tokens, 0);
    }

    #[test]
    fn empty_snapshot_window_clears_covered_rows_and_preserves_older_history() {
        let database = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut old = event("old", Some("old"), 10);
        old.timestamp = now - chrono::Duration::days(10);
        let mut covered = event("covered", Some("covered"), 20);
        covered.timestamp = now - chrono::Duration::days(2);
        database.insert_usage_events(&[old, covered]).unwrap();

        database
            .replace_usage_events_for_source(
                Provider::Codex,
                Path::new("/tmp/session.jsonl"),
                Some(now - chrono::Duration::days(3)),
                &[],
            )
            .unwrap();

        let overview = UsageRepository::new(database)
            .get_overview(
                chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                now + chrono::Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(overview.event_count, 1);
        assert_eq!(overview.total_tokens, 10);
    }

    #[test]
    fn provider_snapshot_window_cleans_covered_rows_from_old_source_paths() {
        let database = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut historical = event("historical", Some("historical"), 10);
        historical.provider = Provider::Trae;
        historical.source_file = Some(PathBuf::from("/old/trae/storage.json"));
        historical.timestamp = now - chrono::Duration::days(40);
        let mut stale = event("stale", Some("stale"), 20);
        stale.provider = Provider::Trae;
        stale.source_file = Some(PathBuf::from("/old/trae/storage.json"));
        stale.timestamp = now - chrono::Duration::days(2);
        let mut unrelated = event("unrelated", Some("unrelated"), 30);
        unrelated.provider = Provider::Cursor;
        unrelated.source_file = Some(PathBuf::from("/cursor/state.vscdb"));
        unrelated.timestamp = now - chrono::Duration::days(2);
        database
            .insert_usage_events(&[historical, stale, unrelated])
            .unwrap();

        database
            .replace_usage_events_for_provider(
                Provider::Trae,
                Some(now - chrono::Duration::days(30)),
                &[],
            )
            .unwrap();

        let overview = UsageRepository::new(database)
            .get_overview(
                chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                now + chrono::Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(overview.event_count, 2);
        assert_eq!(overview.total_tokens, 40);
    }

    #[test]
    fn scoped_remote_snapshots_keep_accounts_separate() {
        let database = Database::open_in_memory().unwrap();
        let mut account_a = event("cursor-a", Some("session-1"), 10);
        account_a.provider = Provider::Cursor;
        account_a.snapshot_scope = Some("account-a".into());
        let mut account_b = event("cursor-b", Some("session-1"), 20);
        account_b.provider = Provider::Cursor;
        account_b.snapshot_scope = Some("account-b".into());

        database
            .replace_usage_events_for_provider_scoped(
                Provider::Cursor,
                None,
                Some("account-a"),
                std::slice::from_ref(&account_a),
            )
            .unwrap();
        database
            .replace_usage_events_for_provider_scoped(
                Provider::Cursor,
                None,
                Some("account-b"),
                std::slice::from_ref(&account_b),
            )
            .unwrap();
        assert_eq!(overview(&database).total_tokens, 30);

        account_b.total_tokens = 3;
        account_b.input_tokens = 3;
        database
            .replace_usage_events_for_provider_scoped(
                Provider::Cursor,
                None,
                Some("account-b"),
                std::slice::from_ref(&account_b),
            )
            .unwrap();
        assert_eq!(overview(&database).total_tokens, 13);

        database
            .replace_usage_events_for_provider_scoped(
                Provider::Cursor,
                None,
                Some("account-a"),
                &[],
            )
            .unwrap();
        assert_eq!(overview(&database).total_tokens, 3);
    }

    #[test]
    fn reported_cost_takes_priority_in_usage_aggregates() {
        let database = Database::open_in_memory().unwrap();
        let mut usage = event("reported", Some("reported-1"), 100);
        usage.cached_input_tokens = 60;
        usage.cache_creation_input_tokens = 7;
        usage.reported_cost_usd = Some(0.25);
        usage.estimated_cost_usd = Some(9.0);
        database.insert_usage_events(&[usage]).unwrap();

        let repository = UsageRepository::new(database);
        let start = chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        let end = Utc::now() + chrono::Duration::seconds(1);
        assert_eq!(
            repository
                .get_overview(start, end)
                .unwrap()
                .estimated_cost_usd,
            Some(0.25)
        );
        assert_eq!(
            repository.get_daily_usage(start, end).unwrap()[0].estimated_cost_usd,
            Some(0.25)
        );
        let provider_usage = &repository.get_provider_usage(start, end).unwrap()[0];
        assert_eq!(provider_usage.cached_input_tokens, 60);
        assert_eq!(provider_usage.cache_creation_input_tokens, 7);
        assert_eq!(provider_usage.estimated_cost_usd, Some(0.25));
        assert_eq!(
            repository.get_model_usage(start, end).unwrap()[0].estimated_cost_usd,
            Some(0.25)
        );
        assert_eq!(
            repository.get_project_usage(start, end).unwrap()[0].estimated_cost_usd,
            Some(0.25)
        );
        assert_eq!(
            repository.get_sessions().unwrap()[0].estimated_cost_usd,
            Some(0.25)
        );
    }

    #[test]
    fn cursor_round_trip_preserves_identity_offset_cumulative_state_and_metadata() {
        let database = Database::open_in_memory().unwrap();
        let mut cursor = FileCursor::new(PathBuf::from("/tmp/session.jsonl"), Provider::Codex, 7);
        cursor.file_identity = Some("dev:ino".into());
        cursor.byte_offset = 42;
        cursor.file_size = 50;
        cursor.last_cumulative = Some(UsageSnapshot {
            input_tokens: 40,
            total_tokens: 42,
            ..Default::default()
        });
        cursor.source_metadata.model = Some("gpt-5.6-sol".into());
        cursor.source_metadata.project_path = Some(PathBuf::from("/tmp/project"));
        database.upsert_cursor(&cursor).unwrap();
        assert_eq!(database.get_cursor(&cursor.path).unwrap(), Some(cursor));
    }

    #[test]
    fn sessions_are_aggregated_from_usage_events() {
        let database = Database::open_in_memory().unwrap();
        let started = Utc::now();
        let mut first = event("one", Some("a"), 100);
        first.timestamp = started;
        first.session_id =
            Some("rollout-2026-08-14T15-01-51-019fff13-bd73-7c71-a844-4dbe59993141".into());
        first.project_name = Some("fe-ai-nexus".into());
        let mut second = event("two", Some("b"), 50);
        second.timestamp = started + chrono::Duration::minutes(12);
        second.session_id = first.session_id.clone();
        second.project_name = Some("fe-ai-nexus".into());
        database
            .insert_usage_events_with_summary(&[first, second])
            .unwrap();

        let sessions = UsageRepository::new(database).get_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title(), "fe-ai-nexus");
        assert_eq!(sessions[0].turn_count, 2);
        assert_eq!(sessions[0].total_tokens, 150);
        assert_eq!(
            sessions[0].resume_command().as_deref(),
            Some("codex resume 019fff13-bd73-7c71-a844-4dbe59993141")
        );
    }

    #[test]
    fn project_usage_merges_same_name_across_worktree_paths() {
        let database = Database::open_in_memory().unwrap();
        let started = Utc::now() - chrono::Duration::hours(1);
        let mut main = event("main", Some("a"), 100);
        main.timestamp = started;
        main.project_name = Some("workstation-web".into());
        main.project_path = Some(PathBuf::from(
            "/Users/liulang/WebstormProjects/workstation-web",
        ));
        let mut worktree = event("worktree", Some("b"), 50);
        worktree.timestamp = started + chrono::Duration::minutes(5);
        worktree.project_name = Some("workstation-web".into());
        worktree.project_path = Some(PathBuf::from(
            "/Users/liulang/WebstormProjects/worktrees/workstation-web/loyal-yak/workstation-web",
        ));
        let mut other = event("other", Some("c"), 25);
        other.timestamp = started + chrono::Duration::minutes(6);
        other.project_name = Some("llmeter".into());
        other.project_path = Some(PathBuf::from("/Users/liulang/lang-projects/llmeter"));
        database
            .insert_usage_events_with_summary(&[main, worktree, other])
            .unwrap();

        let start = chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        let projects = UsageRepository::new(database)
            .get_project_usage(start, Utc::now() + chrono::Duration::seconds(1))
            .unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].project_name, "workstation-web");
        assert_eq!(projects[0].total_tokens, 150);
        assert_eq!(projects[1].project_name, "llmeter");
        assert_eq!(projects[1].total_tokens, 25);
    }

    #[test]
    fn dashboard_load_matches_individual_queries() {
        let database = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut today = event("today", Some("t"), 10);
        today.timestamp = now;
        let mut week = event("week", Some("w"), 20);
        week.timestamp = now - chrono::Duration::days(3);
        week.provider = Provider::Claude;
        let mut month = event("month", Some("m"), 30);
        month.timestamp = now - chrono::Duration::days(20);
        month.provider = Provider::Pi;
        database.insert_usage_events(&[today, week, month]).unwrap();

        let repository = UsageRepository::new(database);
        let end = now + chrono::Duration::seconds(1);
        let today_start = now - chrono::Duration::hours(1);
        let seven_start = now - chrono::Duration::days(7);
        let thirty_start = now - chrono::Duration::days(30);
        let loaded = repository
            .load_dashboard(DashboardQuery {
                today_start,
                seven_start,
                thirty_start,
                heatmap_start: now - chrono::Duration::days(147),
                overview_start: thirty_start,
                overview_end: end,
                now_end: end,
                session_load: SessionLoad::ListAndCount(SessionQuery::default()),
            })
            .unwrap();

        assert_eq!(
            loaded.today.total_tokens,
            repository
                .get_overview(today_start, end)
                .unwrap()
                .total_tokens
        );
        assert_eq!(
            loaded.seven_days.total_tokens,
            repository
                .get_overview(seven_start, end)
                .unwrap()
                .total_tokens
        );
        assert_eq!(
            loaded.thirty_days.total_tokens,
            repository
                .get_overview(thirty_start, end)
                .unwrap()
                .total_tokens
        );
        assert_eq!(loaded.session_count, 3);
        assert_eq!(loaded.sessions.len(), 3);
        assert_eq!(loaded.providers.len(), 3);

        let skipped = repository
            .load_dashboard(DashboardQuery {
                today_start,
                seven_start,
                thirty_start,
                heatmap_start: now - chrono::Duration::days(147),
                overview_start: thirty_start,
                overview_end: end,
                now_end: end,
                session_load: SessionLoad::Skip,
            })
            .unwrap();
        assert_eq!(skipped.session_count, 0);
        assert!(skipped.sessions.is_empty());
        assert_eq!(skipped.today.total_tokens, loaded.today.total_tokens);
    }

    #[test]
    fn dashboard_tracks_moving_windows_and_usage_edits() {
        use chrono::Duration;
        let db = Database::open_in_memory().unwrap();
        let end = chrono::DateTime::from_timestamp(1_798_632_000, 0).unwrap();
        let query = DashboardQuery {
            today_start: end - Duration::hours(12),
            seven_start: end - Duration::days(7),
            thirty_start: end - Duration::days(30),
            heatmap_start: end - Duration::days(147),
            overview_start: end - Duration::days(1),
            overview_end: end,
            now_end: end,
            session_load: SessionLoad::Count,
        };
        let mut events = Vec::new();
        for (i, day) in [40, 30, 7, 1, 0].into_iter().enumerate() {
            for second in [-15, 0, 15, 30] {
                let id = format!("{i}-{second}");
                let mut e = event(&id, Some(&id), 30 + i as u64);
                e.timestamp = end - Duration::days(day) + Duration::seconds(second);
                e.session_id = Some(format!("s{}", i % 2));
                e.model = (i != 2).then(|| format!("m{i}"));
                e.estimated_cost_usd = (i != 2).then_some(0.25);
                e.reported_cost_usd = (second == 0).then_some(0.5);
                e.reasoning_tokens = 1;
                e.cached_input_tokens = 2;
                e.cache_creation_input_tokens = 3;
                e.output_tokens = 4;
                events.push(e);
            }
        }
        db.insert_usage_events(&events).unwrap();
        let check = |q: DashboardQuery| {
            // The app constructs a new repository for every refresh.
            let repo = UsageRepository::new(db.clone());
            let d = repo.load_dashboard(q).unwrap();
            let overview = |start| repo.get_overview(start, q.now_end).unwrap();
            assert_eq!(d.today, overview(q.today_start));
            assert_eq!(d.seven_days, overview(q.seven_start));
            assert_eq!(d.thirty_days, overview(q.thirty_start));
            let (start, stop) = (q.overview_start, q.overview_end);
            assert_eq!(
                d.overview,
                repo.get_overview(start, stop.min(q.now_end)).unwrap()
            );
            assert_eq!(d.overview_daily, repo.get_daily_usage(start, stop).unwrap());
            assert_eq!(
                d.overview_providers,
                repo.get_provider_usage(start, stop).unwrap()
            );
            assert_eq!(
                d.overview_models,
                repo.get_model_usage(start, stop).unwrap()
            );
            assert_eq!(
                d.providers,
                repo.get_provider_usage(q.thirty_start, q.now_end).unwrap()
            );
            assert_eq!(
                d.models,
                repo.get_model_usage(q.thirty_start, q.now_end).unwrap()
            );
            assert_eq!(
                d.projects,
                repo.get_project_usage(q.thirty_start, q.now_end).unwrap()
            );
            assert_eq!(
                d.heatmap_daily,
                repo.get_daily_usage(q.heatmap_start, q.now_end).unwrap()
            );
            assert_eq!(
                d.heatmap_models,
                repo.get_daily_model_usage(q.heatmap_start, q.now_end)
                    .unwrap()
            );
            assert_eq!(d.session_count, repo.get_sessions().unwrap().len() as u64);
            assert_eq!(
                repo.load_overview_range(start, stop).unwrap(),
                (
                    repo.get_overview(start, stop).unwrap(),
                    d.overview_daily,
                    d.overview_providers,
                    d.overview_models,
                )
            );
        };
        check(query);
        check(DashboardQuery {
            overview_start: end - Duration::minutes(1),
            overview_end: end + Duration::minutes(1),
            ..query
        });
        check(DashboardQuery {
            seven_start: query.seven_start + Duration::seconds(20),
            thirty_start: query.thirty_start + Duration::seconds(20),
            now_end: end + Duration::seconds(20),
            ..query
        });
        let mut changed = events[5].clone();
        changed.timestamp = end - Duration::seconds(10);
        changed.session_id = None;
        changed.project_name = Some("moved".into());
        changed.reported_cost_usd = None;
        db.upsert_usage_events_with_summary(&[changed.clone()])
            .unwrap();
        check(query);
        db.update_estimated_costs(&[(changed.id, Some(12.5))])
            .unwrap();
        check(query);
        db.replace_usage_events_for_provider(Provider::Codex, Some(end - Duration::days(10)), &[])
            .unwrap();
        check(query);
        db.clear_usage_and_cursors().unwrap();
        check(query);
        db.insert_usage_events(&events[..3]).unwrap();
        check(query);
    }

    #[test]
    fn clearing_then_reusing_an_hour_cannot_reuse_cached_totals() {
        let db = Database::open_in_memory().unwrap();
        let repo = UsageRepository::new(db.clone());
        let totals = || {
            repo.load_overview_range(DateTime::UNIX_EPOCH, Utc::now() + chrono::Duration::days(1))
                .unwrap()
                .0
                .total_tokens
        };
        let mut turn = event("same", None, 10);
        db.insert_usage_events(&[turn.clone()]).unwrap();
        assert_eq!(totals(), 10);
        db.clear_usage_and_cursors().unwrap();
        let remaining: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM usage_hours", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
        // No intervening read: the cache still knows the original hour.
        turn.total_tokens = 20;
        db.insert_usage_events(&[turn]).unwrap();
        assert_eq!(totals(), 20);
    }

    #[test]
    fn counting_sessions_outside_dashboard_dates_needs_no_calendar_conversion() {
        let db = Database::open_in_memory().unwrap();
        let mut future = event("future", None, 10);
        // Valid in chrono, but outside SQLite's local calendar.
        future.timestamp = DateTime::from_timestamp(253_402_300_800, 0).unwrap();
        let mut past = event("past", None, 20);
        past.timestamp = DateTime::from_timestamp(-1, 0).unwrap();
        past.session_id = None;
        past.source_file = None;
        db.insert_usage_events(&[future, past]).unwrap();
        let start = DateTime::from_timestamp(-3600, 0).unwrap();
        let data = UsageRepository::new(db)
            .load_dashboard(DashboardQuery {
                today_start: start,
                seven_start: start,
                thirty_start: start,
                heatmap_start: start,
                overview_start: start,
                overview_end: DateTime::UNIX_EPOCH,
                now_end: DateTime::UNIX_EPOCH,
                session_load: SessionLoad::Count,
            })
            .unwrap();
        assert_eq!(data.session_count, 2);
        assert_eq!(data.overview.total_tokens, 20);
    }

    #[test]
    fn sessions_match_sql_across_hours_filters_and_edits() {
        let db = Database::open_in_memory().unwrap();
        let repo = UsageRepository::new(db.clone());
        let cutoff = DateTime::from_timestamp(7200, 0).unwrap();
        let check = || {
            for provider in [None, Some(Provider::Claude), Some(Provider::Codex)] {
                for ended_after in [None, Some(cutoff)] {
                    let query = SessionQuery {
                        provider,
                        ended_after,
                    };
                    let expected = db
                        .with_reader(|conn| crate::usage_repository::query_sessions(conn, query))
                        .unwrap();
                    assert_eq!(repo.get_sessions_matching(query).unwrap(), expected);
                }
            }
        };
        check();
        assert!(repo.get_session_providers().unwrap().is_empty());
        let mut events = Vec::new();
        for (id, time) in [
            ("early", -1),
            ("last", 7200),
            ("no-id", 7800),
            ("same-file", 7900),
            ("no-file", 8000),
            ("other", 7100),
            ("path", 7300),
        ] {
            let mut e = event(id, Some(id), 15);
            e.timestamp = DateTime::from_timestamp(time, 0).unwrap();
            e.estimated_cost_usd = None;
            e.model = None;
            match id {
                "early" => {
                    e.model = Some("z".into());
                    e.estimated_cost_usd = Some(0.25);
                }
                "last" => {
                    e.model = Some("a".into());
                    e.reported_cost_usd = Some(0.5);
                    e.estimated_cost_usd = Some(8.0);
                }
                "no-id" | "same-file" => e.session_id = None,
                "no-file" => {
                    e.session_id = None;
                    e.source_file = None;
                    e.project_name = None;
                    e.project_path = None;
                }
                "other" => e.provider = Provider::Claude,
                "path" => e.project_path = Some("/other".into()),
                _ => unreachable!(),
            }
            events.push(e);
        }
        db.insert_usage_events(&events).unwrap();
        check();
        let latest = &mut events[1];
        latest.timestamp = cutoff - chrono::Duration::seconds(1);
        latest.reported_cost_usd = None;
        db.upsert_usage_events_with_summary(std::slice::from_ref(latest))
            .unwrap();
        check();
        db.clear_usage_and_cursors().unwrap();
        check();
    }

    #[test]
    fn session_identity_matches_sql_when_latest_turns_tie() {
        let db = Database::open_in_memory().unwrap();
        let mut explicit = event("explicit", Some("explicit"), 1);
        explicit.source_file = Some("session".into());
        explicit.model = Some("z".into());
        let mut implicit = explicit.clone();
        implicit.id = "implicit".into();
        implicit.source_event_id = Some("implicit".into());
        implicit.session_id = None;
        implicit.model = Some("a".into());
        db.insert_usage_events(&[explicit, implicit]).unwrap();
        let expected = db
            .with_reader(|conn| {
                crate::usage_repository::query_sessions(conn, SessionQuery::default())
            })
            .unwrap();
        assert_eq!(UsageRepository::new(db).get_sessions().unwrap(), expected);
    }

    #[test]
    fn sessions_can_be_filtered_by_provider_and_end_time() {
        let database = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut recent_codex = event("recent-codex", Some("a"), 10);
        recent_codex.timestamp = now;
        recent_codex.session_id = Some("codex-new".into());
        let mut old_codex = event("old-codex", Some("b"), 20);
        old_codex.timestamp = now - chrono::Duration::days(40);
        old_codex.session_id = Some("codex-old".into());
        let mut recent_claude = event("recent-claude", Some("c"), 30);
        recent_claude.provider = Provider::Claude;
        recent_claude.timestamp = now - chrono::Duration::days(2);
        recent_claude.session_id = Some("claude-new".into());
        database
            .insert_usage_events(&[recent_codex, old_codex, recent_claude])
            .unwrap();

        let repository = UsageRepository::new(database);
        assert_eq!(repository.get_sessions().unwrap().len(), 3);
        assert_eq!(
            repository
                .get_sessions_matching(SessionQuery {
                    provider: Some(Provider::Codex),
                    ended_after: None,
                })
                .unwrap()
                .len(),
            2
        );
        let recent = repository
            .get_sessions_matching(SessionQuery {
                provider: Some(Provider::Codex),
                ended_after: Some(now - chrono::Duration::days(7)),
            })
            .unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].session_id.as_deref(), Some("codex-new"));
        assert_eq!(
            repository
                .load_dashboard(DashboardQuery {
                    today_start: now - chrono::Duration::hours(1),
                    seven_start: now - chrono::Duration::days(7),
                    thirty_start: now - chrono::Duration::days(30),
                    heatmap_start: now - chrono::Duration::days(147),
                    overview_start: now - chrono::Duration::days(30),
                    overview_end: now + chrono::Duration::seconds(1),
                    now_end: now + chrono::Duration::seconds(1),
                    session_load: SessionLoad::ListAndCount(SessionQuery {
                        provider: Some(Provider::Claude),
                        ended_after: None,
                    }),
                })
                .unwrap()
                .session_count,
            3,
            "overview conversation count stays unfiltered"
        );
        assert_eq!(
            repository.get_session_providers().unwrap(),
            vec![Provider::Claude, Provider::Codex]
        );
    }

    #[test]
    fn get_half_hour_usage_groups_events_by_local_thirty_minute_slot() {
        let database = Database::open_in_memory().unwrap();
        let repository = UsageRepository::new(database.clone());
        let day = chrono::Local::now().date_naive();
        let local_at = |hour: u32, minute: u32| {
            use chrono::TimeZone;
            let naive = day.and_hms_opt(hour, minute, 0).unwrap();
            chrono::Local
                .from_local_datetime(&naive)
                .earliest()
                .unwrap()
                .with_timezone(&Utc)
        };
        let start = local_at(0, 0);
        let end = start + chrono::Duration::days(1);

        let make_event = |id: &str, hour: u32, minute: u32, tokens: u64, cost: f64| {
            let mut item = event(id, Some(id), tokens);
            item.timestamp = local_at(hour, minute);
            item.estimated_cost_usd = Some(cost);
            item
        };
        database
            .insert_usage_events(&[
                make_event("e1", 0, 5, 100, 0.1),
                make_event("e2", 0, 29, 250, 0.25),
                make_event("e3", 0, 30, 400, 0.4),
                make_event("e4", 14, 45, 900, 0.9),
            ])
            .unwrap();

        let slots = repository.get_half_hour_usage(start, end).unwrap();
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0].slot, 0);
        assert_eq!(slots[0].total_tokens, 350);
        assert!((slots[0].estimated_cost_usd.unwrap() - 0.35).abs() < 1e-9);
        assert_eq!(slots[1].slot, 1);
        assert_eq!(slots[1].total_tokens, 400);
        assert_eq!(slots[2].slot, 29);
        assert_eq!(slots[2].total_tokens, 900);
    }
}
