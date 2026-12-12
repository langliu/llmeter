//! Opt-in, file-backed refresh benchmark. See README for the release command.
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    time::{Duration, Instant},
};

use chrono::{DateTime, Duration as Delta, Utc};
use llmeter_collector::{SyncEngine, providers::CodexAdapter};
use llmeter_core::{Provider, UsageEvent};
use llmeter_storage::{DashboardQuery, Database, SessionLoad, SessionQuery, UsageRepository};

const SESSIONS: usize = 1_000;
const TURNS: usize = 100;
const SAMPLES: usize = 9;

fn write_turn(file: &mut impl Write, id: usize, timestamp: i64) {
    writeln!(file, r#"{{"type":"event_msg","timestamp":{timestamp},"payload":{{"type":"token_count","event_id":"test-{id}","info":{{"last_token_usage":{{"input_tokens":120,"cached_input_tokens":20,"output_tokens":30,"reasoning_output_tokens":10,"total_tokens":160}}}}}}}}"#).unwrap();
}

fn report(label: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    println!("{label} median: {:?}", samples[samples.len() / 2]);
}

#[test]
#[ignore = "manual dashboard performance benchmark; see README"]
fn dashboard_refresh() {
    let home = std::env::temp_dir().join(format!("llmeter-bench-{}", uuid::Uuid::new_v4()));
    let logs = home.join(".codex/sessions");
    fs::create_dir_all(&logs).unwrap();
    // Noon UTC. Spread the sessions over 120 days and keep the final one active.
    let now = DateTime::<Utc>::from_timestamp(1_798_632_000, 0).unwrap();
    let today_start = now - Delta::hours(12);
    for i in 0..SESSIONS {
        let mut log =
            BufWriter::new(File::create(logs.join(format!("session-{i}.jsonl"))).unwrap());
        let model = ["gpt-5.4", "gpt-5.3-codex", "gpt-5.2"][i % 3];
        let project = i % 17;
        writeln!(log, r#"{{"type":"session_meta","payload":{{"id":"s-{i}","cwd":"/tmp/test/p-{project}","model":"{model}"}}}}"#).unwrap();
        let age = (SESSIONS - 1 - i) * (120 * 86_400 / SESSIONS);
        let start = now.timestamp() - age as i64 - 3600;
        for j in 0..TURNS {
            write_turn(&mut log, i * TURNS + j, start + 30 * j as i64);
        }
        log.flush().unwrap();
    }
    let db = Database::open(home.join("usage.sqlite")).unwrap();
    let engine = SyncEngine::with_adapters(
        db.clone(),
        vec![Box::new(CodexAdapter::with_home(home.clone()))],
    );
    let sync = |expected| {
        let result = engine.sync_all().unwrap();
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert_eq!(result.events_inserted, expected);
    };
    let started = Instant::now();
    sync(SESSIONS * TURNS);
    println!("initial import: {:?}", started.elapsed());

    let load = |now: DateTime<Utc>, panel: bool| {
        let end = now + Delta::seconds(1);
        let (heatmap_days, overview_start, session_load) = if panel {
            (217, DateTime::UNIX_EPOCH, SessionLoad::Skip)
        } else {
            (147, today_start, SessionLoad::Count)
        };
        let repo = UsageRepository::new(db.clone());
        let snapshot = repo
            .load_dashboard(DashboardQuery {
                today_start,
                seven_start: now - Delta::days(7),
                thirty_start: now - Delta::days(30),
                heatmap_start: now - Delta::days(heatmap_days),
                overview_start,
                overview_end: end,
                now_end: end,
                session_load,
            })
            .unwrap();
        let slots = repo.get_half_hour_usage(today_start, end).unwrap();
        assert_eq!(
            snapshot.today.total_tokens,
            slots.iter().map(|s| s.total_tokens).sum::<u64>()
        );
        snapshot
    };
    let started = Instant::now();
    let initial = load(now, false);
    println!("cold dashboard: {:?}", started.elapsed());

    let mut dashboard = Vec::new();
    let mut combined = Vec::new();
    let mut panel = Vec::new();
    let mut range = Vec::new();
    let mut sessions = Vec::new();
    let mut recent = Vec::new();
    let active = logs.join(format!("session-{}.jsonl", SESSIONS - 1));
    for i in 1..=SAMPLES {
        let now = now + Delta::minutes(i as i64);
        let count = SESSIONS * TURNS + i;
        write_turn(
            &mut File::options().append(true).open(&active).unwrap(),
            count,
            now.timestamp(),
        );
        let started = Instant::now();
        sync(1);
        let refreshed = Instant::now();
        let day = load(now, false);
        dashboard.push(refreshed.elapsed());
        combined.push(started.elapsed());
        assert_eq!(day.session_count, SESSIONS as u64);
        assert_eq!(
            day.overview.total_tokens,
            initial.today.total_tokens + 160 * i as u64
        );

        let started = Instant::now();
        let all = load(now, true);
        panel.push(started.elapsed());
        assert_eq!(all.overview.total_tokens, count as u64 * 160);

        let started = Instant::now();
        let (month, ..) = UsageRepository::new(db.clone())
            .load_overview_range(now - Delta::days(30), now + Delta::seconds(1))
            .unwrap();
        range.push(started.elapsed());
        assert_eq!(month.total_tokens, day.thirty_days.total_tokens);

        // The Sessions page loads provider choices even when a date filter is active.
        let repo = UsageRepository::new(db.clone());
        let started = Instant::now();
        let providers = repo.get_session_providers().unwrap();
        let rows = repo.get_sessions().unwrap();
        sessions.push(started.elapsed());
        assert_eq!(providers.len(), 1);
        assert_eq!(rows.len(), SESSIONS);
        assert_eq!(rows[0].turn_count, (TURNS + i) as u64);

        let started = Instant::now();
        let available = repo.get_session_providers().unwrap();
        let filtered = repo
            .get_sessions_matching(SessionQuery {
                provider: Some(providers[0]),
                ended_after: Some(now - Delta::days(7)),
            })
            .unwrap();
        recent.push(started.elapsed());
        assert_eq!(available, providers);
        assert_eq!(filtered, &rows[..filtered.len()]);
        assert!(!filtered.is_empty() && filtered.len() < rows.len());
    }
    report("post-sync dashboard", dashboard);
    report("incremental sync + dashboard", combined);
    report("warm panel", panel);
    report("warm 30-day range", range);
    report("sessions + provider choices", sessions);
    report("sessions filtered by provider and 7 days + choices", recent);
    drop(engine);
    drop(db);
    fs::remove_dir_all(home).unwrap();
}

fn turn(index: usize, provider: Provider, timestamp: DateTime<Utc>) -> UsageEvent {
    UsageEvent {
        id: format!("event{index}"),
        provider,
        model: Some("gpt-5.4".into()),
        session_id: Some(format!("session{index}")),
        project_path: Some("/tmp/project".into()),
        project_name: Some("project".into()),
        timestamp,
        input_tokens: 150,
        cached_input_tokens: 20,
        cache_creation_input_tokens: 0,
        output_tokens: 50,
        reasoning_tokens: 10,
        total_tokens: 200,
        reported_cost_usd: None,
        estimated_cost_usd: Some(0.1),
        source_file: Some("/tmp/source".into()),
        source_event_id: Some(format!("id{index}")),
        snapshot_scope: None,
    }
}

#[test]
#[ignore = "manual replay and high-cardinality benchmark; see README"]
fn history_refresh() {
    let home = std::env::temp_dir().join(format!("llmeter-history-{}", uuid::Uuid::new_v4()));
    let now = DateTime::from_timestamp(1_798_632_000, 0).unwrap();
    let day = DashboardQuery {
        today_start: now - Delta::hours(12),
        seven_start: now - Delta::days(7),
        thirty_start: now - Delta::days(30),
        heatmap_start: now - Delta::days(147),
        overview_start: now - Delta::hours(12),
        overview_end: now,
        now_end: now,
        session_load: SessionLoad::Count,
    };

    // SQLite sources can replay all finished requests when one row changes.
    let db = Database::open(home.join("replay.sqlite")).unwrap();
    let repo = UsageRepository::new(db.clone());
    let mut events = (0..10_000)
        .map(|i| {
            turn(
                i,
                Provider::ZCode,
                now - Delta::seconds((10_000 - i as i64) * 3120),
            )
        })
        .collect::<Vec<_>>();
    db.upsert_usage_events_with_summary(&events).unwrap();
    assert_eq!(repo.load_dashboard(day).unwrap().session_count, 10_000);
    let mut writes = Vec::new();
    let mut refreshes = Vec::new();
    for i in 0..SAMPLES {
        events.push(turn(
            events.len(),
            Provider::ZCode,
            now - Delta::seconds(10 - i as i64),
        ));
        let start = Instant::now();
        let summary = db.upsert_usage_events_with_summary(&events).unwrap();
        writes.push(start.elapsed());
        assert_eq!(summary.inserted, 1);
        let start = Instant::now();
        let snapshot = repo.load_dashboard(day).unwrap();
        refreshes.push(start.elapsed());
        assert_eq!(snapshot.session_count, events.len() as u64);
    }
    report("10k replay + one new event", writes);
    report("post-replay dashboard", refreshes);
    drop(repo);
    drop(db);

    // A single matching provider row among more groups than fit in the cache.
    let db = Database::open(home.join("many.sqlite")).unwrap();
    let repo = UsageRepository::new(db.clone());
    let events = (0..40_000)
        .map(|i| {
            let provider = if i == 39_999 {
                Provider::Codex
            } else {
                Provider::OpenCode
            };
            turn(i, provider, now - Delta::seconds((40_000 - i as i64) * 780))
        })
        .collect::<Vec<_>>();
    db.insert_usage_events(&events).unwrap();
    let query = SessionQuery {
        provider: Some(Provider::Codex),
        ended_after: Some(day.seven_start),
    };
    let start = Instant::now();
    assert_eq!(repo.get_sessions_matching(query).unwrap().len(), 1);
    println!("40k cold selective: {:?}", start.elapsed());
    let mut overview = Vec::new();
    let mut selective = Vec::new();
    let mut range = Vec::new();
    let mut sessions = Vec::new();
    for _ in 0..SAMPLES {
        let start = Instant::now();
        let snapshot = repo.load_dashboard(day).unwrap();
        overview.push(start.elapsed());
        assert_eq!(snapshot.session_count, 40_000);
        let start = Instant::now();
        assert_eq!(repo.get_sessions_matching(query).unwrap().len(), 1);
        selective.push(start.elapsed());
        let start = Instant::now();
        let month = repo.load_overview_range(day.thirty_start, now).unwrap();
        range.push(start.elapsed());
        assert_eq!(month.0.total_tokens, snapshot.thirty_days.total_tokens);
        let start = Instant::now();
        let rows = repo.get_sessions().unwrap();
        sessions.push(start.elapsed());
        assert_eq!(rows.len(), 40_000);
    }
    report("40k dashboard", overview);
    report("40k selective", selective);
    report("40k 30-day range", range);
    report("40k all sessions", sessions);
    let prices = events
        .into_iter()
        .map(|e| (e.id, Some(0.25)))
        .collect::<Vec<_>>();
    let start = Instant::now();
    assert_eq!(db.update_estimated_costs(&prices).unwrap(), prices.len());
    println!("40k reprice: {:?}", start.elapsed());
    let start = Instant::now();
    db.clear_usage_and_cursors().unwrap();
    println!("40k clear: {:?}", start.elapsed());
    drop(repo);
    drop(db);
    fs::remove_dir_all(home).unwrap();
}
