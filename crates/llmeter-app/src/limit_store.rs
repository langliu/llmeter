//! App-level provider limit state shared by every window.
//!
//! Windows come and go (the app stays resident in the menu bar after the last
//! window closes), so the limit snapshot, the refresh cadence and the alert
//! phase machine live here instead of in the per-window view. The view
//! mirrors the snapshot it needs and subscribes to [`LimitStoreEvent`].

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use gpui::{App, Context, EventEmitter, SystemNotification};
use llmeter_collector::LimitCollector;
use llmeter_core::{LimitWindow, LimitsSnapshot, Provider, ProviderLimits};
use llmeter_storage::Database;
use rust_i18n::t;

use crate::views::limits::{relative_duration, window_label};

/// Setting key for the limit alert switch (`"true"` / `"false"`, default on).
pub(crate) const LIMIT_ALERTS_SETTING: &str = "limit_alerts";

/// Refresh cadence while the Limits page is on screen.
const PAGE_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Background cadence that drives alerts and the menu bar while no Limits
/// page is visible.
const BACKGROUND_REFRESH_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Usage at or above this share of a window counts as "nearly used up".
const NEAR_LIMIT_PERCENT: f64 = 80.0;

const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
pub(crate) enum LimitUpdate {
    All(LimitsSnapshot),
    Zcode(ProviderLimits),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LimitRefresh {
    All,
    ConnectZcode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AlertKind {
    Near,
    Exhausted,
    Reset,
}

/// A usage window that crossed a threshold on the latest refresh.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LimitAlert {
    pub provider: Provider,
    pub window_key: String,
    pub kind: AlertKind,
    pub used_percent: f64,
    pub reset_at: Option<DateTime<Utc>>,
}

impl LimitAlert {
    /// Notification tag; a later alert for the same window replaces it.
    pub(crate) fn tag(&self) -> String {
        format!("limit-{}-{}", self.provider, self.window_key)
    }

    pub(crate) fn title(&self) -> String {
        let provider = self.provider.display_name();
        let window = window_label(&self.window_key);
        match self.kind {
            AlertKind::Near => t!(
                "alerts.near_title",
                provider = provider,
                window = window.as_str(),
                percent = self.used_percent.round() as i64
            )
            .to_string(),
            AlertKind::Exhausted => t!(
                "alerts.exhausted_title",
                provider = provider,
                window = window.as_str()
            )
            .to_string(),
            AlertKind::Reset => t!(
                "alerts.reset_title",
                provider = provider,
                window = window.as_str()
            )
            .to_string(),
        }
    }

