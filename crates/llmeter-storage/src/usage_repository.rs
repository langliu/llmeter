mod hours;

pub(crate) use hours::{HourCache, hour_start};

use std::{borrow::Cow, path::Path};

use chrono::{DateTime, Utc};
use llmeter_core::Provider;
use rusqlite::{Connection, params, params_from_iter, types::Value};

use crate::{Database, StorageError, database::from_sqlite_u64};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Overview {
    pub event_count: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DailyUsage {
    pub day: String,
    pub total_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HalfHourUsage {
    /// Local half-hour bucket index: `0` = `00:00-00:30`, ..., `47` = `23:30-24:00`.
    pub slot: u8,
    pub total_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DailyModelUsage {
    pub day: String,
    pub model: String,
    pub total_tokens: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderUsage {
    pub provider: Provider,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub last_activity: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelUsage {
    pub provider: Provider,
    pub model: String,
    pub total_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectUsage {
    pub project_name: String,
    pub project_path: Option<String>,
    pub total_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub last_activity: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecentActivity {
    pub provider: Provider,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub total_tokens: u64,
    pub timestamp: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionSummary {
    pub provider: Provider,
    pub session_id: Option<String>,
    pub source_file: Option<String>,
    pub project_name: Option<String>,
    pub project_path: Option<String>,
    pub model: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub turn_count: u64,
    pub total_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

impl SessionSummary {
    pub fn title(&self) -> String {
        if let Some(name) = self
            .project_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "Unknown project")
        {
            return name.to_string();
        }
        if let Some(path) = self.project_path.as_deref()
            && let Some(name) = Path::new(path).file_name()
        {
            let name = name.to_string_lossy();
            if !name.is_empty() {
                return name.into_owned();
            }
        }
        if let Some(inferred) = infer_project_from_source(self.source_file.as_deref()) {
            return inferred;
        }
        self.session_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(short_session_label)
            .unwrap_or_default()
    }

    pub fn project_label(&self) -> Option<String> {
        self.project_name
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                self.project_path.as_deref().and_then(|path| {
                    Path::new(path)
                        .file_name()
                        .map(|value| value.to_string_lossy().into_owned())
                        .filter(|value| !value.is_empty())
                })
            })
            .or_else(|| infer_project_from_source(self.source_file.as_deref()))
    }

    pub fn duration_secs(&self) -> i64 {
        (self.ended_at - self.started_at).num_seconds().max(0)
    }

    pub fn is_one_shot(&self) -> bool {
        self.turn_count <= 1
    }

    pub fn resume_command(&self) -> Option<String> {
        self.provider
            .resume_ref(self.session_id.as_deref(), self.source_file.as_deref())
            .and_then(|value| self.provider.resume_command(&value))
    }

    pub fn matches_query(&self, query: &str) -> bool {
        let query = query.trim();
        if query.is_empty() {
            return true;
        }
        let query = query.to_ascii_lowercase();
        self.search_fields()
            .any(|value| value.to_ascii_lowercase().contains(query.as_str()))
    }

    /// Normalize once for repeated substring searches. NUL separates fields
    /// so a match cannot span e.g. the end of a title and start of a path.
    /// Use matches_query directly if the query itself contains NUL.
    pub fn search_text(&self) -> String {
        let mut text = String::new();
        for field in self.search_fields() {
            text.push_str(&field);
            text.push('\0');
        }
        text.make_ascii_lowercase();
        text
    }

    fn search_fields(&self) -> impl Iterator<Item = Cow<'_, str>> {
        [
            Some(Cow::Owned(self.title())),
            self.project_label().map(Cow::Owned),
            self.project_path.as_deref().map(Cow::Borrowed),
            self.model.as_deref().map(Cow::Borrowed),
            self.session_id.as_deref().map(Cow::Borrowed),
            self.source_file.as_deref().map(Cow::Borrowed),
            Some(Cow::Borrowed(self.provider.display_name())),
        ]
        .into_iter()
        .flatten()
    }
}

fn infer_project_from_source(source: Option<&str>) -> Option<String> {
    let parent = Path::new(source?)
        .parent()
        .and_then(|path| path.file_name())
        .map(|value| value.to_string_lossy().into_owned())?;
    let cleaned = parent.trim_matches('-');
    if cleaned.is_empty() {
        return None;
    }
    let parts = cleaned
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return None;
    }
    if parts.len() >= 3 && parts[parts.len() - 1].len() <= 4 {
        return Some(parts[parts.len() - 3..].join("-"));
    }
    Some(parts[parts.len() - 1].to_string())
}

fn short_session_label(session_id: &str) -> String {
    if session_id.len() <= 24 {
        session_id.to_string()
    } else {
        format!("{}\u{2026}", &session_id[..16])
    }
}

#[derive(Clone)]
pub struct UsageRepository {
    database: Database,
}

#[derive(Clone, Copy, Debug)]
pub struct DashboardQuery {
    pub today_start: DateTime<Utc>,
    pub seven_start: DateTime<Utc>,
    pub thirty_start: DateTime<Utc>,
    pub heatmap_start: DateTime<Utc>,
    pub overview_start: DateTime<Utc>,
    pub overview_end: DateTime<Utc>,
    pub now_end: DateTime<Utc>,
    pub session_load: SessionLoad,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionQuery {
    pub provider: Option<Provider>,
    pub ended_after: Option<DateTime<Utc>>,
}

impl SessionQuery {
    pub fn is_unfiltered(self) -> bool {
        self.provider.is_none() && self.ended_after.is_none()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionLoad {
    #[default]
    Skip,
    Count,
    List(SessionQuery),
    ListAndCount(SessionQuery),
}

#[derive(Clone, Debug)]
pub struct DashboardSnapshot {
    pub today: Overview,
    pub seven_days: Overview,
    pub thirty_days: Overview,
    pub overview: Overview,
    pub overview_daily: Vec<DailyUsage>,
    pub overview_providers: Vec<ProviderUsage>,
    pub overview_models: Vec<ModelUsage>,
    pub heatmap_daily: Vec<DailyUsage>,
    pub heatmap_models: Vec<DailyModelUsage>,
    pub providers: Vec<ProviderUsage>,
    pub models: Vec<ModelUsage>,
    pub projects: Vec<ProjectUsage>,
    pub sessions: Vec<SessionSummary>,
    pub session_count: u64,
}

pub type OverviewRangeData = (
    Overview,
    Vec<DailyUsage>,
    Vec<ProviderUsage>,
    Vec<ModelUsage>,
);

impl UsageRepository {
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    pub fn database(&self) -> &Database {
        &self.database
    }

    pub fn load_dashboard(&self, query: DashboardQuery) -> Result<DashboardSnapshot, StorageError> {
        let mut snapshot = self.dashboard_totals(query)?;
        let filter = match query.session_load {
            SessionLoad::Skip | SessionLoad::Count => return Ok(snapshot),
            SessionLoad::List(filter) | SessionLoad::ListAndCount(filter) => filter,
        };
        self.database.with_reader(|connection| {
            snapshot.sessions = query_sessions(connection, filter)?;
            if matches!(query.session_load, SessionLoad::ListAndCount(_)) {
                snapshot.session_count = if filter.is_unfiltered() {
                    snapshot.sessions.len() as u64
                } else {
                    query_session_count(connection)?
                };
            }
            Ok(snapshot)
        })
    }

    // Keep the original grouped SQL for windows that don't fit in memory.
    fn uncached_dashboard(&self, query: DashboardQuery) -> Result<DashboardSnapshot, StorageError> {
        self.database.with_reader(|connection| {
            let tx = connection.unchecked_transaction()?;
            let (today, seven_days, thirty_days, overview) = query_windowed_overviews(
                connection,
                query.today_start,
                query.seven_start,
                query.thirty_start,
                query.overview_start,
                query.overview_end,
                query.now_end,
            )?;
            let (heatmap_daily, heatmap_models) =
                query_heatmap(connection, query.heatmap_start, query.now_end)?;
            let snapshot = DashboardSnapshot {
                today,
                seven_days,
                thirty_days,
                overview,
                overview_daily: query_daily_usage(
                    connection,
                    query.overview_start,
                    query.overview_end,
                )?,
                overview_providers: query_provider_usage(
                    connection,
                    query.overview_start,
                    query.overview_end,
                )?,
                overview_models: query_model_usage(
                    connection,
                    query.overview_start,
                    query.overview_end,
                )?,
                heatmap_daily,
                heatmap_models,
                providers: query_provider_usage(connection, query.thirty_start, query.now_end)?,
                models: query_model_usage(connection, query.thirty_start, query.now_end)?,
                projects: query_project_usage(connection, query.thirty_start, query.now_end)?,
                sessions: Vec::new(),
                session_count: if query.session_load == SessionLoad::Count {
                    query_session_count(connection)?
                } else {
                    0
                },
            };
            tx.commit()?;
            Ok(snapshot)
        })
    }

    pub fn load_overview_range(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<OverviewRangeData, StorageError> {
        self.range_totals(start, end)
    }

    pub fn get_overview(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Overview, StorageError> {
        self.database
            .with_reader(|connection| query_overview(connection, start, end))
    }

    pub fn get_today_usage(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Overview, StorageError> {
        self.get_overview(start, end)
    }

    pub fn get_daily_usage(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<DailyUsage>, StorageError> {
        self.database
            .with_reader(|connection| query_daily_usage(connection, start, end))
    }

    pub fn get_half_hour_usage(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<HalfHourUsage>, StorageError> {
        self.database
            .with_reader(|connection| query_half_hour_usage(connection, start, end))
    }

    pub fn get_daily_model_usage(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<DailyModelUsage>, StorageError> {
        self.database
            .with_reader(|connection| query_daily_model_usage(connection, start, end))
    }

    pub fn get_provider_usage(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<ProviderUsage>, StorageError> {
        self.database
            .with_reader(|connection| query_provider_usage(connection, start, end))
    }

    pub fn get_model_usage(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<ModelUsage>, StorageError> {
        self.database
            .with_reader(|connection| query_model_usage(connection, start, end))
    }

    pub fn get_project_usage(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<ProjectUsage>, StorageError> {
        self.database
            .with_reader(|connection| query_project_usage(connection, start, end))
    }

    pub fn get_recent_activity(&self, limit: usize) -> Result<Vec<RecentActivity>, StorageError> {
        self.database
            .with_reader(|connection| query_recent_activity(connection, limit))
    }

    pub fn get_session_count(&self) -> Result<u64, StorageError> {
        self.database.with_reader(query_session_count)
    }

    pub fn get_sessions(&self) -> Result<Vec<SessionSummary>, StorageError> {
        self.get_sessions_matching(SessionQuery::default())
    }

    pub fn get_sessions_matching(
        &self,
        query: SessionQuery,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        self.session_totals(query)
    }

    pub fn get_session_providers(&self) -> Result<Vec<Provider>, StorageError> {
        self.database.with_reader(|connection| {
            // Seek to the next distinct key in idx_usage_events_provider
            // instead of visiting every turn of every session.
            let mut statement = connection.prepare_cached(
                "WITH RECURSIVE choices(provider) AS (
                    SELECT MIN(provider) FROM usage_events
                    UNION ALL
                    SELECT (SELECT MIN(provider) FROM usage_events WHERE provider > choices.provider)
                    FROM choices WHERE provider IS NOT NULL
                 )
                 SELECT provider FROM choices WHERE provider IS NOT NULL ORDER BY provider",
            )?;
            let rows = statement.query_map([], |row| parse_provider(row.get(0)?, 0))?;
            let mut providers = Vec::new();
            for row in rows {
                providers.push(row?);
            }
            Ok(providers)
        })
    }
}

fn parse_provider(value: String, column: usize) -> rusqlite::Result<Provider> {
    value.parse::<Provider>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        )
    })
}

fn overview_from_row(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<Overview> {
    Ok(Overview {
        event_count: from_sqlite_u64(row.get(offset)?),
        input_tokens: from_sqlite_u64(row.get(offset + 1)?),
        cached_input_tokens: from_sqlite_u64(row.get(offset + 2)?),
        cache_creation_input_tokens: from_sqlite_u64(row.get(offset + 3)?),
        output_tokens: from_sqlite_u64(row.get(offset + 4)?),
        reasoning_tokens: from_sqlite_u64(row.get(offset + 5)?),
        total_tokens: from_sqlite_u64(row.get(offset + 6)?),
        estimated_cost_usd: row.get(offset + 7)?,
    })
}

fn query_range(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<OverviewRangeData, StorageError> {
    let tx = connection.unchecked_transaction()?;
    let range = (
        query_overview(&tx, start, end)?,
        query_daily_usage(&tx, start, end)?,
        query_provider_usage(&tx, start, end)?,
        query_model_usage(&tx, start, end)?,
    );
    tx.commit()?;
    Ok(range)
}

fn query_overview(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Overview, StorageError> {
    connection
        .prepare_cached(
            "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(cached_input_tokens), 0),
                    COALESCE(SUM(cache_creation_input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(reasoning_tokens), 0), COALESCE(SUM(total_tokens), 0),
                    SUM(COALESCE(reported_cost_usd, estimated_cost_usd))
             FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2",
        )?
        .query_row(
            params![start.timestamp(), end.timestamp()],
            |row| overview_from_row(row, 0),
        )
        .map_err(StorageError::from)
}

/// One FILTER scan answering the today / 7-day / 30-day headline numbers and
/// the custom-range overview; every window would otherwise scan the same rows
/// on its own. The scan covers the oldest window start through `end`.
#[allow(clippy::type_complexity)]
fn query_windowed_overviews(
    connection: &Connection,
    today_start: DateTime<Utc>,
    seven_start: DateTime<Utc>,
    thirty_start: DateTime<Utc>,
    overview_start: DateTime<Utc>,
    overview_end: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<(Overview, Overview, Overview, Overview), StorageError> {
    let scan_start = today_start
        .min(seven_start)
        .min(thirty_start)
        .min(overview_start);
    connection
        .prepare_cached(
            "SELECT
                COUNT(*) FILTER (WHERE timestamp >= ?1),
                COALESCE(SUM(input_tokens) FILTER (WHERE timestamp >= ?1), 0),
                COALESCE(SUM(cached_input_tokens) FILTER (WHERE timestamp >= ?1), 0),
                COALESCE(SUM(cache_creation_input_tokens) FILTER (WHERE timestamp >= ?1), 0),
                COALESCE(SUM(output_tokens) FILTER (WHERE timestamp >= ?1), 0),
                COALESCE(SUM(reasoning_tokens) FILTER (WHERE timestamp >= ?1), 0),
                COALESCE(SUM(total_tokens) FILTER (WHERE timestamp >= ?1), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd)) FILTER (WHERE timestamp >= ?1),
                COUNT(*) FILTER (WHERE timestamp >= ?2),
                COALESCE(SUM(input_tokens) FILTER (WHERE timestamp >= ?2), 0),
                COALESCE(SUM(cached_input_tokens) FILTER (WHERE timestamp >= ?2), 0),
                COALESCE(SUM(cache_creation_input_tokens) FILTER (WHERE timestamp >= ?2), 0),
                COALESCE(SUM(output_tokens) FILTER (WHERE timestamp >= ?2), 0),
                COALESCE(SUM(reasoning_tokens) FILTER (WHERE timestamp >= ?2), 0),
                COALESCE(SUM(total_tokens) FILTER (WHERE timestamp >= ?2), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd)) FILTER (WHERE timestamp >= ?2),
                COUNT(*) FILTER (WHERE timestamp >= ?3),
                COALESCE(SUM(input_tokens) FILTER (WHERE timestamp >= ?3), 0),
                COALESCE(SUM(cached_input_tokens) FILTER (WHERE timestamp >= ?3), 0),
                COALESCE(SUM(cache_creation_input_tokens) FILTER (WHERE timestamp >= ?3), 0),
                COALESCE(SUM(output_tokens) FILTER (WHERE timestamp >= ?3), 0),
                COALESCE(SUM(reasoning_tokens) FILTER (WHERE timestamp >= ?3), 0),
                COALESCE(SUM(total_tokens) FILTER (WHERE timestamp >= ?3), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd)) FILTER (WHERE timestamp >= ?3),
                COUNT(*) FILTER (WHERE timestamp >= ?4 AND timestamp < ?5),
                COALESCE(SUM(input_tokens) FILTER (WHERE timestamp >= ?4 AND timestamp < ?5), 0),
                COALESCE(SUM(cached_input_tokens) FILTER (WHERE timestamp >= ?4 AND timestamp < ?5), 0),
                COALESCE(SUM(cache_creation_input_tokens) FILTER (WHERE timestamp >= ?4 AND timestamp < ?5), 0),
                COALESCE(SUM(output_tokens) FILTER (WHERE timestamp >= ?4 AND timestamp < ?5), 0),
                COALESCE(SUM(reasoning_tokens) FILTER (WHERE timestamp >= ?4 AND timestamp < ?5), 0),
                COALESCE(SUM(total_tokens) FILTER (WHERE timestamp >= ?4 AND timestamp < ?5), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd))
                    FILTER (WHERE timestamp >= ?4 AND timestamp < ?5)
             FROM usage_events WHERE timestamp >= ?6 AND timestamp < ?7",
        )?
        .query_row(
            params![
                today_start.timestamp(),
                seven_start.timestamp(),
                thirty_start.timestamp(),
                overview_start.timestamp(),
                overview_end.timestamp(),
                scan_start.timestamp(),
                end.timestamp()
            ],
            |row| {
                Ok((
                    overview_from_row(row, 0)?,
                    overview_from_row(row, 8)?,
                    overview_from_row(row, 16)?,
                    overview_from_row(row, 24)?,
                ))
            },
        )
        .map_err(StorageError::from)
}

/// Heatmap data in one grouped scan: day/model rows feed the per-day model
/// ranking directly, and folding them per day reproduces the daily totals the
/// separate day-only query used to scan for.
fn query_heatmap(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<(Vec<DailyUsage>, Vec<DailyModelUsage>), StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT strftime('%Y-%m-%d', timestamp, 'unixepoch', 'localtime') AS day,
                COALESCE(model, 'Unknown'), COALESCE(SUM(total_tokens), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd))
         FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
         GROUP BY day, model ORDER BY day, 3 DESC",
    )?;
    let rows = statement.query_map(params![start.timestamp(), end.timestamp()], |row| {
        Ok((
            DailyModelUsage {
                day: row.get(0)?,
                model: row.get(1)?,
                total_tokens: from_sqlite_u64(row.get(2)?),
            },
            row.get::<_, Option<f64>>(3)?,
        ))
    })?;
    let mut models = Vec::new();
    let mut daily: Vec<DailyUsage> = Vec::new();
    for row in rows {
        let (usage, cost) = row?;
        let day = usage.day.clone();
        let total_tokens = usage.total_tokens;
        models.push(usage);
        match daily.last_mut() {
            // Rows arrive ordered by day, so the fold is one pass.
            Some(entry) if entry.day == day => {
                entry.total_tokens = entry.total_tokens.saturating_add(total_tokens);
                entry.estimated_cost_usd = match (entry.estimated_cost_usd, cost) {
                    (Some(left), Some(right)) => Some(left + right),
                    (Some(left), None) => Some(left),
                    (None, Some(right)) => Some(right),
                    (None, None) => None,
                };
            }
            _ => daily.push(DailyUsage {
                day,
                total_tokens,
                estimated_cost_usd: cost,
            }),
        }
    }
    Ok((daily, models))
}

fn query_daily_usage(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<DailyUsage>, StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT strftime('%Y-%m-%d', timestamp, 'unixepoch', 'localtime') AS day,
                COALESCE(SUM(total_tokens), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd))
         FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
         GROUP BY day ORDER BY day",
    )?;
    let rows = statement.query_map(params![start.timestamp(), end.timestamp()], |row| {
        Ok(DailyUsage {
            day: row.get(0)?,
            total_tokens: from_sqlite_u64(row.get(1)?),
            estimated_cost_usd: row.get(2)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn query_half_hour_usage(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<HalfHourUsage>, StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT (CAST(strftime('%H', timestamp, 'unixepoch', 'localtime') AS INTEGER) * 2
                 + CASE WHEN CAST(strftime('%M', timestamp, 'unixepoch', 'localtime') AS INTEGER) < 30
                        THEN 0 ELSE 1 END) AS slot,
                COALESCE(SUM(total_tokens), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd))
         FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
         GROUP BY slot ORDER BY slot",
    )?;
    let rows = statement.query_map(params![start.timestamp(), end.timestamp()], |row| {
        let slot: i64 = row.get(0)?;
        Ok(HalfHourUsage {
            slot: u8::try_from(slot.clamp(0, 47)).unwrap_or(0),
            total_tokens: from_sqlite_u64(row.get(1)?),
            estimated_cost_usd: row.get(2)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn query_daily_model_usage(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<DailyModelUsage>, StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT strftime('%Y-%m-%d', timestamp, 'unixepoch', 'localtime') AS day,
                COALESCE(model, 'Unknown'), COALESCE(SUM(total_tokens), 0)
         FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
         GROUP BY day, model ORDER BY day, 3 DESC",
    )?;
    let rows = statement.query_map(params![start.timestamp(), end.timestamp()], |row| {
        Ok(DailyModelUsage {
            day: row.get(0)?,
            model: row.get(1)?,
            total_tokens: from_sqlite_u64(row.get(2)?),
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn query_provider_usage(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<ProviderUsage>, StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT provider, COALESCE(SUM(total_tokens), 0), COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0), COALESCE(SUM(cached_input_tokens), 0),
                COALESCE(SUM(cache_creation_input_tokens), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd)), MAX(timestamp)
         FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
         GROUP BY provider ORDER BY 2 DESC",
    )?;
    let rows = statement.query_map(params![start.timestamp(), end.timestamp()], |row| {
        let last_activity: Option<i64> = row.get(7)?;
        Ok(ProviderUsage {
            provider: parse_provider(row.get(0)?, 0)?,
            total_tokens: from_sqlite_u64(row.get(1)?),
            input_tokens: from_sqlite_u64(row.get(2)?),
            output_tokens: from_sqlite_u64(row.get(3)?),
            cached_input_tokens: from_sqlite_u64(row.get(4)?),
            cache_creation_input_tokens: from_sqlite_u64(row.get(5)?),
            estimated_cost_usd: row.get(6)?,
            last_activity: last_activity
                .and_then(|value| DateTime::<Utc>::from_timestamp(value, 0)),
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn query_model_usage(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<ModelUsage>, StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT provider, COALESCE(model, 'Unknown'), COALESCE(SUM(total_tokens), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd))
         FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
         GROUP BY provider, model ORDER BY 3 DESC",
    )?;
    let rows = statement.query_map(params![start.timestamp(), end.timestamp()], |row| {
        Ok(ModelUsage {
            provider: parse_provider(row.get(0)?, 0)?,
            model: row.get(1)?,
            total_tokens: from_sqlite_u64(row.get(2)?),
            estimated_cost_usd: row.get(3)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn query_project_usage(
    connection: &Connection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<ProjectUsage>, StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT COALESCE(project_name, 'Unknown project'), MAX(project_path),
                COALESCE(SUM(total_tokens), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd)), MAX(timestamp)
         FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
         GROUP BY 1 ORDER BY 3 DESC",
    )?;
    let rows = statement.query_map(params![start.timestamp(), end.timestamp()], |row| {
        let last_activity: Option<i64> = row.get(4)?;
        Ok(ProjectUsage {
            project_name: row.get(0)?,
            project_path: row.get(1)?,
            total_tokens: from_sqlite_u64(row.get(2)?),
            estimated_cost_usd: row.get(3)?,
            last_activity: last_activity
                .and_then(|value| DateTime::<Utc>::from_timestamp(value, 0)),
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn query_recent_activity(
    connection: &Connection,
    limit: usize,
) -> Result<Vec<RecentActivity>, StorageError> {
    let mut statement = connection.prepare_cached(
        "SELECT provider, model, session_id, total_tokens, timestamp
         FROM usage_events ORDER BY timestamp DESC LIMIT ?1",
    )?;
    let rows = statement.query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
        let timestamp: i64 = row.get(4)?;
        Ok(RecentActivity {
            provider: parse_provider(row.get(0)?, 0)?,
            model: row.get(1)?,
            session_id: row.get(2)?,
            total_tokens: from_sqlite_u64(row.get(3)?),
            timestamp: DateTime::<Utc>::from_timestamp(timestamp, 0).unwrap_or_else(Utc::now),
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn query_session_count(connection: &Connection) -> Result<u64, StorageError> {
    connection
        .prepare_cached(
            "SELECT COUNT(*) FROM (
                SELECT 1 FROM usage_events
                GROUP BY provider,
                         COALESCE(session_id, source_file, id),
                         COALESCE(source_file, ''),
                         COALESCE(project_name, ''),
                         COALESCE(project_path, '')
             )",
        )?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(from_sqlite_u64)
        .map_err(StorageError::from)
}

pub(crate) fn query_sessions(
    connection: &Connection,
    query: SessionQuery,
) -> Result<Vec<SessionSummary>, StorageError> {
    let mut sql = String::from(
        "SELECT provider,
                session_id,
                source_file,
                project_name,
                project_path,
                MAX(model),
                MIN(timestamp),
                MAX(timestamp),
                COUNT(*),
                COALESCE(SUM(total_tokens), 0),
                SUM(COALESCE(reported_cost_usd, estimated_cost_usd))
         FROM usage_events",
    );
    let mut values = Vec::new();
    if let Some(provider) = query.provider {
        sql.push_str(" WHERE provider = ?");
        values.push(Value::Text(provider.as_str().to_string()));
    }
    sql.push_str(
        " GROUP BY provider,
                  COALESCE(session_id, source_file, id),
                  COALESCE(source_file, ''),
                  COALESCE(project_name, ''),
                  COALESCE(project_path, '')",
    );
    if let Some(ended_after) = query.ended_after {
        sql.push_str(" HAVING MAX(timestamp) >= ?");
        values.push(Value::Integer(ended_after.timestamp()));
    }
    sql.push_str(" ORDER BY MAX(timestamp) DESC");
    let mut statement = connection.prepare_cached(&sql)?;
    let rows = statement.query_map(params_from_iter(values), |row| {
        let started_at: i64 = row.get(6)?;
        let ended_at: i64 = row.get(7)?;
        Ok(SessionSummary {
            provider: parse_provider(row.get(0)?, 0)?,
            session_id: row.get(1)?,
            source_file: row.get(2)?,
            project_name: row.get(3)?,
            project_path: row.get(4)?,
            model: row.get(5)?,
            started_at: DateTime::<Utc>::from_timestamp(started_at, 0).unwrap_or_else(Utc::now),
            ended_at: DateTime::<Utc>::from_timestamp(ended_at, 0).unwrap_or_else(Utc::now),
            turn_count: from_sqlite_u64(row.get(8)?),
            total_tokens: from_sqlite_u64(row.get(9)?),
            estimated_cost_usd: row.get(10)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}
