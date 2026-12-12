//! Compact, read-through aggregates shared by the dashboard, period picker and sessions.
//! Only revisions live on disk; they change in the same transaction as the events.
//!
//! Grouping inside a UTC hour keeps updates local. A query boundary inside
//! that hour may require several smaller groups, but never approximate totals:
//! each group contributes either all of its turns or none. Local days still
//! come from SQLite, just like the uncached queries.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use chrono::{DateTime, Local, Utc};
use rusqlite::{Connection, params};

use super::{
    DailyModelUsage, DailyUsage, DashboardQuery, DashboardSnapshot, ModelUsage, Overview,
    OverviewRangeData, ProjectUsage, Provider, ProviderUsage, SessionLoad, SessionQuery,
    SessionSummary, StorageError, UsageRepository, overview_from_row,
};

const HOUR: i64 = 3600;

pub(crate) fn hour_start(timestamp: i64) -> i64 {
    timestamp.div_euclid(HOUR) * HOUR
}

// A provider with one session per event can produce as many groups as raw
// events. Leave such large windows to SQLite instead of retaining them all.
const MAX_GROUPS: usize = 32_768;

#[derive(Default)]
pub(crate) struct HourCache {
    hours: HashMap<i64, Arc<Hour>>,
    weight: usize,
    oversized: Option<OversizedWindow>,
    session_count: Option<((i64, i64), u64)>,
}

struct OversizedWindow {
    first: i64,
    last: i64,
    history: HistorySize,
}

#[derive(PartialEq)]
struct HistorySize {
    turns: i64,
    revision: i64,
}

impl HistorySize {
    fn read(connection: &Connection) -> Result<Self, StorageError> {
        Ok(connection.prepare_cached(
            "SELECT (SELECT COUNT(*) FROM usage_events), IFNULL(MAX(revision), 0) FROM usage_hours"
        )?.query_row([], |row| Ok(Self { turns: row.get(0)?, revision: row.get(1)? }))?)
    }
}

struct Hour {
    start: i64,
    revision: i64,
    offsets: (i32, i32),
    rows: Vec<Group>,
}

struct Group {
    provider: Provider,
    model: Option<String>,
    session: String,
    has_session_id: bool,
    source: Option<String>,
    project: Option<String>,
    path: Option<String>,
    first: i64,
    last: i64,
    day: String,
    usage: Overview,
}

impl Group {
    // Match query_sessions' GROUP BY. Keep the original nullable fields for
    // display and resume; the fallback key is not necessarily a session ID.
    fn session_key(&self) -> (&'static str, &str, &str, &str, &str) {
        (
            self.provider.as_str(),
            &self.session,
            self.source.as_deref().unwrap_or_default(),
            self.project.as_deref().unwrap_or_default(),
            self.path.as_deref().unwrap_or_default(),
        )
    }
}

fn offset(timestamp: i64) -> i32 {
    DateTime::from_timestamp(timestamp, 0)
        .map(|time| time.with_timezone(&Local).offset().local_minus_utc())
        .unwrap_or_default()
}

impl Hour {
    fn matches(&self, revision: i64, offsets: (i32, i32), cuts: &[i64]) -> bool {
        // Each cached group must lie entirely on one side of every boundary.
        // The clock can advance through a gap between turns without a rescan.
        self.revision == revision
            && self.offsets == offsets
            && !cuts
                .iter()
                .any(|&cut| self.rows.iter().any(|g| g.first < cut && cut <= g.last))
    }