    pub(crate) fn body(&self, now: DateTime<Utc>) -> String {
        match (self.kind, self.reset_at) {
            (AlertKind::Reset, _) => t!("alerts.reset_body").to_string(),
            (_, Some(reset_at)) => t!(
                "alerts.resets_in",
                time = relative_duration(reset_at, now).as_str()
            )
            .to_string(),
            (_, None) => t!("alerts.resets_unknown").to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LimitStoreEvent {
    /// The snapshot or the refresh flag changed.
    Updated,
    /// Alerts raised by the latest refresh, for in-window toasts.
    Alerts(Vec<LimitAlert>),
}

/// Where a window sits relative to the alert thresholds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowPhase {
    Normal,
    Near,
    Exhausted,
}

impl WindowPhase {
    fn of(window: &LimitWindow) -> Self {
        if window.quota_exceeded || window.used_percent >= 100.0 {
            Self::Exhausted
        } else if window.used_percent >= NEAR_LIMIT_PERCENT {
            Self::Near
        } else {
            Self::Normal
        }
    }
}

/// Folds the latest refresh into the phase table and returns the transitions
/// worth an alert. The first observation of a window is a baseline, so opening
/// the app on an already exhausted plan stays quiet; stale (disk-cached),
/// unconfigured and unknown-usage entries never move a phase.
fn detect_alerts(
    phases: &mut HashMap<(Provider, String), WindowPhase>,
    snapshot: &LimitsSnapshot,
) -> Vec<LimitAlert> {
    let mut alerts = Vec::new();
    for item in &snapshot.providers {
        if !item.configured || item.stale {
            continue;
        }
        for window in &item.windows {
            if !window.usage_known {
                continue;
            }
            let current = WindowPhase::of(window);
            let key = (item.provider, window.key.clone());
            let previous = phases.insert(key, current);
            let kind = match (previous, current) {
                (Some(WindowPhase::Normal), WindowPhase::Near) => AlertKind::Near,
                (Some(WindowPhase::Normal | WindowPhase::Near), WindowPhase::Exhausted) => {
                    AlertKind::Exhausted
                }
                (Some(WindowPhase::Near | WindowPhase::Exhausted), WindowPhase::Normal) => {
                    AlertKind::Reset
                }
                _ => continue,
            };
            alerts.push(LimitAlert {
                provider: item.provider,
                window_key: window.key.clone(),
                kind,
                used_percent: window.used_percent,
                reset_at: window.reset_at,
            });
        }
    }
    alerts
}

pub struct LimitStore {
    collector: LimitCollector,
    sender: mpsc::Sender<LimitUpdate>,
    receiver: mpsc::Receiver<LimitUpdate>,
    snapshot: LimitsSnapshot,
    refreshing: bool,
    started_at: Option<Instant>,
    page_visible: bool,
    /// Refresh on the background cadence even without a Limits page on screen
    /// (alerts or the menu bar need fresh numbers).
    background_refresh: bool,
    alerts_enabled: bool,
    phases: HashMap<(Provider, String), WindowPhase>,
}

impl EventEmitter<LimitStoreEvent> for LimitStore {}

impl LimitStore {
    pub fn new(database: Database, cx: &mut Context<Self>) -> Self {
        let alerts_enabled = crate::shell::setting_flag(&database, LIMIT_ALERTS_SETTING);
        let menu_bar_enabled =
            crate::shell::setting_flag(&database, crate::shell::MENU_BAR_SETTING);
        let collector = LimitCollector::new(database);
        let snapshot = collector.cached_snapshot();
        let (sender, receiver) = mpsc::channel();
        let store = Self {
            collector,
            sender,
            receiver,
            snapshot,
            refreshing: false,
            started_at: None,
            page_visible: false,
            // Alerts need fresh limits even without a window open.
            background_refresh: alerts_enabled || menu_bar_enabled,
            alerts_enabled,
            phases: HashMap::new(),
        };
        if !cfg!(test) {
            // The store outlives windows, so it drains refresh results and
            // keeps the background cadence on its own.
            cx.spawn(async move |this, cx| {
                loop {
                    if this
                        .update(cx, |store, cx| {
                            if store.poll(cx) {
                                cx.emit(LimitStoreEvent::Updated);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                    cx.background_executor().timer(POLL_INTERVAL).await;
                }
            })
            .detach();
        }
        store
    }

    pub(crate) fn snapshot(&self) -> &LimitsSnapshot {
        &self.snapshot
    }

    pub(crate) fn refreshing(&self) -> bool {
        self.refreshing
    }

    pub(crate) fn alerts_enabled(&self) -> bool {
        self.alerts_enabled
    }

    /// Starts a full refresh unless one is already running.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.refreshing {
            return;
        }
        self.started_at = Some(Instant::now());
        self.start(LimitRefresh::All);
        cx.emit(LimitStoreEvent::Updated);
    }

    /// Re-reads ZCode with Keychain access allowed to prompt.
    pub(crate) fn connect_zcode(&mut self, cx: &mut Context<Self>) {
        if self.refreshing {
            return;
        }
        self.start(LimitRefresh::ConnectZcode);
        cx.emit(LimitStoreEvent::Updated);
    }

    /// Called when the Limits page becomes visible; mirrors the old behavior
    /// of refreshing on every navigation to the page.
    pub(crate) fn set_page_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.page_visible == visible {
            return;
        }
        self.page_visible = visible;
        if visible {
            self.refresh(cx);
        }
    }

    pub(crate) fn set_background_refresh(&mut self, enabled: bool) {
        self.background_refresh = enabled;
    }

    pub(crate) fn set_alerts_enabled(&mut self, enabled: bool) {
        self.alerts_enabled = enabled;
    }

    fn start(&mut self, refresh: LimitRefresh) {
        self.refreshing = true;
        let collector = self.collector.clone();
        let sender = self.sender.clone();
        if std::thread::Builder::new()
            .name("llmeter-limit-refresh".into())
            .spawn(move || {
                let update = match refresh {
                    LimitRefresh::All => LimitUpdate::All(collector.refresh()),
                    LimitRefresh::ConnectZcode => LimitUpdate::Zcode(collector.connect_zcode()),
                };
                let _ = sender.send(update);
            })
            .is_err()
        {
            self.refreshing = false;
        }
    }

    /// Applies finished refreshes and keeps the cadence. Returns whether the
    /// snapshot or refresh state changed.
    fn poll(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        while let Ok(update) = self.receiver.try_recv() {
            if self.apply(update, cx) {
                changed = true;
            }
        }
        if !cfg!(test)
            && !self.refreshing
            && (self.page_visible || self.background_refresh)
            && self
                .started_at
                .is_none_or(|started| started.elapsed() >= self.refresh_interval())
        {
            self.refresh(cx);
            changed = true;
        }
        changed
    }

    fn refresh_interval(&self) -> Duration {
        if self.page_visible {
            PAGE_REFRESH_INTERVAL
        } else {
            BACKGROUND_REFRESH_INTERVAL
        }
    }

    pub(crate) fn apply(&mut self, update: LimitUpdate, cx: &mut Context<Self>) -> bool {
        match update {
            LimitUpdate::All(snapshot) => self.snapshot = snapshot,
            LimitUpdate::Zcode(limits) => match self
                .snapshot
                .providers
                .iter_mut()
                .find(|item| item.provider == Provider::ZCode)
            {
                Some(current) => *current = limits,
                None => self.snapshot.providers.push(limits),
            },
        }
        self.refreshing = false;
        let alerts = detect_alerts(&mut self.phases, &self.snapshot);
        cx.emit(LimitStoreEvent::Updated);
        if !alerts.is_empty() && self.alerts_enabled {
            for alert in &alerts {
                cx.show_system_notification(SystemNotification {
                    tag: alert.tag().into(),
                    title: alert.title().into(),
                    body: alert.body(Utc::now()).into(),
                    actions: Vec::new(),
                });
            }
            cx.emit(LimitStoreEvent::Alerts(alerts));
        }
        true
    }
}

/// Confirms a setting change with a system notification; posting it is also
/// what makes macOS ask for notification permission at an expected moment.
pub(crate) fn post_system_notification(tag: &str, title: String, body: String, cx: &App) {
    cx.show_system_notification(SystemNotification {
        tag: tag.into(),
        title: title.into(),
        body: body.into(),
        actions: Vec::new(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use gpui::{AppContext, TestAppContext};
    use llmeter_core::{LimitWindow, LimitsSnapshot, Provider, ProviderLimits};

    #[test]
    fn first_observation_is_a_baseline_then_transitions_alert() {
        let mut phases = HashMap::new();
        let now = Utc::now();
        let reset_at = Some(now + ChronoDuration::hours(2));

        // Already exhausted when first seen: no alert.
        let snapshot = live(&[("five_hour", 100.0, reset_at)]);
        assert!(detect_alerts(&mut phases, &snapshot).is_empty());

        // Dropping back to normal is a reset.
        let alerts = detect_alerts(&mut phases, &live(&[("five_hour", 10.0, reset_at)]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AlertKind::Reset);
        assert_eq!(alerts[0].provider, Provider::Codex);
        assert_eq!(alerts[0].window_key, "five_hour");

        // Normal -> near -> exhausted -> near (no alert) -> normal (reset).
        assert!(detect_alerts(&mut phases, &live(&[("five_hour", 70.0, reset_at)])).is_empty());
        let alerts = detect_alerts(&mut phases, &live(&[("five_hour", 82.0, reset_at)]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AlertKind::Near);
        assert_eq!(alerts[0].used_percent, 82.0);
        let alerts = detect_alerts(&mut phases, &live(&[("five_hour", 100.0, reset_at)]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AlertKind::Exhausted);
        assert!(
            detect_alerts(&mut phases, &live(&[("five_hour", 95.0, reset_at)])).is_empty(),
            "exhausted -> near is not a reset"
        );
        let alerts = detect_alerts(&mut phases, &live(&[("five_hour", 40.0, reset_at)]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AlertKind::Reset);
    }

    #[test]
    fn stale_unconfigured_and_unknown_windows_never_move_a_phase() {
        let mut phases = HashMap::new();
        let mut snapshot = live(&[("five_hour", 10.0, None)]);
        snapshot.providers[0].stale = true;
        assert!(detect_alerts(&mut phases, &snapshot).is_empty());

        snapshot.providers[0].stale = false;
        snapshot.providers[0].configured = false;
        assert!(detect_alerts(&mut phases, &snapshot).is_empty());

        snapshot.providers[0].configured = true;
        snapshot.providers[0].windows[0].usage_known = false;
        snapshot.providers[0].windows[0].used_percent = 100.0;
        assert!(detect_alerts(&mut phases, &snapshot).is_empty());

        // Nothing was recorded, so the next live reading is still a baseline.
        snapshot.providers[0].windows[0].usage_known = true;
        assert!(detect_alerts(&mut phases, &snapshot).is_empty());
    }

    #[test]
    fn quota_exceeded_counts_as_exhausted() {
        let mut snapshot = live(&[("five_hour", 50.0, None)]);
        snapshot.providers[0].windows[0].quota_exceeded = true;
        assert_eq!(
            WindowPhase::of(&snapshot.providers[0].windows[0]),
            WindowPhase::Exhausted
        );
    }

    #[gpui::test]
    fn store_mirrors_updates_and_only_alerts_when_enabled(cx: &mut TestAppContext) {
        let database = Database::open_in_memory().expect("in-memory database");
        let store = cx.new(|cx| LimitStore::new(database, cx));
        let recorder = cx.new(|_| Recorder::default());
        cx.update(|cx| {
            cx.subscribe(&store, {
                let recorder = recorder.clone();
                move |_, event, cx| {
                    recorder.update(cx, |recorder, _| recorder.events.push(event.clone()));
                }
            })
            .detach()
        });

        let now = Utc::now();
        let reset_at = now + ChronoDuration::hours(1);
        store.update(cx, |store, cx| {
            store.set_alerts_enabled(true);
            store.apply(
                LimitUpdate::All(live(&[("five_hour", 10.0, Some(reset_at))])),
                cx,
            );
        });
        cx.update(|cx| {
            assert_eq!(store.read(cx).snapshot().providers.len(), 1);
            assert!(!store.read(cx).refreshing());
            assert_eq!(recorder.read(cx).events, vec![LimitStoreEvent::Updated]);
        });

        store.update(cx, |store, cx| {
            store.apply(
                LimitUpdate::All(live(&[("five_hour", 88.0, Some(reset_at))])),
                cx,
            );
        });
        let alerts = cx.update(|cx| {
            let events = &recorder.read(cx).events;
            assert_eq!(events.len(), 3);
            let Some(LimitStoreEvent::Alerts(alerts)) = events.last() else {
                panic!("expected alerts, got {events:?}");
            };
            alerts.clone()
        });
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AlertKind::Near);
        assert_eq!(alerts[0].tag(), "limit-codex-five_hour");
        assert_eq!(
            alerts[0].title(),
            t!(
                "alerts.near_title",
                provider = "Codex",
                window = window_label("five_hour").as_str(),
                percent = 88_i64
            )
            .to_string()
        );
        assert_eq!(
            alerts[0].body(now),
            t!(
                "alerts.resets_in",
                time = relative_duration(reset_at, now).as_str()
            )
            .to_string()
        );

        // With alerts off the phase machine keeps tracking but stays quiet.
        store.update(cx, |store, cx| {
            store.set_alerts_enabled(false);
            store.apply(
                LimitUpdate::All(live(&[("five_hour", 100.0, Some(reset_at))])),
                cx,
            );
        });
        cx.update(|cx| {
            let events = &recorder.read(cx).events;
            assert_eq!(events.len(), 4);
            assert_eq!(events.last(), Some(&LimitStoreEvent::Updated));
        });

        // Turning alerts back on resumes from the tracked phase: the window
        // is still exhausted, so the next refresh crosses into a reset.
        store.update(cx, |store, cx| {
            store.set_alerts_enabled(true);
            store.apply(LimitUpdate::All(live(&[("five_hour", 5.0, None)])), cx);
        });
        cx.update(|cx| {
            let events = &recorder.read(cx).events;
            assert_eq!(events.len(), 6);
            let Some(LimitStoreEvent::Alerts(alerts)) = events.last() else {
                panic!("expected alerts, got {events:?}");
            };
            assert_eq!(alerts.len(), 1);
            assert_eq!(alerts[0].kind, AlertKind::Reset);
            assert_eq!(store.read(cx).snapshot().providers.len(), 1);
        });
    }

    #[derive(Default)]
    struct Recorder {
        events: Vec<LimitStoreEvent>,
    }

    /// One configured provider (Codex) with the given windows.
    fn live(windows: &[(&str, f64, Option<DateTime<Utc>>)]) -> LimitsSnapshot {
        let captured_at = Utc::now();
        LimitsSnapshot {
            fetched_at: Some(captured_at),
            providers: vec![ProviderLimits {
                configured: true,
                windows: windows
                    .iter()
                    .map(|(key, used_percent, reset_at)| LimitWindow {
                        reset_at: *reset_at,
                        ..LimitWindow::new(*key, *used_percent)
                    })
                    .collect(),
                ..ProviderLimits::not_configured(Provider::Codex, captured_at)
            }],
        }
    }
}