    fn read(
        connection: &Connection,
        start: i64,
        cuts: &[i64],
        revision: i64,
        offsets: (i32, i32),
        remaining: usize,
    ) -> Result<Option<Self>, StorageError> {
        let mut statement = connection.prepare_cached(
            "SELECT provider, model, COALESCE(session_id, source_file, id), source_file,
                    project_name, project_path, MIN(timestamp), MAX(timestamp),
                    strftime('%Y-%m-%d', timestamp, 'unixepoch', 'localtime') AS day,
                    COUNT(*), SUM(input_tokens), SUM(cached_input_tokens),
                    SUM(cache_creation_input_tokens), SUM(output_tokens), SUM(reasoning_tokens),
                    SUM(total_tokens), SUM(COALESCE(reported_cost_usd, estimated_cost_usd)),
                    session_id IS NOT NULL
             FROM usage_events WHERE timestamp >= ?1 AND timestamp < ?2
             GROUP BY 1, 2, 3, 4, 5, 6, day, 18",
        )?;
        let mut rows = Vec::new();
        let mut lo = start;
        for hi in cuts.iter().copied().chain([start + HOUR]) {
            if hi <= lo {
                continue;
            }
            let groups = statement.query_map(params![lo, hi], |row| {
                // Count includes sessions outside the displayed windows. They
                // needn't have a date SQLite can format, or a known provider.
                let Some(day) = row.get::<_, Option<String>>(8)? else {
                    return Ok(None);
                };
                let name: &str = row.get_ref(0)?.as_str()?;
                let Ok(provider) = name.parse::<Provider>() else {
                    return Ok(None);
                };
                // SQL groups by the stored spelling, not provider aliases.
                if provider.as_str() != name {
                    return Ok(None);
                }
                Ok(Some(Group {
                    provider,
                    model: row.get(1)?,
                    session: row.get(2)?,
                    has_session_id: row.get(17)?,
                    source: row.get(3)?,
                    project: row.get(4)?,
                    path: row.get(5)?,
                    first: row.get(6)?,
                    last: row.get(7)?,
                    day,
                    usage: overview_from_row(row, 9)?,
                }))
            })?;
            for group in groups {
                let Some(group) = group? else {
                    return Ok(None);
                };
                if rows.len() == remaining {
                    return Ok(None);
                }
                rows.push(group);
            }
            lo = hi;
        }
        Ok(Some(Self {
            start,
            revision,
            offsets,
            rows,
        }))
    }
}

impl HourCache {
    // An insertion or replacement advances the maximum revision. A pure
    // deletion can leave the maximum unchanged but shrinks the hour count.
    fn session_count(&mut self, connection: &Connection) -> Result<u64, StorageError> {
        let version = connection
            .prepare_cached(
                "SELECT (SELECT IFNULL(MAX(revision), 0) FROM usage_hours),
                    (SELECT COUNT(*) FROM usage_hours)",
            )?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if let Some((cached, count)) = self.session_count
            && cached == version
        {
            return Ok(count);
        }
        let count = super::query_session_count(connection)?;
        self.session_count = Some((version, count));
        Ok(count)
    }

    fn fits(
        &mut self,
        connection: &Connection,
        first: i64,
        last: i64,
    ) -> Result<bool, StorageError> {
        // A failed fill must not evict smaller windows or repeat on every
        // append. This is an admission hint only; SQL still reads live data.
        if let Some(rejected) = &mut self.oversized
            && first <= rejected.first
            && rejected.last < last
        {
            // Retry after deletions or rewrites: even the same number of turns
            // can collapse into many fewer groups after a snapshot replacement.
            let history = HistorySize::read(connection)?;
            if history == rejected.history || history.turns > rejected.history.turns {
                rejected.history = history;
                return Ok(false);
            }
            self.oversized = None;
        }
        if !self.hours.is_empty() {
            return Ok(true);
        }
        // A cold history read can use the session_id index as a cheap lower
        // bound: every distinct non-NULL ID requires at least one group.
        let history = HistorySize::read(connection)?;
        if history.turns > MAX_GROUPS as i64 {
            let (lo, hi): (i64, i64) = connection.query_row(
                "SELECT (SELECT MIN(start) FROM usage_hours), (SELECT MAX(start) FROM usage_hours)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            // EXISTS can discard DISTINCT before applying the offset.
            if first <= lo
                && hi < last
                && connection.query_row(
                    "SELECT COUNT(*) FROM (SELECT DISTINCT session_id FROM usage_events
                    WHERE session_id IS NOT NULL LIMIT 1 OFFSET ?1)",
                    [MAX_GROUPS as i64],
                    |row| row.get::<_, bool>(0),
                )?
            {
                self.oversized = Some(OversizedWindow {
                    first: lo,
                    last: hi,
                    history,
                });
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn load(
        &mut self,
        connection: &Connection,
        cuts: &[i64],
        all_sessions: bool,
    ) -> Result<Option<Vec<Arc<Hour>>>, StorageError> {
        let (first, last) = if all_sessions {
            (i64::MIN, i64::MAX)
        } else {
            (hour_start(cuts[0]), cuts[cuts.len() - 1])
        };
        if !self.fits(connection, first, last)? {
            return Ok(None);
        }
        let mut statement = connection.prepare_cached(
            "SELECT start, revision FROM usage_hours
             WHERE start >= ?1 AND start < ?2 ORDER BY start",
        )?;
        let versions = statement.query_map(params![first, last], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut hours: Vec<Arc<Hour>> = Vec::new();
        let mut weight = 0;
        let mut misses = Vec::new();
        for version in versions {
            let (start, revision) = version?;
            let edges = &cuts[cuts.partition_point(|&t| t <= start)
                ..cuts.partition_point(|&t| t < start + HOUR)];
            let offsets = (offset(start), offset(start + HOUR - 1));
            let remaining = MAX_GROUPS - weight;
            let hour = match self.hours.get(&start) {
                Some(hour) if hour.matches(revision, offsets, edges) => {
                    (hour.rows.len() <= remaining).then(|| Arc::clone(hour))
                }
                _ => {
                    misses.push(hours.len());
                    Hour::read(connection, start, edges, revision, offsets, remaining)?
                        .map(Arc::new)
                }
            };
            let Some(hour) = hour else {
                self.oversized = Some(OversizedWindow {
                    first: hours.first().map_or(start, |hour| hour.start),
                    last: start,
                    history: HistorySize::read(connection)?,
                });
                return Ok(None);
            };
            weight += hour.rows.len();
            hours.push(hour);
        }
        // Only publish complete windows. If two windows don't fit together,
        // keep the one just requested, including its cache hits.
        if !misses.is_empty() {
            for index in misses {
                let hour = &hours[index];
                if let Some(old) = self.hours.insert(hour.start, Arc::clone(hour)) {
                    self.weight -= old.rows.len();
                }
                self.weight += hour.rows.len();
            }
            if self.weight > MAX_GROUPS {
                self.hours.clear();
                self.hours
                    .extend(hours.iter().map(|hour| (hour.start, Arc::clone(hour))));
                self.weight = weight;
            }
        }
        Ok(Some(hours))
    }
}

impl UsageRepository {
    // Use one WAL snapshot for the revisions and cache misses. Cloning the
    // immutable hours releases both locks before folding the results.
    fn with_hour_cache<T>(
        &self,
        f: impl FnOnce(&mut HourCache, &Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let mut cache = self
            .database
            .usage_hours
            .lock()
            .map_err(|_| StorageError::MutexPoisoned)?;
        self.database.with_reader(|connection| {
            let tx = connection.unchecked_transaction()?;
            let hours = f(&mut cache, &tx)?;
            tx.commit()?;
            Ok(hours)
        })
    }

    pub(super) fn dashboard_totals(
        &self,
        query: DashboardQuery,
    ) -> Result<DashboardSnapshot, StorageError> {
        let today = query.today_start.timestamp();
        let seven = query.seven_start.timestamp();
        let thirty = query.thirty_start.timestamp();
        let heat = query.heatmap_start.timestamp();
        let start = query.overview_start.timestamp();
        let stop = query.overview_end.timestamp();
        let end = query.now_end.timestamp();
        let count = query.session_load == SessionLoad::Count;
        let mut cuts = [today, seven, thirty, heat, start, stop, end];
        cuts.sort_unstable();
        let (hours, separate_count) = self.with_hour_cache(|cache, conn| {
            // A lifetime session count shouldn't prevent a much smaller
            // dashboard window from using its own cached aggregates.
            if count && let Some(all) = cache.load(conn, &cuts, true)? {
                return Ok((Some(all), None));
            }
            let window = cache.load(conn, &cuts, false)?;
            let total = if count && window.is_some() {
                Some(cache.session_count(conn)?)
            } else {
                None
            };
            Ok((window, total))
        })?;
        let Some(hours) = hours else {
            return self.uncached_dashboard(query);
        };
        let mut daily = Overview::default();
        let mut week = Overview::default();
        let mut month = Breakdown::default();
        let mut range = Breakdown::default();
        let mut heatmap = BTreeMap::new();
        let mut sessions = HashSet::new();
        let mut projects = BTreeMap::new();
        for g in hours.iter().flat_map(|hour| &hour.rows) {
            if count && separate_count.is_none() {
                sessions.insert(g.session_key());
            }
            if (start..stop).contains(&g.last) {
                range.add(g, g.last < end);
            }
            if g.last >= end {
                continue;
            }
            if g.last >= today {
                daily.add(&g.usage);
            }
            if g.last >= seven {
                week.add(&g.usage);
            }
            if g.last >= thirty {
                month.add(g, true);
                let key = g.project.as_deref().unwrap_or("Unknown project");
                let entry = projects.entry(key).or_insert_with(|| ProjectUsage {
                    project_name: key.into(),
                    project_path: None,
                    total_tokens: 0,
                    estimated_cost_usd: None,
                    last_activity: None,
                });
                if entry.project_path < g.path {
                    entry.project_path.clone_from(&g.path);
                }
                entry.total_tokens = entry.total_tokens.saturating_add(g.usage.total_tokens);
                add_cost(&mut entry.estimated_cost_usd, g.usage.estimated_cost_usd);
                entry.last_activity = entry.last_activity.max(DateTime::from_timestamp(g.last, 0));
            }
            if g.last >= heat {
                let entry = heatmap
                    .entry((&g.day, &g.model))
                    .or_insert_with(Overview::default);
                entry.add(&g.usage);
            }
        }
        let mut heatmap_models = Vec::new();
        let mut heatmap_daily = BTreeMap::new();
        for ((day, model), usage) in heatmap {
            heatmap_models.push(DailyModelUsage {
                day: day.clone(),
                model: model.as_deref().unwrap_or("Unknown").into(),
                total_tokens: usage.total_tokens,
            });
            heatmap_daily
                .entry(day)
                .or_insert_with(Overview::default)
                .add(&usage);
        }
        heatmap_models.sort_by(|a, b| a.day.cmp(&b.day).then(b.total_tokens.cmp(&a.total_tokens)));
        let mut projects: Vec<_> = projects.into_values().collect();
        projects.sort_by_key(|p| std::cmp::Reverse(p.total_tokens));
        let (overview, overview_daily, overview_providers, overview_models) = range.finish();
        let (thirty_days, _, providers, models) = month.finish();
        Ok(DashboardSnapshot {
            today: daily,
            seven_days: week,
            thirty_days,
            overview,
            overview_daily,
            overview_providers,
            overview_models,
            heatmap_daily: daily_rows(heatmap_daily),
            heatmap_models,
            providers,
            models,
            projects,
            sessions: Vec::new(),
            session_count: separate_count.unwrap_or(sessions.len() as u64),
        })
    }

    pub(super) fn session_totals(
        &self,
        query: SessionQuery,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        let uncached = || {
            self.database
                .with_reader(|conn| super::query_sessions(conn, query))
        };
        let hours = self.with_hour_cache(|cache, conn| {
            if let Some(provider) = query.provider {
                // Do not expand a partial window to all providers for a filter.
                // Even when warm, a few index hits beat a full fold.
                if cache.hours.is_empty()
                    || conn
                        .prepare_cached(
                            "SELECT (SELECT COUNT(*) FROM usage_hours) > ?2 OR NOT EXISTS(
                            SELECT 1 FROM usage_events WHERE provider = ?1 LIMIT 1 OFFSET 255
                         )",
                        )?
                        .query_row(
                            params![provider.as_str(), cache.hours.len() as i64],
                            |row| row.get::<_, bool>(0),
                        )?
                {
                    return Ok(None);
                }
            }
            cache.load(conn, &[], true)
        })?;
        let Some(hours) = hours else {
            return uncached();
        };
        // Like HAVING MAX(timestamp) >= ?, the cutoff selects whole sessions,
        // not individual turns. Keep borrowed strings until after filtering.
        struct Session<'a> {
            latest: &'a Group,
            first: i64,
            model: Option<&'a String>,
            turns: u64,
            tokens: u64,
            cost: Option<f64>,
        }
        let mut sessions = BTreeMap::new();
        for g in hours.iter().flat_map(|hour| &hour.rows) {
            if query.provider.is_some_and(|p| p != g.provider) {
                continue;
            }
            let session = sessions.entry(g.session_key()).or_insert_with(|| Session {
                latest: g,
                first: g.first,
                model: None,
                turns: 0,
                tokens: 0,
                cost: None,
            });
            let latest = session.latest;
            if g.last > latest.last {
                session.latest = g;
            } else if g.last == latest.last
                && (g.has_session_id != latest.has_session_id
                    || g.source.is_some() != latest.source.is_some()
                    || g.project.is_some() != latest.project.is_some()
                    || g.path.is_some() != latest.path.is_some())
            {
                // COALESCE can merge different raw identities. For a tie on
                // MAX(timestamp), let SQLite pick the original row for resume.
                return uncached();
            }
            session.first = session.first.min(g.first);
            session.model = session.model.max(g.model.as_ref());
            session.turns += g.usage.event_count;
            session.tokens = session.tokens.saturating_add(g.usage.total_tokens);
            add_cost(&mut session.cost, g.usage.estimated_cost_usd);
        }
        let cutoff = query.ended_after.map_or(i64::MIN, |time| time.timestamp());
        let mut rows = Vec::new();
        for session in sessions.into_values() {
            let g = session.latest;
            if g.last < cutoff {
                continue;
            }
            rows.push(SessionSummary {
                provider: g.provider,
                session_id: g.has_session_id.then(|| g.session.clone()),
                source_file: g.source.clone(),
                project_name: g.project.clone(),
                project_path: g.path.clone(),
                model: session.model.cloned(),
                started_at: DateTime::from_timestamp(session.first, 0).unwrap_or_else(Utc::now),
                ended_at: DateTime::from_timestamp(g.last, 0).unwrap_or_else(Utc::now),
                turn_count: session.turns,
                total_tokens: session.tokens,
                estimated_cost_usd: session.cost,
            });
        }
        rows.sort_by_key(|s| std::cmp::Reverse(s.ended_at));
        Ok(rows)
    }

    pub(super) fn range_totals(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<OverviewRangeData, StorageError> {
        let window = start.timestamp()..end.timestamp();
        let hours = self
            .with_hour_cache(|cache, conn| cache.load(conn, &[window.start, window.end], false))?;
        let Some(hours) = hours else {
            return self
                .database
                .with_reader(|connection| super::query_range(connection, start, end));
        };
        let mut range = Breakdown::default();
        for group in hours.iter().flat_map(|hour| &hour.rows) {
            if window.contains(&group.last) {
                range.add(group, true);
            }
        }
        Ok(range.finish())
    }
}

fn add_cost(total: &mut Option<f64>, cost: Option<f64>) {
    if let Some(cost) = cost {
        *total.get_or_insert(0.) += cost;
    }
}

impl Overview {
    fn add(&mut self, other: &Self) {
        self.event_count = self.event_count.saturating_add(other.event_count);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .saturating_add(other.cache_creation_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        add_cost(&mut self.estimated_cost_usd, other.estimated_cost_usd);
    }
}

#[derive(Default)]
struct Breakdown<'a> {
    totals: Overview,
    days: BTreeMap<&'a String, Overview>,
    providers: BTreeMap<&'static str, (Provider, Overview, i64)>,
    models: BTreeMap<(&'static str, &'a Option<String>), (Provider, Overview)>,
}

impl<'a> Breakdown<'a> {
    fn add(&mut self, g: &'a Group, include_totals: bool) {
        if include_totals {
            self.totals.add(&g.usage);
        }
        self.days.entry(&g.day).or_default().add(&g.usage);
        let key = g.provider.as_str();
        let (_, usage, last) = self
            .providers
            .entry(key)
            .or_insert_with(|| (g.provider, Overview::default(), g.last));
        usage.add(&g.usage);
        *last = (*last).max(g.last);
        self.models
            .entry((key, &g.model))
            .or_insert_with(|| (g.provider, Overview::default()))
            .1
            .add(&g.usage);
    }

    fn finish(self) -> OverviewRangeData {
        let mut providers: Vec<_> = self
            .providers
            .into_values()
            .map(|(provider, u, last)| ProviderUsage {
                provider,
                total_tokens: u.total_tokens,
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                cached_input_tokens: u.cached_input_tokens,
                cache_creation_input_tokens: u.cache_creation_input_tokens,
                estimated_cost_usd: u.estimated_cost_usd,
                last_activity: DateTime::from_timestamp(last, 0),
            })
            .collect();
        providers.sort_by_key(|p| std::cmp::Reverse(p.total_tokens));
        let mut models: Vec<_> = self
            .models
            .into_iter()
            .map(|((_, model), (provider, u))| ModelUsage {
                provider,
                model: model.as_deref().unwrap_or("Unknown").into(),
                total_tokens: u.total_tokens,
                estimated_cost_usd: u.estimated_cost_usd,
            })
            .collect();
        models.sort_by_key(|m| std::cmp::Reverse(m.total_tokens));
        (self.totals, daily_rows(self.days), providers, models)
    }
}

fn daily_rows(days: BTreeMap<&String, Overview>) -> Vec<DailyUsage> {
    days.into_iter()
        .map(|(day, u)| DailyUsage {
            day: day.clone(),
            total_tokens: u.total_tokens,
            estimated_cost_usd: u.estimated_cost_usd,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    #[test]
    fn replacing_oversized_history_can_make_it_cacheable_again() {
        let db = Database::open_in_memory().unwrap();
        db.lock()
            .unwrap()
            .execute_batch(&format!(
                "WITH RECURSIVE ids(n) AS (
                SELECT 0 UNION ALL SELECT n + 1 FROM ids WHERE n < {MAX_GROUPS}
             )
             INSERT INTO usage_events(id, provider, session_id, timestamp, created_at)
                SELECT n, 'codex', n, 0, 0 FROM ids;
             INSERT INTO usage_hours(start) VALUES (0);"
            ))
            .unwrap();
        let repo = UsageRepository::new(db.clone());
        assert!(
            repo.with_hour_cache(|cache, conn| cache.load(conn, &[], true))
                .unwrap()
                .is_none()
        );
        // Same number of turns, now all in one session. Admission must
        // consider distinct IDs rather than the raw number of turns.
        db.lock()
            .unwrap()
            .execute("UPDATE usage_events SET session_id = 'one'", [])
            .unwrap();
        let sessions = repo.get_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].turn_count, MAX_GROUPS as u64 + 1);
        assert_eq!(db.usage_hours.lock().unwrap().weight, 1);
    }

    #[test]
    fn selective_reads_and_oversized_history_leave_small_windows_cached() {
        let db = Database::open_in_memory().unwrap();
        // One unique session per turn, plus a single Codex turn in the last hour.
        db.lock()
            .unwrap()
            .execute_batch(&format!(
                "WITH RECURSIVE ids(n) AS (
                SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < {MAX_GROUPS}
             )
             INSERT INTO usage_events(id, provider, session_id, timestamp, created_at)
                SELECT n, 'claude', n, 0, 0 FROM ids;
             INSERT INTO usage_events(id, provider, session_id, timestamp, created_at)
                VALUES ('last', 'codex', 'last', 3600, 0);
             INSERT INTO usage_hours(start) VALUES (0), (3600);"
            ))
            .unwrap();
        let repo = UsageRepository::new(db.clone());
        let rows = repo
            .get_sessions_matching(SessionQuery {
                provider: Some(Provider::Codex),
                ended_after: None,
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            db.usage_hours.lock().unwrap().hours.is_empty(),
            "provider query read unrelated hours"
        );

        let narrow = || {
            repo.with_hour_cache(|cache, conn| cache.load(conn, &[3600, 7200], false))
                .unwrap()
                .unwrap()
                .pop()
                .unwrap()
        };
        let history = || {
            repo.with_hour_cache(|cache, conn| cache.load(conn, &[], true))
                .unwrap()
        };
        let recent = narrow();
        let start = DateTime::from_timestamp(3600, 0).unwrap();
        let day = DashboardQuery {
            today_start: start,
            seven_start: start,
            thirty_start: start,
            heatmap_start: start,
            overview_start: start,
            overview_end: start + chrono::Duration::hours(1),
            now_end: start + chrono::Duration::hours(1),
            session_load: SessionLoad::Count,
        };
        for _ in 0..2 {
            let data = repo.load_dashboard(day).unwrap();
            assert_eq!(data.session_count, MAX_GROUPS as u64 + 1);
            assert_eq!(data.today.event_count, 1);
            assert!(
                Arc::ptr_eq(&recent, &narrow()),
                "oversized query evicted the recent window"
            );
        }
        let count = || {
            repo.with_hour_cache(|cache, conn| cache.session_count(conn))
                .unwrap()
        };
        // Deleting the older hour leaves the maximum revision unchanged.
        db.clear_usage_and_cursors_for_providers(&[Provider::Claude])
            .unwrap();
        assert_eq!(count(), 1);
        assert_eq!(repo.load_dashboard(day).unwrap().session_count, 1);
        db.clear_usage_and_cursors().unwrap();
        assert!(history().unwrap().is_empty());
    }
}
