use std::{
    cell::{OnceCell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use chrono::{DateTime, Datelike, Days, Duration as ChronoDuration, Local, NaiveDate, Utc};
use gpui::{
    App, AppContext, ClipboardItem, Context, Entity, ParentElement, Render, ScrollHandle, Styled,
    Subscription, UniformListScrollHandle, Window, div, point, px,
};
use gpui_component::{
    WindowExt,
    calendar::Date,
    date_picker::{DatePickerEvent, DatePickerState, DateTime as PickerDateTime},
    input::{InputEvent, InputState},
    notification::Notification,
    theme::{Theme as UiTheme, ThemeMode},
};
use llmeter_collector::{
    Collector, CollectorEvent, load_session_transcript, providers::TRAE_CN_USAGE_SETTING,
};
use llmeter_core::{LimitsSnapshot, Provider};
use llmeter_storage::{SessionLoad, SessionQuery, SessionSummary, UsageRepository};
use rust_i18n::t;

use crate::{
    currency::{self, CURRENCY_SETTING, DisplayCurrency},
    i18n::{self, LocalePreference},
    limit_store::{
        LIMIT_ALERTS_SETTING, LimitAlert, LimitStore, LimitStoreEvent, post_system_notification,
    },
    shell::{AppShellGlobal, MENU_BAR_SETTING, setting_flag},
    state::{DashboardCache, OverviewRangeSnapshot, UiSnapshot, local_midnight},
    views::dashboard::{DashboardPage, DetailModelUsage, HeatmapView, dashboard},
    views::palette::Palette,
    views::sessions::{
        SessionDetailView, SessionProviderFilter, SessionRangeFilter, session_detail_sheet,
    },
    views::settings::SettingsSection,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OverviewPeriod {
    #[default]
    Day,
    Week,
    Month,
    AllTime,
    Custom,
}

impl OverviewPeriod {
    pub(crate) const ALL: [Self; 5] = [
        Self::Day,
        Self::Week,
        Self::Month,
        Self::AllTime,
        Self::Custom,
    ];

    pub(crate) fn label(self) -> String {
        match self {
            Self::Day => t!("overview.period_day").to_string(),
            Self::Week => t!("overview.period_week").to_string(),
            Self::Month => t!("overview.period_month").to_string(),
            Self::AllTime => t!("overview.period_total").to_string(),
            Self::Custom => t!("overview.period_custom").to_string(),
        }
    }

    pub(crate) fn uses_half_hour_trend(self, custom: (NaiveDate, NaiveDate)) -> bool {
        match self {
            Self::Day => true,
            Self::Custom => custom.0 == custom.1,
            Self::Week | Self::Month | Self::AllTime => false,
        }
    }

    fn bounds(
        self,
        now: DateTime<Local>,
        custom: (NaiveDate, NaiveDate),
    ) -> (DateTime<Utc>, DateTime<Utc>) {
        let today = now.date_naive();
        let current_end = now.with_timezone(&Utc) + ChronoDuration::seconds(1);
        match self {
            Self::Day => (local_midnight(today), current_end),
            Self::Week => {
                let start =
                    today - ChronoDuration::days(i64::from(today.weekday().num_days_from_monday()));
                (local_midnight(start), current_end)
            }
            Self::Month => {
                let start =
                    NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
                (local_midnight(start), current_end)
            }
            Self::AllTime => (
                DateTime::<Utc>::from_timestamp(0, 0).unwrap_or(current_end),
                current_end,
            ),
            Self::Custom => {
                let (start, end) = if custom.0 <= custom.1 {
                    custom
                } else {
                    (custom.1, custom.0)
                };
                let exclusive_end = end.checked_add_days(Days::new(1)).unwrap_or(end);
                (local_midnight(start), local_midnight(exclusive_end))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OverviewProviderFilter {
    #[default]
    None,
    All,
    Provider(llmeter_core::Provider),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ThemePreference {
    Light,
    Dark,
    #[default]
    System,
}

impl ThemePreference {
    pub(crate) const ALL: [Self; 3] = [Self::Light, Self::Dark, Self::System];

    pub(crate) fn label(self) -> String {
        match self {
            Self::Light => t!("settings.theme_light").to_string(),
            Self::Dark => t!("settings.theme_dark").to_string(),
            Self::System => t!("settings.system").to_string(),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "system",
        }
    }

    fn from_setting(value: Option<String>) -> Self {
        match value.as_deref() {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::System,
        }
    }
}

const SNAPSHOT_LOAD_ERROR_PREFIX: &str = "snapshot query failed";

struct SnapshotUpdate {
    snapshot: Option<UiSnapshot>,
    load_error: Option<String>,
    sync: Option<(chrono::DateTime<Utc>, Vec<String>)>,
    refresh_session_count: bool,
    period: OverviewPeriod,
    custom_range: (NaiveDate, NaiveDate),
    generation: u64,
    overview_generation: u64,
}

struct OverviewRangeUpdate {
    range: Result<OverviewRangeSnapshot, String>,
    period: OverviewPeriod,
    custom_range: (NaiveDate, NaiveDate),
    generation: u64,
}

/// Lazily rebuilt search/filter indices for the sessions page. Filter inputs
/// and the sessions list itself only change on user action or a session query
/// update, so rendering must not recompute them every frame.
#[derive(Default)]
struct SessionFilterCache {
    valid: bool,
    query: String,
    provider: SessionProviderFilter,
    range: SessionRangeFilter,
    project: Option<String>,
    indices: Rc<Vec<usize>>,
}

#[derive(Default)]
struct SessionDerivedCache {
    providers: OnceCell<Vec<Provider>>,
    projects: OnceCell<Vec<String>>,
    search: OnceCell<Vec<String>>,
}

struct SessionLoadTask {
    provider: SessionProviderFilter,
    range: SessionRangeFilter,
    refresh_pending: bool,
    // Dropping this handle cancels delivery after navigation or a filter change.
    _task: gpui::Task<()>,
}

pub struct LLMeterView {
    collector: Collector,
    /// App-level limit state; the fields below mirror it for rendering.
    limit_store: Entity<LimitStore>,
    snapshot_sender: std::sync::mpsc::Sender<SnapshotUpdate>,
    snapshot_receiver: std::sync::mpsc::Receiver<SnapshotUpdate>,
    overview_sender: std::sync::mpsc::Sender<OverviewRangeUpdate>,
    overview_receiver: std::sync::mpsc::Receiver<OverviewRangeUpdate>,
    session_load: Option<SessionLoadTask>,
    star_receiver: std::sync::mpsc::Receiver<Option<u64>>,
    pub(crate) star_count: Option<u64>,
    pub(crate) limits: LimitsSnapshot,
    pub(crate) limits_refreshing: bool,
    pending_alert_toasts: Vec<LimitAlert>,
    pub(crate) menu_bar_enabled: bool,
    pub(crate) snapshot: UiSnapshot,
    pub(crate) provider_model_ranking: OnceCell<Rc<[DetailModelUsage]>>,
    dashboard_cache: Option<DashboardCache>,
    pub(crate) active_page: DashboardPage,
    pub(crate) session_provider: SessionProviderFilter,
    pub(crate) session_range: SessionRangeFilter,
    pub(crate) session_project: Option<String>,
    pub(crate) session_available_providers: Vec<Provider>,
    pub(crate) session_search: Entity<InputState>,
    pub(crate) session_scroll: UniformListScrollHandle,
    pub(crate) session_project_open: bool,
    pub(crate) session_provider_open: bool,
    pub(crate) copied_session: Option<String>,
    copied_reset_task: Option<gpui::Task<()>>,
    pub(crate) theme_pref: ThemePreference,
    pub(crate) locale_pref: LocalePreference,
    pub(crate) currency: DisplayCurrency,
    pub(crate) fx_rates: llmeter_collector::fx::ExchangeRates,
    pub(crate) trae_cn_usage_enabled: bool,
    pub(crate) settings_section: SettingsSection,
    pub(crate) heatmap: Entity<HeatmapView>,
    pub(crate) overview_period: OverviewPeriod,
    pub(crate) overview_date_range: Entity<DatePickerState>,
    pub(crate) overview_provider: OverviewProviderFilter,
    pub(crate) overview_custom_range: (NaiveDate, NaiveDate),
    pub(crate) overview_cards_width: f32,
    pub(crate) overview_models_scroll: ScrollHandle,
    snapshot_generation: u64,
    applied_snapshot_generation: u64,
    overview_generation: u64,
    applied_overview_generation: u64,
    has_session_count: bool,
    last_sync_reload: Option<Instant>,
    session_filter_cache: RefCell<SessionFilterCache>,
    session_derived_cache: SessionDerivedCache,
    heatmap_data_revision: u64,
    heatmap_cells_cache: RefCell<crate::views::dashboard::HeatmapCellsCache>,
    pub(crate) hook_codex: Option<llmeter_collector::hooks::HookStatus>,
    pub(crate) hook_claude: Option<llmeter_collector::hooks::HookStatus>,
    _search_subscription: Subscription,
    _overview_date_subscription: Subscription,
    _appearance_subscription: Subscription,
    _limit_subscription: Subscription,
    refresh_task: Option<gpui::Task<()>>,
}

impl LLMeterView {
    pub fn new(
        collector: Collector,
        limit_store: Entity<LimitStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let repository = UsageRepository::new(collector.engine().database().clone());
        let limits = limit_store.read(cx).snapshot().clone();
        let limits_refreshing = limit_store.read(cx).refreshing();
        let menu_bar_enabled = setting_flag(repository.database(), MENU_BAR_SETTING);
        let (star_sender, star_receiver) = std::sync::mpsc::channel();
        let (snapshot_sender, snapshot_receiver) = std::sync::mpsc::channel();
        let (overview_sender, overview_receiver) = std::sync::mpsc::channel();
        let theme_pref = ThemePreference::from_setting(
            repository.database().get_setting("theme").ok().flatten(),
        );
        let locale_pref = LocalePreference::from_setting(
            repository.database().get_setting("locale").ok().flatten(),
        );
        let trae_cn_usage_enabled = repository
            .database()
            .get_setting(TRAE_CN_USAGE_SETTING)
            .ok()
            .flatten()
            .is_some_and(|value| matches!(value.trim(), "1" | "true"));
        let currency = DisplayCurrency::from_setting(
            repository
                .database()
                .get_setting(CURRENCY_SETTING)
                .ok()
                .flatten(),
        );
        let fx_rates = llmeter_collector::fx::load_cached_exchange_rates(
            llmeter_collector::hooks::data_dir().join("cache"),
        );
        i18n::apply(locale_pref);
        if !cfg!(test) {
            let star_cache_dir = llmeter_collector::hooks::data_dir().join("cache");
            std::thread::Builder::new()
                .name("llmeter-stars".into())
                .spawn(move || {
                    let _ = star_sender.send(llmeter_collector::repo::cached_github_stargazers(
                        &star_cache_dir,
                    ));
                })
                .ok();
        }
        let now = Local::now();
        let today = now.date_naive();
        let overview_period = OverviewPeriod::default();
        let overview_custom_range = (today, today);
        let initial_session_providers = repository.get_session_providers().unwrap_or_default();
        let database_path = repository.database().path().to_path_buf();
        let dashboard_cache = cx
            .try_global::<AppShellGlobal>()
            .map(|shell| shell.0.read(cx).dashboard_cache.clone());
        let cached_snapshot = dashboard_cache.as_ref().and_then(|cache| {
            cache
                .borrow()
                .as_ref()
                .filter(|snapshot| {
                    snapshot.today_start == Some(local_midnight(today))
                        && snapshot.database_path == database_path
                })
                .cloned()
        });
        let (snapshot, has_session_count) = if let Some(snapshot) = cached_snapshot {
            (snapshot, false)
        } else {
            // Seed the first frame from indexed usage, without waiting for collection.
            let (start, end) = overview_period.bounds(now, overview_custom_range);
            let half_hourly = overview_period.uses_half_hour_trend(overview_custom_range);
            match UiSnapshot::load(
                &repository,
                now,
                start,
                end,
                half_hourly,
                SessionLoad::Count,
            ) {
                Ok(snapshot) => {
                    if let Some(cache) = &dashboard_cache {
                        *cache.borrow_mut() = Some(snapshot.clone());
                    }
                    (snapshot, true)
                }
                Err(error) => {
                    tracing::warn!(%error, "snapshot query failed");
                    let mut fallback = UiSnapshot::empty(database_path);
                    fallback
                        .warnings
                        .push(format!("{SNAPSHOT_LOAD_ERROR_PREFIX}: {error}"));
                    (fallback, false)
                }
            }
        };
        let overview_date_range = cx.new(|cx| {
            let mut picker = DatePickerState::range(window, cx).date_format("%Y-%m-%d");
            let (start, end) = overview_custom_range;
            picker.set_date(
                Date::Range(Some(civil_date(start)), Some(civil_date(end))),
                window,
                cx,
            );
            picker
        });
        let _overview_date_subscription =
            cx.subscribe(&overview_date_range, |this, _, event, cx| {
                let DatePickerEvent::Change(PickerDateTime::Range(Some(start), Some(end))) = event
                else {
                    return;
                };
                this.set_overview_custom_range(
                    naive_date(start.date()),
                    naive_date(end.date()),
                    cx,
                );
            });
        let session_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("sessions.search_placeholder").to_string())
        });
        let _search_subscription = cx.subscribe(&session_search, |this, _input, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.reset_session_scroll();
                cx.notify();
            }
        });
        let weak = cx.entity().downgrade();
        let _appearance_subscription = window.observe_window_appearance(move |window, cx| {
            let _ = weak.update(cx, |view, cx| {
                if view.theme_pref == ThemePreference::System {
                    view.apply_theme(window, cx);
                }
            });
        });
        let _limit_subscription =
            cx.subscribe(&limit_store, |this, store, event, cx| match event {
                LimitStoreEvent::Updated => {
                    let store = store.read(cx);
                    this.limits_refreshing = store.refreshing();
                    if !this.limits_refreshing {
                        this.limits.clone_from(store.snapshot());
                    }
                    if matches!(
                        this.active_page,
                        DashboardPage::Overview | DashboardPage::Limits
                    ) {
                        cx.notify();
                    }
                }
                LimitStoreEvent::Alerts(alerts) => {
                    this.pending_alert_toasts.extend(alerts.iter().cloned());
                    cx.notify();
                }
            });
        let mut view = Self {
            collector,
            limit_store,
            snapshot_sender,
            snapshot_receiver,
            overview_sender,
            overview_receiver,
            session_load: None,
            star_receiver,
            star_count: None,
            limits,
            limits_refreshing,
            pending_alert_toasts: Vec::new(),
            menu_bar_enabled,
            snapshot,
            provider_model_ranking: OnceCell::new(),
            dashboard_cache,
            active_page: DashboardPage::Overview,
            session_provider: SessionProviderFilter::All,
            session_range: SessionRangeFilter::All,
            session_project: None,
            session_available_providers: initial_session_providers,
            session_search,
            session_scroll: UniformListScrollHandle::new(),
            session_project_open: false,
            session_provider_open: false,
            copied_session: None,
            copied_reset_task: None,
            theme_pref,
            locale_pref,
            trae_cn_usage_enabled,
            currency,
            fx_rates,
            settings_section: SettingsSection::default(),
            heatmap: cx.new(|_| HeatmapView::default()),
            overview_period,
            overview_date_range,
            overview_provider: OverviewProviderFilter::None,
            overview_custom_range,
            overview_cards_width: 0.0,
            overview_models_scroll: ScrollHandle::new(),
            snapshot_generation: 0,
            applied_snapshot_generation: 0,
            overview_generation: 0,
            applied_overview_generation: 0,
            has_session_count,
            last_sync_reload: None,
            session_filter_cache: RefCell::default(),
            session_derived_cache: SessionDerivedCache::default(),
            heatmap_data_revision: 0,
            heatmap_cells_cache: RefCell::default(),
            hook_codex: llmeter_collector::hooks::codex_hook_status().ok(),
            hook_claude: llmeter_collector::hooks::claude_hook_status().ok(),
            _search_subscription,
            _overview_date_subscription,
            _appearance_subscription,
            _limit_subscription,
            refresh_task: None,
        };
        view.apply_theme(window, cx);
        if !cfg!(test) {
            // The collector background thread and the menu bar shell are
            // process-wide; both are started once in `shell::init`.
            view.reload_snapshot(None);
        }
        let task = cx.spawn(async move |this, cx| {
            loop {
                if this
                    .update(cx, |view, cx| {
                        if view.refresh_from_events(cx) {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
            }
        });
        view.refresh_task = Some(task);
        view
    }

    pub(crate) fn apply_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::theme::install(cx);
        match self.theme_pref {
            ThemePreference::Light => UiTheme::change(ThemeMode::Light, Some(window), cx),
            ThemePreference::Dark => UiTheme::change(ThemeMode::Dark, Some(window), cx),
            ThemePreference::System => UiTheme::sync_system_appearance(Some(window), cx),
        }
    }

    pub(crate) fn set_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.theme_pref == preference {
            return;
        }
        self.theme_pref = preference;
        let database = self.collector.engine().database().clone();
        let _ = database.set_setting("theme", preference.as_str());
        self.apply_theme(window, cx);
        cx.notify();
    }
    pub(crate) fn set_currency(&mut self, currency: DisplayCurrency, cx: &mut Context<Self>) {
        if self.currency == currency {
            return;
        }
        self.currency = currency;
        let database = self.collector.engine().database().clone();
        let _ = database.set_setting(CURRENCY_SETTING, currency.as_str());
        if let Some(shell) = cx.try_global::<AppShellGlobal>() {
            let shell = shell.0.clone();
            shell.update(cx, |shell, cx| shell.refresh_status_bar(cx));
        }
        cx.notify();
    }

    pub(crate) fn format_cost(&self, usd: Option<f64>) -> String {
        currency::format_cost(usd, self.currency, &self.fx_rates)
    }

    pub(crate) fn format_amount(&self, usd: f64) -> String {
        currency::format_amount(usd, self.currency, &self.fx_rates)
    }

    pub(crate) fn set_locale_preference(
        &mut self,
        preference: LocalePreference,
        cx: &mut Context<Self>,
    ) {
        if self.locale_pref == preference {
            return;
        }
        self.locale_pref = preference;
        let database = self.collector.engine().database().clone();
        let _ = database.set_setting("locale", preference.as_str());
        i18n::apply(preference);
        if let Some(shell) = cx.try_global::<AppShellGlobal>() {
            let shell = shell.0.clone();
            shell.update(cx, |shell, cx| shell.refresh_status_bar(cx));
        }
        cx.notify();
    }

    pub(crate) fn set_settings_section(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) {
        if self.settings_section != section {
            self.settings_section = section;
            cx.notify();
        }
    }

    pub(crate) fn set_trae_cn_usage_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.trae_cn_usage_enabled == enabled {
            return;
        }
        let database = self.collector.engine().database().clone();
        if let Err(error) = database.set_setting(
            TRAE_CN_USAGE_SETTING,
            if enabled { "true" } else { "false" },
        ) {
            self.snapshot
                .warnings
                .push(format!("failed to save TRAE CN usage preference: {error}"));
            cx.notify();
            return;
        }
        self.trae_cn_usage_enabled = enabled;
        self.refresh_sessions(cx);
    }

    pub(crate) fn navigate(&mut self, page: DashboardPage, cx: &mut Context<Self>) {
        if self.active_page != page {
            self.active_page = page;
            self.session_project_open = false;
            self.session_provider_open = false;
            self.limit_store.update(cx, |store, cx| {
                store.set_page_visible(page == DashboardPage::Limits, cx)
            });
            if page == DashboardPage::Sessions {
                self.reload_filtered_sessions(cx);
            } else {
                self.session_load = None;
            }
            cx.notify();
        }
    }

    pub(crate) fn set_overview_cards_width(&mut self, width: f32) -> bool {
        let previous = crate::views::dashboard::provider_card_columns(self.overview_cards_width);
        let next = crate::views::dashboard::provider_card_columns(width);
        self.overview_cards_width = width;
        previous != next
    }

    pub(crate) fn set_overview_period(&mut self, period: OverviewPeriod, cx: &mut Context<Self>) {
        if self.overview_period == period {
            return;
        }
        self.load_overview_period(period, self.overview_custom_range, cx);
    }

    pub(crate) fn set_overview_provider(
        &mut self,
        provider: OverviewProviderFilter,
        cx: &mut Context<Self>,
    ) {
        self.overview_provider = if self.overview_provider == provider {
            OverviewProviderFilter::None
        } else {
            provider
        };
        cx.notify();
    }

    fn set_overview_custom_range(
        &mut self,
        start: NaiveDate,
        end: NaiveDate,
        cx: &mut Context<Self>,
    ) {
        let range = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        self.overview_custom_range = range;
        if self.overview_period == OverviewPeriod::Custom {
            self.load_overview_period(OverviewPeriod::Custom, range, cx);
        }
    }

    fn load_overview_period(
        &mut self,
        period: OverviewPeriod,
        custom: (NaiveDate, NaiveDate),
        cx: &mut Context<Self>,
    ) {
        self.overview_period = period;
        self.overview_models_scroll
            .set_offset(point(px(0.0), px(0.0)));
        // Period changes do not advance applied_snapshot_generation. An in-flight
        // full snapshot must still be able to land today/heatmap/session fields.
        self.snapshot_generation = self.snapshot_generation.wrapping_add(1);
        self.overview_generation = self.overview_generation.wrapping_add(1);
        let generation = self.overview_generation;
        let half_hourly = period.uses_half_hour_trend(custom);
        if cfg!(test) {
            let repository = UsageRepository::new(self.collector.engine().database().clone());
            let (start, end) = period.bounds(Local::now(), custom);
            let update = OverviewRangeUpdate {
                range: OverviewRangeSnapshot::load(&repository, start, end, half_hourly)
                    .map_err(|error| format!("overview query failed: {error}")),
                period,
                custom_range: custom,
                generation,
            };
            self.apply_overview_range(update);
            cx.notify();
            return;
        }
        let collector = self.collector.clone();
        let sender = self.overview_sender.clone();
        std::thread::Builder::new()
            .name("llmeter-overview".into())
            .spawn(move || {
                let repository = UsageRepository::new(collector.engine().database().clone());
                let (start, end) = period.bounds(Local::now(), custom);
                let _ = sender.send(OverviewRangeUpdate {
                    range: OverviewRangeSnapshot::load(&repository, start, end, half_hourly)
                        .map_err(|error| format!("overview query failed: {error}")),
                    period,
                    custom_range: custom,
                    generation,
                });
            })
            .ok();
        cx.notify();
    }

    fn apply_overview_range(&mut self, update: OverviewRangeUpdate) -> bool {
        if update.generation < self.applied_overview_generation {
            return false;
        }
        let range_matches = update.period == self.overview_period
            && (update.period != OverviewPeriod::Custom
                || update.custom_range == self.overview_custom_range);
        if !range_matches {
            return false;
        }
        match update.range {
            Ok(snapshot) => {
                if matches!(
                    self.overview_provider,
                    OverviewProviderFilter::Provider(selected)
                        if !snapshot.providers.iter().any(|usage| usage.provider == selected)
                ) {
                    self.overview_provider = OverviewProviderFilter::None;
                }
                self.applied_overview_generation = update.generation;
                self.snapshot.overview_range = snapshot;
                true
            }
            Err(error) => {
                if !self
                    .snapshot
                    .warnings
                    .iter()
                    .any(|warning| warning == &error)
                {
                    self.snapshot.warnings.push(error);
                }
                true
            }
        }
    }

    pub(crate) fn set_session_provider(
        &mut self,
        filter: SessionProviderFilter,
        cx: &mut Context<Self>,
    ) {
        self.session_provider_open = false;
        if self.session_provider == filter {
            cx.notify();
            return;
        }
        self.session_provider = filter;
        self.reset_session_scroll();
        self.reload_filtered_sessions(cx);
        cx.notify();
    }

    pub(crate) fn set_session_range(&mut self, filter: SessionRangeFilter, cx: &mut Context<Self>) {
        if self.session_range == filter {
            return;
        }
        self.session_range = filter;
        self.reset_session_scroll();
        self.reload_filtered_sessions(cx);
        cx.notify();
    }

    fn session_query(&self) -> SessionQuery {
        SessionQuery {
            provider: match self.session_provider {
                SessionProviderFilter::All => None,
                SessionProviderFilter::Provider(provider) => Some(provider),
            },
            ended_after: self.session_range.start(Utc::now()),
        }
    }

    fn reload_filtered_sessions(&mut self, cx: &Context<Self>) {
        if self.active_page != DashboardPage::Sessions {
            return;
        }
        // Compare filter choices, not the moving timestamp of a relative range.
        // Publish the current read even if a busy collector requests another.
        if let Some(load) = &mut self.session_load
            && load.provider == self.session_provider
            && load.range == self.session_range
        {
            load.refresh_pending = true;
            return;
        }
        let repository = UsageRepository::new(self.collector.engine().database().clone());
        let query = self.session_query();
        let task = cx.spawn(async move |this, cx| {
            let (sessions, providers) = cx
                .background_executor()
                .spawn(async move {
                    let providers = repository.get_session_providers().ok();
                    let sessions = repository
                        .get_sessions_matching(query)
                        .map_err(|error| format!("session query failed: {error}"));
                    (sessions, providers)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let pending = view
                    .session_load
                    .take()
                    .is_some_and(|load| load.refresh_pending);
                if view.apply_sessions(sessions, providers) {
                    cx.notify();
                }
                if pending {
                    view.reload_filtered_sessions(cx);
                }
            });
        });
        self.session_load = Some(SessionLoadTask {
            provider: self.session_provider,
            range: self.session_range,
            refresh_pending: false,
            _task: task,
        });
    }

    fn apply_sessions(
        &mut self,
        sessions: Result<Vec<SessionSummary>, String>,
        providers: Option<Vec<Provider>>,
    ) -> bool {
        match sessions {
            Ok(sessions) => {
                // An Overview link can select a new project without changing
                // the provider/range query or any row returned by that query.
                let cleared_project = self
                    .session_project
                    .take_if(|project| {
                        !sessions.iter().any(|session| {
                            session.project_label().as_deref() == Some(project.as_str())
                        })
                    })
                    .is_some();
                if providers
                    .as_ref()
                    .is_none_or(|p| *p == self.session_available_providers)
                    && sessions == self.snapshot.sessions
                {
                    return cleared_project;
                }
                self.snapshot.sessions = sessions;
                // Invalidate all derived data together, regardless of which
                // menu or search result is requested first.
                self.session_filter_cache.get_mut().valid = false;
                self.session_derived_cache = SessionDerivedCache::default();
                if let Some(providers) = providers {
                    self.session_available_providers = providers;
                }
                true
            }
            Err(error) => {
                if !self
                    .snapshot
                    .warnings
                    .iter()
                    .any(|warning| warning == &error)
                {
                    self.snapshot.warnings.push(error);
                }
                true
            }
        }
    }

    pub(crate) fn set_session_project(&mut self, project: Option<String>, cx: &mut Context<Self>) {
        self.session_project = project;
        self.session_project_open = false;
        self.session_provider_open = false;
        self.reset_session_scroll();
        cx.notify();
    }

    fn reset_session_scroll(&self) {
        self.session_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.0), px(0.0)));
    }

    pub(crate) fn toggle_session_projects(&mut self, cx: &mut Context<Self>) {
        self.session_project_open = !self.session_project_open;
        self.session_provider_open = false;
        cx.notify();
    }

    pub(crate) fn toggle_session_providers(&mut self, cx: &mut Context<Self>) {
        self.session_provider_open = !self.session_provider_open;
        self.session_project_open = false;
        cx.notify();
    }

    pub(crate) fn show_session_detail(
        &mut self,
        session: SessionSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let palette = Palette::from_app(cx);
        let detail = cx.new(|_| SessionDetailView::new(palette));
        let weak_detail = detail.downgrade();
        let session_for_load = session.clone();
        cx.spawn(async move |_, cx| {
            let transcript = cx
                .background_executor()
                .spawn(async move {
                    load_session_transcript(&session_for_load).map_err(|error| format!("{error:#}"))
                })
                .await;
            let _ = weak_detail.update(cx, |detail, cx| {
                detail.set_transcript(transcript, cx);
            });
        })
        .detach();
        window.open_sheet(cx, move |sheet, _, _| {
            session_detail_sheet(sheet, detail.clone())
        });
    }

    pub(crate) fn copy_resume_command(&mut self, session: &SessionSummary, cx: &mut Context<Self>) {
        let Some(command) = session.resume_command() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(command));
        let key = session_key(session);
        self.copied_session = Some(key.clone());
        self.copied_reset_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |view, cx| {
                if view.copied_session.as_deref() == Some(key.as_str()) {
                    view.copied_session = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(crate) fn is_copied(&self, session: &SessionSummary) -> bool {
        self.copied_session
            .as_deref()
            .is_some_and(|value| value == session_key(session))
    }

    pub(crate) fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        let collector = self.collector.clone();
        std::thread::Builder::new()
            .name("llmeter-manual-sync".into())
            .spawn(move || {
                let _ = collector.sync_now();
            })
            .ok();
        cx.notify();
    }

    pub(crate) fn hook_action(
        &mut self,
        provider: llmeter_core::Provider,
        action: crate::views::settings::HookUiAction,
        cx: &mut Context<Self>,
    ) {
        let executable = std::env::current_exe().ok();
        let status = match (action, provider, executable.as_deref()) {
            (
                crate::views::settings::HookUiAction::Install,
                llmeter_core::Provider::Codex,
                Some(path),
            ) => llmeter_collector::hooks::install_codex_hook(path).ok(),
            (
                crate::views::settings::HookUiAction::Install,
                llmeter_core::Provider::Claude,
                Some(path),
            ) => llmeter_collector::hooks::install_claude_hook(path).ok(),
            (crate::views::settings::HookUiAction::Uninstall, llmeter_core::Provider::Codex, _) => {
                llmeter_collector::hooks::uninstall_codex_hook().ok()
            }
            (
                crate::views::settings::HookUiAction::Uninstall,
                llmeter_core::Provider::Claude,
                _,
            ) => llmeter_collector::hooks::uninstall_claude_hook().ok(),
            _ => None,
        };
        if let Some(status) = status {
            self.snapshot.warnings.push(status.detail);
        }
        self.hook_codex = llmeter_collector::hooks::codex_hook_status().ok();
        self.hook_claude = llmeter_collector::hooks::claude_hook_status().ok();
        cx.notify();
    }

    pub(crate) fn refresh_limits(&mut self, cx: &mut Context<Self>) {
        self.limit_store.update(cx, |store, cx| store.refresh(cx));
    }

    pub(crate) fn connect_zcode(&mut self, cx: &mut Context<Self>) {
        self.limit_store
            .update(cx, |store, cx| store.connect_zcode(cx));
    }

    pub(crate) fn limit_alerts_enabled(&self, cx: &App) -> bool {
        self.limit_store.read(cx).alerts_enabled()
    }

    /// Keeps the app in the menu bar after the last window closes.
    pub(crate) fn set_menu_bar_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.menu_bar_enabled == enabled {
            return;
        }
        if let Err(error) = self
            .collector
            .engine()
            .database()
            .set_setting(MENU_BAR_SETTING, if enabled { "true" } else { "false" })
        {
            self.snapshot
                .warnings
                .push(format!("failed to save menu bar preference: {error}"));
            cx.notify();
            return;
        }
        self.menu_bar_enabled = enabled;
        self.limit_store.update(cx, |store, cx| {
            store.set_background_refresh(enabled || store.alerts_enabled(), cx)
        });
        if let Some(shell) = cx.try_global::<AppShellGlobal>() {
            let shell = shell.0.clone();
            shell.update(cx, |shell, cx| shell.set_menu_bar_enabled(enabled, cx));
        }
        cx.notify();
    }

    /// System notifications and in-app toasts when a limit window is nearly
    /// used up, exhausted, or resets.
    pub(crate) fn set_limit_alerts_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.limit_alerts_enabled(cx) == enabled {
            return;
        }
        if let Err(error) = self
            .collector
            .engine()
            .database()
            .set_setting(LIMIT_ALERTS_SETTING, if enabled { "true" } else { "false" })
        {
            self.snapshot
                .warnings
                .push(format!("failed to save limit alert preference: {error}"));
            cx.notify();
            return;
        }
        self.limit_store.update(cx, |store, cx| {
            store.set_alerts_enabled(enabled);
            store.set_background_refresh(enabled || self.menu_bar_enabled, cx);
        });
        if enabled {
            // Posting is what makes macOS ask for notification permission, so
            // the prompt appears right after the user opts in.
            post_system_notification(
                "limit-alerts-enabled",
                t!("alerts.enabled_title").to_string(),
                t!("alerts.enabled_body").to_string(),
                cx,
            );
        }
        cx.notify();
    }

    /// Pushes queued limit alerts as in-app toasts (system notifications are
    /// posted by the store itself).
    fn flush_alert_toasts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_alert_toasts.is_empty() {
            return;
        }
        let now = Utc::now();
        for alert in self.pending_alert_toasts.drain(..) {
            window.push_notification(
                Notification::warning(alert.body(now)).title(alert.title()),
                cx,
            );
        }
    }

    pub(crate) fn visible_session_indices(&self, cx: &gpui::App) -> Rc<Vec<usize>> {
        let input = self.session_search.read(cx).value();
        let query = input.trim();
        {
            let cache = self.session_filter_cache.borrow();
            if cache.valid
                && cache.query == query
                && cache.provider == self.session_provider
                && cache.range == self.session_range
                && cache.project == self.session_project
            {
                return cache.indices.clone();
            }
        }
        // Computed only on a cache miss; keying the cache on the filter enum
        // instead of this timestamp is what makes Days7/30/90 hits possible.
        let range_start = self.session_range.start(Utc::now());
        let needle = query.to_ascii_lowercase();
        let search = (!needle.is_empty() && !needle.contains('\0')).then(|| {
            self.session_derived_cache.search.get_or_init(|| {
                self.snapshot
                    .sessions
                    .iter()
                    .map(SessionSummary::search_text)
                    .collect()
            })
        });
        let indices = self
            .snapshot
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| self.session_provider.matches(session.provider))
            .filter(|(_, session)| range_start.is_none_or(|start| session.ended_at >= start))
            .filter(|(_, session)| {
                self.session_project.as_ref().is_none_or(|project| {
                    session.project_label().as_deref() == Some(project.as_str())
                })
            })
            .filter(|(index, session)| match search {
                Some(texts) => texts[*index].contains(&needle),
                None => needle.is_empty() || session.matches_query(query),
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let indices = Rc::new(indices);
        *self.session_filter_cache.borrow_mut() = SessionFilterCache {
            valid: true,
            query: query.into(),
            provider: self.session_provider,
            range: self.session_range,
            project: self.session_project.clone(),
            indices: indices.clone(),
        };
        indices
    }

    pub(crate) fn session_providers(&self) -> &[Provider] {
        self.session_derived_cache.providers.get_or_init(|| {
            let mut providers = self.session_available_providers.clone();
            if providers.is_empty() {
                for session in &self.snapshot.sessions {
                    if !providers.contains(&session.provider) {
                        providers.push(session.provider);
                    }
                }
            }
            providers.sort_by_key(|provider| provider.display_name());
            providers
        })
    }

    pub(crate) fn cached_heatmap_cells(
        &self,
        today: NaiveDate,
    ) -> Rc<Vec<crate::views::dashboard::HeatmapCell>> {
        {
            let cache = self.heatmap_cells_cache.borrow();
            if cache.valid && cache.revision == self.heatmap_data_revision && cache.today == today {
                return cache.cells.clone();
            }
        }
        let cells = Rc::new(crate::views::dashboard::build_heatmap_cells(
            &self.snapshot.heatmap_daily,
            &self.snapshot.heatmap_models,
            today,
            crate::views::dashboard::HEATMAP_WEEKS,
        ));
        *self.heatmap_cells_cache.borrow_mut() = crate::views::dashboard::HeatmapCellsCache {
            valid: true,
            revision: self.heatmap_data_revision,
            today,
            cells: cells.clone(),
        };
        cells
    }

    pub(crate) fn session_projects(&self) -> &[String] {
        self.session_derived_cache.projects.get_or_init(|| {
            let mut names = self
                .snapshot
                .sessions
                .iter()
                .filter_map(SessionSummary::project_label)
                .collect::<Vec<_>>();
            names.sort_unstable();
            names.dedup();
            names
        })
    }

    fn refresh_from_events(&mut self, cx: &Context<Self>) -> bool {
        let mut changed = false;
        let mut pending_reload = None;
        while let Some(event) = self.collector.try_recv() {
            match event {
                CollectorEvent::UsageChanged(result) => {
                    let data_changed = result.events_inserted > 0 || result.tokens_added > 0;
                    // No-op syncs (e.g. hook signals racing the watcher) only
                    // need a periodic refresh, not one per signal burst.
                    let throttled = !data_changed
                        && self
                            .last_sync_reload
                            .is_some_and(|at| at.elapsed() < Duration::from_secs(60));
                    if !throttled {
                        if data_changed {
                            self.last_sync_reload = None;
                        } else {
                            self.last_sync_reload = Some(Instant::now());
                        }
                        pending_reload = Some(Some((Utc::now(), result.warnings)));
                    } else {
                        self.snapshot.last_sync = Some(Utc::now());
                        changed |= self.shows_sync_time();
                    }
                }
                CollectorEvent::PricingUpdated => {
                    pending_reload.get_or_insert(None);
                }
                CollectorEvent::FxUpdated(rates) => {
                    changed |= self.fx_rates != rates;
                    self.fx_rates = rates;
                }
            }
        }
        while let Ok(stars) = self.star_receiver.try_recv() {
            changed |= self.star_count != stars;
            self.star_count = stars;
        }
        if let Some(sync) = pending_reload {
            // Only the initial-load retry control displays snapshot progress.
            // Otherwise wait for the data before invalidating the page.
            changed |=
                self.active_page == DashboardPage::Overview && self.snapshot.today_start.is_none();
            self.reload_snapshot(sync);
            self.reload_filtered_sessions(cx);
        }
        while let Ok(update) = self.snapshot_receiver.try_recv() {
            if self.apply_snapshot(update) {
                changed = true;
            }
        }
        while let Ok(update) = self.overview_receiver.try_recv() {
            if self.apply_overview_range(update) {
                changed |= matches!(
                    self.active_page,
                    DashboardPage::Overview | DashboardPage::Settings
                );
            }
        }
        changed
    }

    pub(crate) fn snapshot_refreshing(&self) -> bool {
        self.snapshot_generation != self.applied_snapshot_generation
    }

    pub(crate) fn reload_snapshot(&mut self, sync: Option<(chrono::DateTime<Utc>, Vec<String>)>) {
        let refresh_session_count = sync.is_some() || !self.has_session_count;
        self.snapshot_generation = self.snapshot_generation.wrapping_add(1);
        let update_meta = (
            self.overview_period,
            self.overview_custom_range,
            self.snapshot_generation,
            self.overview_generation,
        );
        let collector = self.collector.clone();
        let now = Local::now();
        let (overview_start, overview_end) =
            self.overview_period.bounds(now, self.overview_custom_range);
        let half_hourly = self
            .overview_period
            .uses_half_hour_trend(self.overview_custom_range);
        let load = move || {
            let repository = UsageRepository::new(collector.engine().database().clone());
            let (snapshot, load_error) = match UiSnapshot::load(
                &repository,
                now,
                overview_start,
                overview_end,
                half_hourly,
                if refresh_session_count {
                    SessionLoad::Count
                } else {
                    SessionLoad::Skip
                },
            ) {
                Ok(snapshot) => {
                    let detections = if !cfg!(test) && sync.is_some() {
                        collector.refresh_detections()
                    } else {
                        collector.cached_detections()
                    };
                    (Some(snapshot.with_detections(detections)), None)
                }
                Err(error) => {
                    tracing::warn!(%error, "snapshot query failed");
                    (None, Some(format!("{SNAPSHOT_LOAD_ERROR_PREFIX}: {error}")))
                }
            };
            SnapshotUpdate {
                snapshot,
                load_error,
                sync,
                refresh_session_count,
                period: update_meta.0,
                custom_range: update_meta.1,
                generation: update_meta.2,
                overview_generation: update_meta.3,
            }
        };
        if cfg!(test) {
            self.apply_snapshot(load());
            return;
        }
        let sender = self.snapshot_sender.clone();
        let worker = std::thread::Builder::new()
            .name("llmeter-snapshot".into())
            .spawn(move || {
                let _ = sender.send(load());
            });
        if let Err(error) = worker {
            tracing::warn!(%error, "could not start dashboard query");
            self.apply_snapshot(SnapshotUpdate {
                snapshot: None,
                load_error: Some(format!("{SNAPSHOT_LOAD_ERROR_PREFIX}: {error}")),
                sync: None,
                refresh_session_count,
                period: update_meta.0,
                custom_range: update_meta.1,
                generation: update_meta.2,
                overview_generation: update_meta.3,
            });
        }
    }

    fn apply_snapshot(&mut self, update: SnapshotUpdate) -> bool {
        if update.generation < self.applied_snapshot_generation {
            return false;
        }
        self.applied_snapshot_generation = update.generation;

        if let Some(error) = update.load_error {
            if let Some((timestamp, warnings)) = update.sync {
                self.snapshot.last_sync = Some(timestamp);
                for warning in warnings {
                    if !self
                        .snapshot
                        .warnings
                        .iter()
                        .any(|existing| existing == &warning)
                    {
                        self.snapshot.warnings.push(warning);
                    }
                }
            }
            if !self
                .snapshot
                .warnings
                .iter()
                .any(|warning| warning == &error)
            {
                self.snapshot.warnings.push(error);
            }
            return true;
        }

        let SnapshotUpdate {
            snapshot: Some(mut snapshot),
            sync,
            refresh_session_count,
            period,
            custom_range,
            overview_generation,
            ..
        } = update
        else {
            return false;
        };

        if let Some((timestamp, warnings)) = sync {
            snapshot = snapshot.with_sync(timestamp, warnings);
        } else {
            snapshot.last_sync = self.snapshot.last_sync;
            snapshot.warnings = self
                .snapshot
                .warnings
                .iter()
                .filter(|warning| !warning.starts_with(SNAPSHOT_LOAD_ERROR_PREFIX))
                .cloned()
                .collect();
        }

        if refresh_session_count {
            self.has_session_count = true;
        } else {
            snapshot.session_count = self.snapshot.session_count;
        }

        // New windows start on Day; never put another period's charts under that label.
        if period == OverviewPeriod::Day
            && let Some(cache) = &self.dashboard_cache
        {
            *cache.borrow_mut() = Some(snapshot.clone());
        }

        let range_matches = period == self.overview_period
            && (period != OverviewPeriod::Custom || custom_range == self.overview_custom_range);
        let overview_is_current = overview_generation >= self.applied_overview_generation;
        if range_matches && overview_is_current {
            if matches!(
                self.overview_provider,
                OverviewProviderFilter::Provider(selected)
                    if !snapshot
                        .overview_range
                        .providers
                        .iter()
                        .any(|usage| usage.provider == selected)
            ) {
                self.overview_provider = OverviewProviderFilter::None;
            }
        } else {
            snapshot.overview_range = self.snapshot.overview_range.clone();
        }
        // Always retain fresh data for later navigation, but only redraw if
        // the active page (or the sidebar shared by every page) uses it.
        let old = &self.snapshot;
        let heatmap_changed = snapshot.heatmap_daily != old.heatmap_daily
            || snapshot.heatmap_models != old.heatmap_models;
        if heatmap_changed {
            self.heatmap_data_revision = self.heatmap_data_revision.wrapping_add(1);
        }
        let changed = snapshot.today.total_tokens != old.today.total_tokens
            || snapshot.today.estimated_cost_usd != old.today.estimated_cost_usd
            || (self.shows_sync_time() && snapshot.last_sync != old.last_sync)
            || match self.active_page {
                DashboardPage::Overview => {
                    heatmap_changed
                        || snapshot.today_start != old.today_start
                        || snapshot.seven_days != old.seven_days
                        || snapshot.thirty_days != old.thirty_days
                        || snapshot.overview_range != old.overview_range
                        || snapshot.session_count != old.session_count
                        || snapshot.projects != old.projects
                        || snapshot.detections != old.detections
                }
                DashboardPage::Providers => {
                    snapshot.providers != old.providers
                        || snapshot.models != old.models
                        || snapshot.detections != old.detections
                }
                DashboardPage::Projects => snapshot.projects != old.projects,
                DashboardPage::Settings => {
                    snapshot.warnings.len() != old.warnings.len()
                        || (self.settings_section == SettingsSection::Data
                            && (snapshot.warnings != old.warnings
                                || snapshot.detections != old.detections))
                }
                // Each of these has a separate data subscription.
                DashboardPage::Sessions | DashboardPage::Limits => false,
            };

        // Dashboard queries only count sessions. Keep the separately loaded
        // list and its derived indices together without cloning either.
        std::mem::swap(&mut snapshot.sessions, &mut self.snapshot.sessions);
        self.provider_model_ranking.take();
        self.snapshot = snapshot;
        changed
    }

    fn shows_sync_time(&self) -> bool {
        self.active_page == DashboardPage::Overview
            || (self.active_page == DashboardPage::Settings
                && self.settings_section == SettingsSection::Data)
    }
}

pub(crate) fn session_key(session: &SessionSummary) -> String {
    format!(
        "{}:{}:{}",
        session.provider.as_str(),
        session.session_id.as_deref().unwrap_or_default(),
        session.source_file.as_deref().unwrap_or_default()
    )
}

/// Convert a chrono date to the jiff civil date the date picker uses.
///
/// Ranges always start from today or from the picker itself, so the year is
/// within the range `Date::constant` accepts.
fn civil_date(date: NaiveDate) -> jiff::civil::Date {
    jiff::civil::Date::constant(date.year() as i16, date.month() as i8, date.day() as i8)
}

fn naive_date(date: jiff::civil::Date) -> NaiveDate {
    NaiveDate::from_ymd_opt(
        i32::from(date.year()),
        date.month() as u32,
        date.day() as u32,
    )
    .expect("jiff civil dates are valid proleptic Gregorian dates")
}

impl Render for LLMeterView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        self.flush_alert_toasts(window, cx);

        // Sheets, dialogs and notifications are Root plugins that overlay the
        // window themselves, so the view only renders its own surface.
        div().relative().size_full().child(dashboard(self, cx))
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use super::{
        CURRENCY_SETTING, DisplayCurrency, LLMeterView, LocalePreference, OverviewPeriod,
        OverviewProviderFilter, SnapshotUpdate, UiSnapshot,
    };
    use crate::limit_store::LimitStore;
    use crate::views::dashboard::DashboardPage;
    use crate::views::sessions::{SessionProviderFilter, SessionRangeFilter};
    use chrono::{Duration, Local, NaiveDate, TimeZone, Utc};
    use gpui::{
        AppContext, Context, Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext,
        TouchPhase, point, px,
    };
    use gpui_component::{ActiveTheme, Root, WindowExt};
    use llmeter_collector::Collector;
    use llmeter_core::{
        LimitSource, LimitWindow, Provider, ProviderLimits, ResetCredit, UsageEvent,
    };
    use llmeter_storage::{Database, ModelUsage, ProviderUsage, SessionSummary};

    fn scroll(
        view_position: gpui::Point<gpui::Pixels>,
        delta: gpui::Point<gpui::Pixels>,
        cx: &mut gpui::VisualTestContext,
    ) {
        cx.simulate_event(ScrollEvent {
            position: view_position,
            delta: ScrollDelta::Pixels(delta),
            modifiers: Default::default(),
            touch_phase: TouchPhase::Moved,
            source: Default::default(),
        });
    }

    fn fake_sessions(count: usize) -> Vec<SessionSummary> {
        let now = Utc::now();
        (0..count)
            .map(|index| SessionSummary {
                provider: Provider::Claude,
                session_id: Some(format!("session-{index}")),
                source_file: Some(format!("/tmp/project-{index}/session.jsonl")),
                project_name: Some(format!("Project {index}")),
                project_path: None,
                model: Some("claude-opus".into()),
                started_at: now - Duration::hours(index as i64 + 1),
                ended_at: now - Duration::hours(index as i64),
                turn_count: 4,
                total_tokens: 1_000 + index as u64,
                estimated_cost_usd: Some(0.01),
            })
            .collect()
    }

    /// The view needs the app-level limit store; tests build one per view.
    fn test_limit_store(
        collector: &Collector,
        cx: &mut Context<LLMeterView>,
    ) -> Entity<LimitStore> {
        cx.new(|cx| LimitStore::new(collector.engine().database().clone(), cx))
    }

    fn setup_sessions_page(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<LLMeterView>, &mut gpui::VisualTestContext) {
        let database = Database::open_in_memory().expect("in-memory database");
        let collector = Collector::new(database);
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            LLMeterView::new(
                collector.clone(),
                test_limit_store(&collector, cx),
                window,
                cx,
            )
        });
        view.update(cx, |view, _| {
            view.snapshot.sessions = fake_sessions(60);
            view.active_page = DashboardPage::Sessions;
        });
        (view, cx)
    }

    fn fill_rankings(snapshot: &mut UiSnapshot, count: usize) {
        for index in 0..count {
            let total_tokens = (count - index) as u64;
            snapshot.projects.push(llmeter_storage::ProjectUsage {
                project_name: format!("project-{index}"),
                project_path: None,
                total_tokens,
                estimated_cost_usd: Some(0.25),
                last_activity: None,
            });
            snapshot.models.push(ModelUsage {
                provider: Provider::Codex,
                model: format!("model-{index}"),
                total_tokens,
                estimated_cost_usd: Some(0.25),
            });
        }
    }

    #[gpui::test]
    fn rankings_render_only_visible_rows_and_keep_page_scrolling(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(980.0), px(640.0)));
        view.update(cx, |view, _| {
            fill_rankings(&mut view.snapshot, 100);
            view.snapshot.models[1].total_tokens = 0;
            view.snapshot.models[3].model = "MODEL-0".into();
            view.snapshot.models[3].provider = Provider::Pi;
        });
        for (page, first_id, next_id, last_id) in [
            (
                DashboardPage::Providers,
                "model-row-model-0",
                "model-row-model-2",
                "model-row-model-99",
            ),
            (
                DashboardPage::Projects,
                "project-row-project-0",
                "project-row-project-1",
                "project-row-project-99",
            ),
        ] {
            view.update(cx, |view, cx| {
                view.active_page = page;
                cx.notify();
            });
            let draw = |cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| window.draw(cx).clear(cx))
            };
            draw(cx);
            let first = cx.debug_bounds(first_id).expect("first row");
            let next = cx.debug_bounds(next_id).expect("next row");
            assert!(next.origin.y >= first.bottom());
            assert!(cx.debug_bounds(last_id).is_none(), "offscreen row rendered");
            if page == DashboardPage::Providers {
                assert!(
                    cx.debug_bounds("model-row-model-1").is_none(),
                    "zero-token row visible"
                );
                assert!(
                    cx.debug_bounds("model-row-MODEL-0").is_none(),
                    "same model listed twice across agents"
                );
            }
            let position = point(px(660.0), px(380.0));
            scroll(position, point(px(0.0), px(-12_000.0)), cx);
            draw(cx);
            assert!(cx.debug_bounds(first_id).is_none());
            let last = cx.debug_bounds(last_id).expect("last row reachable");
            assert!(last.bottom() <= px(640.0));
            scroll(position, point(px(0.0), px(12_000.0)), cx);
            draw(cx);
            assert_eq!(cx.debug_bounds(first_id).unwrap(), first);
        }
    }

    #[gpui::test]
    #[ignore = "manual page performance guard; see README"]
    fn page_scroll_frame_budget(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(980.0), px(640.0)));
        view.update(cx, |view, _| {
            fill_rankings(&mut view.snapshot, 1_000);
            view.apply_sessions(Ok(fake_sessions(10_000)), None);
        });
        for page in [
            DashboardPage::Projects,
            DashboardPage::Providers,
            DashboardPage::Sessions,
        ] {
            view.update(cx, |view, cx| {
                view.active_page = page;
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let started = std::time::Instant::now();
            for step in 0..60 {
                let delta = if step < 30 { -48.0 } else { 48.0 };
                scroll(point(px(600.0), px(450.0)), point(px(0.0), px(delta)), cx);
                cx.update(|window, cx| window.draw(cx).clear(cx));
            }
            let elapsed = started.elapsed();
            eprintln!("{page:?}: 60 scroll steps (dispatch + draw): {elapsed:?}");
            assert!(
                elapsed < std::time::Duration::from_secs(1),
                "{page:?}: 60 scroll inputs exceeded the 1-second CPU frame budget"
            );
        }
        let input = view.read_with(cx, |view, _| view.session_search.clone());
        let started = std::time::Instant::now();
        for query in [
            "s",
            "se",
            "ses",
            "sess",
            "sessi",
            "session",
            "session-9",
            "session-99",
        ] {
            cx.update(|window, cx| {
                input.update(cx, |input, cx| input.set_value(query, window, cx));
                window.draw(cx).clear(cx);
            });
        }
        eprintln!("8 search edits + draw: {:?}", started.elapsed());
        assert_eq!(
            view.read_with(cx, |view, cx| view.visible_session_indices(cx).len()),
            111
        );
    }

    #[gpui::test]
    fn session_search_reuses_fields_until_the_results_change(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        let input = view.read_with(cx, |view, _| view.session_search.clone());
        let set_query = |query: &'static str, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                input.update(cx, |input, cx| input.set_value(query, window, cx));
            });
            view.read_with(cx, |view, cx| {
                let actual = view.visible_session_indices(cx);
                let expected = view
                    .snapshot
                    .sessions
                    .iter()
                    .enumerate()
                    .filter_map(|(i, row)| row.matches_query(query).then_some(i))
                    .collect::<Vec<_>>();
                assert_eq!(actual.as_ref(), &expected, "{query:?}");
            });
        };
        for query in [
            " Project 2 ",
            "CLAUDE",
            "opusSESSION",
            "opus\0session",
            "session-5",
        ] {
            set_query(query, cx);
        }
        view.update(cx, |view, _| {
            view.apply_sessions(Ok(fake_sessions(3)), None);
        });
        set_query("session-5", cx);
        set_query("", cx);
    }

    #[gpui::test]
    fn session_query_finishes_without_waiting_for_collector_poll(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.set_session_provider(SessionProviderFilter::Provider(Provider::Codex), cx);
            view.navigate(DashboardPage::Settings, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.snapshot.sessions.len()),
            60
        );
        view.update(cx, |view, cx| view.navigate(DashboardPage::Sessions, cx));
        cx.run_until_parked();
        // No events in the underlying database, no simulated clock advance.
        assert!(view.read_with(cx, |view, _| view.snapshot.sessions.is_empty()));
    }

    #[gpui::test]
    fn session_refresh_bursts_deliver_in_flight_and_latest_results(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.run_until_parked();
        let db = view.read_with(cx, |view, _| view.collector.engine().database().clone());
        db.insert_usage_events(&[indexed_usage()]).unwrap();
        view.update(cx, |view, cx| {
            view.session_range = SessionRangeFilter::Days7;
            view.reload_filtered_sessions(cx);
        });
        // Finish the first read but leave its UI callback queued.
        assert!(cx.dispatcher.tick(false));
        assert!(cx.dispatcher.tick(true));
        db.clear_usage_and_cursors().unwrap();
        view.update(cx, |view, cx| {
            for _ in 0..4 {
                view.reload_filtered_sessions(cx);
            }
        });
        let count = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| view.snapshot.sessions.len())
        };
        while count(cx) == 60 {
            assert!(cx.dispatcher.tick(false), "pending query did not complete");
        }
        assert_eq!(
            count(cx),
            1,
            "a refresh must not cancel an identical filter"
        );
        cx.run_until_parked();
        assert_eq!(count(cx), 0, "the last refresh must not be lost");
    }

    #[gpui::test]
    fn session_project_is_validated_even_when_results_are_unchanged(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, cx| {
            view.session_provider = SessionProviderFilter::Provider(Provider::Claude);
            let rows = view.snapshot.sessions.clone();
            view.navigate(DashboardPage::Overview, cx);
            view.set_session_project(Some("Codex-only project".into()), cx);
            view.navigate(DashboardPage::Sessions, cx);
            assert!(view.visible_session_indices(cx).is_empty());
            assert!(view.apply_sessions(Ok(rows.clone()), None));
            assert_eq!(view.session_project, None);
            assert_eq!(view.visible_session_indices(cx).len(), rows.len());
            view.set_session_project(Some("Project 1".into()), cx);
            assert!(!view.apply_sessions(Ok(rows), None));
            assert_eq!(view.session_project.as_deref(), Some("Project 1"));
        });
    }

    #[gpui::test]
    fn session_choices_follow_the_latest_query(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, _| {
            assert_eq!(view.session_projects().len(), 60);
            let mut session = fake_sessions(1).remove(0);
            session.project_name = Some("new project".into());
            view.apply_sessions(Ok(vec![session]), Some(vec![Provider::Claude]));
            assert_eq!(view.session_providers(), &[Provider::Claude]);
            assert_eq!(view.session_projects(), &["new project"]);
        });
    }

    /// Regression test: scrolling the session list must survive re-renders.
    /// Previously the virtual list created a fresh scroll handle on every
    /// render, so each wheel event re-rendered the view and snapped the list
    /// back to the top.
    #[gpui::test]
    fn session_list_scroll_persists_across_renders(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);

        // Position the mouse inside the session list area (window is 1024x768).
        let list_position = point(px(600.0), px(560.0));
        cx.simulate_mouse_move(list_position, None, Modifiers::default());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        scroll(list_position, point(px(0.0), px(-300.0)), cx);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let offset = view.read_with(cx, |view, _| {
            view.session_scroll.0.borrow().base_handle.offset()
        });
        assert!(
            offset.y < px(0.0),
            "session list should be scrolled down, got offset {:?}",
            offset
        );
        let first = offset;

        // A second wheel event must accumulate instead of resetting to the top.
        scroll(list_position, point(px(0.0), px(-160.0)), cx);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let offset = view.read_with(cx, |view, _| {
            view.session_scroll.0.borrow().base_handle.offset()
        });
        assert!(
            offset.y < first.y,
            "scroll position did not accumulate: {:?} after starting from {:?}",
            offset,
            first
        );
    }

    #[gpui::test]
    fn clicking_session_row_opens_detail_sheet(cx: &mut TestAppContext) {
        let database = Database::open_in_memory().expect("in-memory database");
        let collector = Collector::new(database);
        cx.update(gpui_component::init);

        let view_slot = Rc::new(RefCell::new(None));
        let (root, cx) = cx.add_window_view({
            let view_slot = view_slot.clone();
            move |window, cx| {
                let view = cx.new(|cx| {
                    LLMeterView::new(
                        collector.clone(),
                        test_limit_store(&collector, cx),
                        window,
                        cx,
                    )
                });
                view.update(cx, |view, _| {
                    view.snapshot.sessions = fake_sessions(1);
                    view.active_page = DashboardPage::Sessions;
                });
                *view_slot.borrow_mut() = Some(view.clone());
                Root::new(view, window, cx)
            }
        });
        let view = view_slot
            .borrow()
            .clone()
            .expect("test view should be created");

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let row = cx
            .debug_bounds("session-row-claude:session-0:/tmp/project-0/session.jsonl")
            .expect("first session row should be rendered");
        cx.simulate_click(row.center(), Modifiers::default());
        assert!(cx.update(|window, cx| window.has_active_sheet(cx)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("session-detail-content").is_some());
        view.read_with(cx, |view, _| {
            assert_eq!(view.snapshot.sessions.len(), 1);
        });
        let _ = root;
    }

    #[gpui::test]
    fn session_list_scroll_resets_when_filter_changes(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);

        view.update(cx, |view, _| {
            view.session_scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.0), px(-240.0)));
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        view.update(cx, |view, cx| {
            view.set_session_provider(SessionProviderFilter::Provider(Provider::Codex), cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let offset = view.read_with(cx, |view, _| {
            view.session_scroll.0.borrow().base_handle.offset()
        });
        assert_eq!(
            offset,
            point(px(0.0), px(0.0)),
            "filter change should scroll back to the top"
        );
    }

    #[gpui::test]
    fn session_providers_only_includes_providers_with_sessions(cx: &mut TestAppContext) {
        let database = Database::open_in_memory().expect("in-memory database");
        let collector = Collector::new(database);
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            LLMeterView::new(
                collector.clone(),
                test_limit_store(&collector, cx),
                window,
                cx,
            )
        });

        view.update(cx, |view, _| {
            assert!(view.session_providers().is_empty());
            view.apply_sessions(Ok(fake_sessions(3)), None); // all Claude
            assert_eq!(view.session_providers(), &[Provider::Claude]);
        });
    }

    #[gpui::test]
    fn theme_preference_applies_and_persists(cx: &mut TestAppContext) {
        let database = Database::open_in_memory().expect("in-memory database");
        let collector = Collector::new(database.clone());
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            LLMeterView::new(
                collector.clone(),
                test_limit_store(&collector, cx),
                window,
                cx,
            )
        });

        // Default preference is System; the test platform reports a light appearance.
        cx.update(|_, cx| assert!(!cx.theme().is_dark()));

        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_theme_preference(super::ThemePreference::Dark, window, cx);
            });
        });
        cx.update(|_, cx| {
            assert!(cx.theme().is_dark());
            assert_eq!(cx.theme().theme_name().as_ref(), "LLMeter Dark");
            assert_eq!(cx.theme().background, gpui::Hsla::from(gpui::rgb(0x13141a)));
        });
        assert_eq!(
            database.get_setting("theme").unwrap().as_deref(),
            Some("dark")
        );

        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_theme_preference(super::ThemePreference::Light, window, cx);
            });
        });
        cx.update(|_, cx| {
            assert!(!cx.theme().is_dark());
            assert_eq!(cx.theme().theme_name().as_ref(), "LLMeter Light");
            assert_eq!(cx.theme().background, gpui::Hsla::from(gpui::rgb(0xf6f7fa)));
        });
        assert_eq!(
            database.get_setting("theme").unwrap().as_deref(),
            Some("light")
        );

        // A new view over the same database restores the stored preference.
        let collector = Collector::new(database.clone());
        let (restored, _cx) = cx.add_window_view(|window, cx| {
            LLMeterView::new(
                collector.clone(),
                test_limit_store(&collector, cx),
                window,
                cx,
            )
        });
        restored.read_with(cx, |view, _| {
            assert_eq!(view.theme_pref, super::ThemePreference::Light);
        });
    }

    #[gpui::test]
    fn currency_preference_converts_and_persists(cx: &mut TestAppContext) {
        let database = Database::open_in_memory().expect("in-memory database");
        let collector = Collector::new(database.clone());
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            LLMeterView::new(
                collector.clone(),
                test_limit_store(&collector, cx),
                window,
                cx,
            )
        });

        view.update(cx, |view, _| {
            view.fx_rates = llmeter_collector::fx::ExchangeRates::default();
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.currency, DisplayCurrency::Usd);
            assert_eq!(view.format_cost(Some(1.0)), "$ 1.00");
            assert_eq!(view.format_amount(1.0), "$ 1.00");
        });

        view.update(cx, |view, cx| {
            view.set_currency(DisplayCurrency::Cny, cx);
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.currency, DisplayCurrency::Cny);
            assert_eq!(view.format_amount(1.0), "¥ 7.20");
        });
        assert_eq!(
            database.get_setting(CURRENCY_SETTING).unwrap().as_deref(),
            Some("CNY")
        );

        let collector = Collector::new(database.clone());
        let (restored, cx) = cx.add_window_view(|window, cx| {
            LLMeterView::new(
                collector.clone(),
                test_limit_store(&collector, cx),
                window,
                cx,
            )
        });
        restored.update(cx, |view, _| {
            view.fx_rates = llmeter_collector::fx::ExchangeRates::default();
        });
        restored.read_with(cx, |view, _| {
            assert_eq!(view.currency, DisplayCurrency::Cny);
            assert_eq!(view.format_amount(1.0), "¥ 7.20");
        });
    }

    #[test]
    fn locale_preference_from_setting_parses_values() {
        assert_eq!(
            LocalePreference::from_setting(Some("zh".into())),
            LocalePreference::Zh
        );
        assert_eq!(
            LocalePreference::from_setting(Some("en".into())),
            LocalePreference::En
        );
        assert_eq!(
            LocalePreference::from_setting(Some("system".into())),
            LocalePreference::System
        );
        assert_eq!(
            LocalePreference::from_setting(None),
            LocalePreference::System
        );
    }

    #[test]
    fn theme_preference_from_setting_parses_values() {
        assert_eq!(
            super::ThemePreference::from_setting(Some("dark".into())),
            super::ThemePreference::Dark
        );
        assert_eq!(
            super::ThemePreference::from_setting(Some("light".into())),
            super::ThemePreference::Light
        );
        assert_eq!(
            super::ThemePreference::from_setting(Some("system".into())),
            super::ThemePreference::System
        );
        assert_eq!(
            super::ThemePreference::from_setting(None),
            super::ThemePreference::System
        );
    }

    #[test]
    fn overview_period_defaults_to_day() {
        assert_eq!(OverviewPeriod::default(), OverviewPeriod::Day);
    }

    #[test]
    fn overview_period_bounds_follow_local_calendar_periods() {
        let now = Local
            .with_ymd_and_hms(2026, 8, 20, 12, 30, 0)
            .single()
            .expect("valid local date");
        let custom = (
            NaiveDate::from_ymd_opt(2026, 7, 2).expect("valid start"),
            NaiveDate::from_ymd_opt(2026, 7, 5).expect("valid end"),
        );

        let (day_start, _) = OverviewPeriod::Day.bounds(now, custom);
        let (week_start, _) = OverviewPeriod::Week.bounds(now, custom);
        let (month_start, _) = OverviewPeriod::Month.bounds(now, custom);
        let (custom_start, custom_end) = OverviewPeriod::Custom.bounds(now, custom);

        assert_eq!(
            day_start.with_timezone(&Local).date_naive(),
            now.date_naive()
        );
        assert_eq!(
            week_start.with_timezone(&Local).date_naive(),
            NaiveDate::from_ymd_opt(2026, 8, 17).expect("valid week start")
        );
        assert_eq!(
            month_start.with_timezone(&Local).date_naive(),
            NaiveDate::from_ymd_opt(2026, 8, 1).expect("valid month start")
        );
        assert_eq!(custom_start.with_timezone(&Local).date_naive(), custom.0);
        assert_eq!(
            custom_end.with_timezone(&Local).date_naive(),
            NaiveDate::from_ymd_opt(2026, 7, 6).expect("exclusive day after custom end")
        );
    }

    fn indexed_usage() -> UsageEvent {
        UsageEvent {
            id: "indexed-usage".into(),
            provider: Provider::Codex,
            model: Some("gpt-5".into()),
            session_id: Some("session-1".into()),
            project_path: None,
            project_name: None,
            timestamp: Utc::now(),
            input_tokens: 42,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: 42,
            reported_cost_usd: None,
            estimated_cost_usd: None,
            source_file: None,
            source_event_id: None,
            snapshot_scope: None,
        }
    }

    #[gpui::test]
    fn overview_first_frame_shows_already_indexed_usage(cx: &mut TestAppContext) {
        let database = Database::open_in_memory().unwrap();
        database.insert_usage_events(&[indexed_usage()]).unwrap();
        let collector = Collector::new(database);
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            LLMeterView::new(
                collector.clone(),
                test_limit_store(&collector, cx),
                window,
                cx,
            )
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.snapshot.overview_range.overview.total_tokens, 42);
            assert_eq!(view.snapshot.session_count, 1);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("overview-summary").is_some());
        assert!(cx.debug_bounds("overview-retry-control").is_none());
    }

    #[gpui::test]
    fn overview_initial_error_does_not_render_zero_usage_and_retry_can_show_real_zeros(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, _| {
            view.active_page = DashboardPage::Overview;
            view.snapshot = UiSnapshot::empty(view.snapshot.database_path.clone());
            view.has_session_count = false;
        });
        view.update(cx, |view, cx| {
            assert!(view.apply_snapshot(SnapshotUpdate {
                snapshot: None,
                load_error: Some("snapshot query failed: locked".into()),
                sync: None,
                refresh_session_count: true,
                period: OverviewPeriod::Day,
                custom_range: view.overview_custom_range,
                generation: 0,
                overview_generation: 0,
            }));
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        assert!(cx.debug_bounds("overview-summary").is_none());
        let retry = cx
            .debug_bounds("overview-retry-control")
            .expect("retry button");
        cx.simulate_click(retry.center(), Modifiers::default());
        assert!(
            view.read_with(cx, |view, _| view.snapshot.today_start.is_some()
                && view.snapshot.today.total_tokens == 0)
        );
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        assert!(cx.debug_bounds("overview-summary").is_some());
    }

    #[gpui::test]
    fn overview_period_can_switch_from_default_day(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, cx| {
            assert_eq!(view.overview_period, OverviewPeriod::Day);
            view.set_overview_period(OverviewPeriod::Week, cx);
            assert_eq!(view.overview_period, OverviewPeriod::Week);
        });
    }

    #[gpui::test]
    fn overview_period_change_does_not_drop_in_flight_snapshot(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, cx| {
            view.snapshot.today.total_tokens = 1;
            view.snapshot.overview_range.overview.total_tokens = 10;
            view.snapshot_generation = 1;
            view.applied_snapshot_generation = 1;

            view.set_overview_period(OverviewPeriod::Week, cx);
            view.snapshot.overview_range.overview.total_tokens = 65;

            let mut inflight = view.snapshot.clone();
            inflight.today.total_tokens = 99;
            inflight.overview_range.overview.total_tokens = 48;
            assert!(
                view.apply_snapshot(SnapshotUpdate {
                    snapshot: Some(inflight),
                    load_error: None,
                    sync: None,
                    refresh_session_count: false,
                    period: OverviewPeriod::Day,
                    custom_range: view.overview_custom_range,
                    overview_generation: view.overview_generation,
                    generation: 1,
                }),
                "an in-flight full snapshot must still apply after a period change"
            );
            assert_eq!(view.overview_period, OverviewPeriod::Week);
            assert_eq!(view.snapshot.overview_range.overview.total_tokens, 65);
            assert_eq!(view.snapshot.today.total_tokens, 99);
        });
    }

    #[gpui::test]
    fn older_same_period_snapshot_does_not_replace_newer_overview(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, cx| {
            view.set_overview_period(OverviewPeriod::Week, cx);
            view.snapshot.overview_range.overview.total_tokens = 65;
            view.snapshot.today.total_tokens = 1;

            let mut stale = view.snapshot.clone();
            stale.today.total_tokens = 99;
            stale.overview_range.overview.total_tokens = 48;
            assert!(view.apply_snapshot(SnapshotUpdate {
                snapshot: Some(stale),
                load_error: None,
                sync: None,
                refresh_session_count: false,
                period: OverviewPeriod::Week,
                custom_range: view.overview_custom_range,
                overview_generation: view.applied_overview_generation.saturating_sub(1),
                generation: view.snapshot_generation,
            }));
            assert_eq!(view.snapshot.today.total_tokens, 99);
            assert_eq!(view.snapshot.overview_range.overview.total_tokens, 65);
        });
    }

    #[gpui::test]
    fn stale_snapshot_does_not_clobber_overview_period(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, cx| {
            view.navigate(DashboardPage::Overview, cx);
            view.set_overview_period(OverviewPeriod::Week, cx);
            view.snapshot.overview_range.overview.total_tokens = 65_137_351;
            view.snapshot.today.total_tokens = 1;

            let mut stale = view.snapshot.clone();
            stale.overview_range.overview.total_tokens = 48_410_000;
            stale.today.total_tokens = 99;
            assert!(
                view.apply_snapshot(SnapshotUpdate {
                    snapshot: Some(stale),
                    load_error: None,
                    sync: None,
                    refresh_session_count: false,
                    period: OverviewPeriod::Day,
                    custom_range: view.overview_custom_range,
                    overview_generation: view.overview_generation,
                    generation: view.snapshot_generation,
                }),
                "current generation should still apply non-range fields"
            );
            assert_eq!(view.overview_period, OverviewPeriod::Week);
            assert_eq!(
                view.snapshot.overview_range.overview.total_tokens,
                65_137_351
            );
            assert_eq!(view.snapshot.today.total_tokens, 99);

            let completed = view.snapshot_generation;
            view.snapshot_generation = view.snapshot_generation.wrapping_add(1);
            let mut completed_snapshot = view.snapshot.clone();
            completed_snapshot.today.total_tokens = 123;
            assert!(
                view.apply_snapshot(SnapshotUpdate {
                    snapshot: Some(completed_snapshot),
                    load_error: None,
                    sync: None,
                    refresh_session_count: false,
                    period: OverviewPeriod::Week,
                    custom_range: view.overview_custom_range,
                    overview_generation: view.overview_generation,
                    generation: completed,
                }),
                "a finished load must apply even if a newer reload already started"
            );
            assert_eq!(view.snapshot.today.total_tokens, 123);
            assert_eq!(
                view.snapshot.overview_range.overview.total_tokens,
                65_137_351
            );

            let mut older = view.snapshot.clone();
            older.overview_range.overview.total_tokens = 1;
            older.today.total_tokens = 2;
            assert!(
                !view.apply_snapshot(SnapshotUpdate {
                    snapshot: Some(older),
                    load_error: None,
                    sync: None,
                    refresh_session_count: false,
                    period: OverviewPeriod::Week,
                    custom_range: view.overview_custom_range,
                    overview_generation: view.overview_generation,
                    generation: completed.wrapping_sub(1),
                }),
                "older snapshot generation must be ignored"
            );
            assert_eq!(
                view.snapshot.overview_range.overview.total_tokens,
                65_137_351
            );
            assert_eq!(view.snapshot.today.total_tokens, 123);

            let synced_at = Utc::now();
            assert!(view.apply_snapshot(SnapshotUpdate {
                snapshot: None,
                load_error: Some("snapshot query failed: locked".into()),
                sync: Some((synced_at, vec!["collector warning".into()])),
                refresh_session_count: false,
                period: OverviewPeriod::Week,
                custom_range: view.overview_custom_range,
                overview_generation: view.overview_generation,
                generation: view.snapshot_generation,
            }));
            assert_eq!(view.snapshot.last_sync, Some(synced_at));
            assert!(
                view.snapshot
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("snapshot query failed"))
            );
            assert!(
                view.snapshot
                    .warnings
                    .iter()
                    .any(|warning| warning == "collector warning")
            );
            assert_eq!(
                view.snapshot.overview_range.overview.total_tokens,
                65_137_351
            );

            let mut current = view.snapshot.clone();
            current.overview_range.overview.total_tokens = 70_000_000;
            assert!(view.apply_snapshot(SnapshotUpdate {
                snapshot: Some(current),
                load_error: None,
                sync: None,
                refresh_session_count: false,
                period: OverviewPeriod::Week,
                custom_range: view.overview_custom_range,
                overview_generation: view.overview_generation,
                generation: view.snapshot_generation,
            }));
            assert_eq!(
                view.snapshot.overview_range.overview.total_tokens,
                70_000_000
            );
            assert_eq!(view.snapshot.last_sync, Some(synced_at));
            assert!(
                view.snapshot
                    .warnings
                    .iter()
                    .any(|warning| warning == "collector warning")
            );
            assert!(
                !view
                    .snapshot
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("snapshot query failed"))
            );
        });
    }

    #[gpui::test]
    fn overview_custom_period_renders_date_range_picker(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(1180.0), px(760.0)));
        view.update(cx, |view, cx| {
            view.active_page = DashboardPage::Overview;
            view.set_overview_period(OverviewPeriod::Custom, cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let switcher = cx
            .debug_bounds("overview-period-switcher")
            .expect("period switcher");
        let picker = cx
            .debug_bounds("overview-date-picker")
            .expect("date picker");
        assert_eq!(
            switcher.size.height, picker.size.height,
            "switcher {switcher:?} and picker {picker:?} should align in height"
        );
        assert_eq!(
            switcher.origin.y, picker.origin.y,
            "switcher {switcher:?} and picker {picker:?} should align vertically"
        );
    }

    #[gpui::test]
    fn overview_provider_selection_renders_model_and_cache_details(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, cx| {
            view.active_page = DashboardPage::Overview;
            view.snapshot.overview_range.providers = vec![ProviderUsage {
                provider: Provider::Codex,
                total_tokens: 500,
                input_tokens: 400,
                output_tokens: 100,
                cached_input_tokens: 300,
                cache_creation_input_tokens: 0,
                estimated_cost_usd: Some(0.5),
                last_activity: None,
            }];
            view.snapshot.overview_range.models = vec![ModelUsage {
                provider: Provider::Codex,
                model: "gpt-5.6-sol".into(),
                total_tokens: 500,
                estimated_cost_usd: Some(0.5),
            }];
            assert_eq!(view.overview_provider, OverviewProviderFilter::None);
            view.set_overview_provider(OverviewProviderFilter::Provider(Provider::Codex), cx);
            view.set_overview_provider(OverviewProviderFilter::Provider(Provider::Codex), cx);
            assert_eq!(view.overview_provider, OverviewProviderFilter::None);
            view.set_overview_provider(OverviewProviderFilter::All, cx);
            view.set_overview_provider(OverviewProviderFilter::Provider(Provider::Codex), cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.overview_provider,
                OverviewProviderFilter::Provider(Provider::Codex)
            );
        });
    }

    #[gpui::test]
    fn background_snapshot_redraws_only_visible_data(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, _| {
            let apply = |view: &mut LLMeterView, snapshot, sync| {
                view.apply_snapshot(SnapshotUpdate {
                    snapshot: Some(snapshot),
                    load_error: None,
                    sync,
                    refresh_session_count: true,
                    period: view.overview_period,
                    custom_range: view.overview_custom_range,
                    generation: view.snapshot_generation,
                    overview_generation: view.overview_generation,
                })
            };
            for page in [
                DashboardPage::Settings,
                DashboardPage::Limits,
                DashboardPage::Sessions,
            ] {
                view.active_page = page;
                let mut next = view.snapshot.clone();
                next.sessions.clear();
                let total = next.seven_days.total_tokens + 1;
                next.seven_days.total_tokens = total;
                assert!(
                    !apply(view, next.clone(), None),
                    "unrelated redraw on {page:?}"
                );
                assert_eq!(view.snapshot.seven_days.total_tokens, total);
                assert_eq!(view.snapshot.sessions.len(), 60);
                next.today.total_tokens += 1;
                assert!(apply(view, next, None), "sidebar must update on {page:?}");
            }
            view.active_page = DashboardPage::Settings;
            let mut next = view.snapshot.clone();
            next.sessions.clear();
            let now = Utc::now();
            assert!(!apply(view, next.clone(), Some((now, vec![]))));
            assert!(apply(
                view,
                next.clone(),
                Some((now, vec!["warning".into()]))
            ));
            view.settings_section = super::SettingsSection::Data;
            assert!(apply(
                view,
                next,
                Some((now + Duration::seconds(1), vec!["warning".into()]))
            ));
        });
    }

    #[gpui::test]
    fn settings_page_renders_both_sections(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);

        // Navigate to Settings (Appearance section by default) and draw.
        view.update(cx, |view, cx| {
            view.navigate(crate::views::dashboard::DashboardPage::Settings, cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        // Switch to the General and Data & Sync sections and draw again.
        for section in [
            crate::views::settings::SettingsSection::General,
            crate::views::settings::SettingsSection::Data,
        ] {
            view.update(cx, |view, cx| view.set_settings_section(section, cx));
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }
    }

    #[gpui::test]
    fn general_switches_persist_and_reach_the_limit_store(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        let database = view.read_with(cx, |view, _| view.collector.engine().database().clone());

        // Both switches default to on.
        view.update(cx, |view, cx| {
            assert!(view.menu_bar_enabled);
            assert!(view.limit_alerts_enabled(cx));
            view.set_menu_bar_enabled(false, cx);
            view.set_limit_alerts_enabled(false, cx);
            assert!(!view.menu_bar_enabled);
            assert!(!view.limit_alerts_enabled(cx));
        });
        assert_eq!(
            database
                .get_setting(crate::shell::MENU_BAR_SETTING)
                .unwrap()
                .as_deref(),
            Some("false")
        );
        assert_eq!(
            database
                .get_setting(crate::limit_store::LIMIT_ALERTS_SETTING)
                .unwrap()
                .as_deref(),
            Some("false")
        );

        view.update(cx, |view, cx| {
            view.set_limit_alerts_enabled(true, cx);
            assert!(view.limit_alerts_enabled(cx));
            view.set_menu_bar_enabled(true, cx);
            assert!(view.menu_bar_enabled);
        });
        assert_eq!(
            database
                .get_setting(crate::shell::MENU_BAR_SETTING)
                .unwrap()
                .as_deref(),
            Some("true")
        );
        assert_eq!(
            database
                .get_setting(crate::limit_store::LIMIT_ALERTS_SETTING)
                .unwrap()
                .as_deref(),
            Some("true")
        );
    }

    #[gpui::test]
    fn limits_page_renders_live_cached_and_disconnected_states(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, cx| {
            let now = Utc::now();
            view.limits.providers = vec![
                ProviderLimits {
                    provider: Provider::Claude,
                    configured: true,
                    plan: Some("Max".into()),
                    windows: vec![LimitWindow {
                        reset_at: Some(now + Duration::hours(2)),
                        ..LimitWindow::new("five_hour", 78.0)
                    }],
                    reset_cards: vec![ResetCredit {
                        granted_at: Some(now - Duration::days(2)),
                        expires_at: now + Duration::days(19),
                        title: "Full reset (Weekly + 5 hr)".into(),
                    }],
                    captured_at: now,
                    source: LimitSource::ProviderApi,
                    stale: false,
                    authorization_required: false,
                    error: None,
                    last_error: None,
                },
                ProviderLimits {
                    provider: Provider::Codex,
                    configured: true,
                    plan: Some("Plus".into()),
                    windows: vec![LimitWindow::new("seven_day", 25.0)],
                    reset_cards: Vec::new(),
                    captured_at: now - Duration::minutes(5),
                    source: LimitSource::DiskCache,
                    stale: true,
                    authorization_required: false,
                    error: None,
                    last_error: Some("offline".into()),
                },
                ProviderLimits::not_configured(Provider::Grok, now),
                ProviderLimits {
                    authorization_required: true,
                    ..ProviderLimits::failed(Provider::ZCode, now, "Authorization required")
                },
            ];
            view.active_page = DashboardPage::Limits;
            cx.notify();
        });

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        assert!(cx.debug_bounds("limit-updated-claude").is_some());
        assert!(cx.debug_bounds("limit-updated-codex").is_some());
        assert!(cx.debug_bounds("limit-card-zcode").is_some());
        assert!(cx.debug_bounds("connect-zcode").is_some());
        assert!(cx.debug_bounds("limit-updated-zcode").is_none());
    }

    #[gpui::test]
    fn limits_header_and_refresh_stay_fixed_while_cards_scroll(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(980.0), px(640.0)));
        view.update(cx, |view, cx| {
            view.active_page = DashboardPage::Limits;
            view.limits.providers = crate::views::limits::LIMIT_PROVIDERS
                .into_iter()
                .map(|provider| {
                    let mut limits = ProviderLimits::not_configured(provider, Utc::now());
                    limits.configured = true;
                    limits.windows.push(LimitWindow::new("five_hour", 40.0));
                    limits
                })
                .collect();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let header = cx.debug_bounds("workspace-header").unwrap();
        let refresh = cx.debug_bounds("refresh-limits").unwrap();
        let viewport = cx.debug_bounds("main-scroll").unwrap();
        let first = cx.debug_bounds("limit-card-claude").unwrap();
        scroll(viewport.center(), point(px(0.0), px(-2_000.0)), cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(cx.debug_bounds("limit-card-claude").unwrap().top() < first.top());
        assert_eq!(cx.debug_bounds("workspace-header").unwrap(), header);
        assert_eq!(cx.debug_bounds("refresh-limits").unwrap(), refresh);
        assert_eq!(viewport.top(), header.bottom());
    }

    fn setup_scrollable_overview(
        cx: &mut TestAppContext,
    ) -> (Entity<LLMeterView>, &mut gpui::VisualTestContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(980.0), px(640.0)));
        view.update(cx, |view, cx| {
            view.active_page = DashboardPage::Overview;
            view.snapshot.sessions = fake_sessions(274);
            view.snapshot.overview_range.daily = (0..30)
                .map(|index| llmeter_storage::DailyUsage {
                    day: format!("2026-08-{:02}", index + 1),
                    total_tokens: 1_000 * (index + 1),
                    estimated_cost_usd: Some(0.1),
                })
                .collect();
            cx.notify();
        });
        // Settle initial layout and provider-column measurement first.
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }
        (view, cx)
    }

    #[gpui::test]
    fn scrolling_keeps_header_corners_at_the_top_of_the_workspace(cx: &mut TestAppContext) {
        let (_, cx) = setup_scrollable_overview(cx);
        let viewport = cx.debug_bounds("main-scroll").unwrap();
        let header = cx.debug_bounds("workspace-header").unwrap();
        let initial = cx.debug_bounds("overview-summary").unwrap().top();
        scroll(viewport.center(), point(px(0.0), px(-120.0)), cx);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let bounds = header.scale(window.scale_factor());
            // GPUI splits rounded fills into strips. Inspect the strip painting
            // the top edge, not the unrounded interior of the same fill.
            let fill = window
                .painted_quads()
                .into_iter()
                .find(|quad| {
                    quad.bounds.size.width == bounds.size.width
                        && quad.content_mask.bounds.contains(&bounds.origin)
                })
                .expect("header background");
            assert_eq!(fill.bounds.origin, bounds.origin);
            assert!(fill.corner_radii.top_left.as_f32() > 0.0);
            assert_eq!(fill.corner_radii.top_right, fill.corner_radii.top_left);
        });
        assert_eq!(cx.debug_bounds("workspace-header").unwrap(), header);
        assert!(cx.debug_bounds("overview-summary").unwrap().top() < initial);
    }

    #[gpui::test]
    fn overview_scroll_offset_survives_snapshot_refresh(cx: &mut TestAppContext) {
        let (view, cx) = setup_scrollable_overview(cx);
        let initial = cx.debug_bounds("overview-summary").unwrap().origin.y;
        let position = point(px(500.0), px(450.0));
        scroll(position, point(px(0.0), px(-40.0)), cx);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let scrolled = cx.debug_bounds("overview-summary").unwrap().origin.y;
        assert!(scrolled < initial, "the overview must actually scroll");

        view.update(cx, |view, cx| {
            view.snapshot.overview_range.overview.total_tokens += 1_000;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        assert_eq!(
            cx.debug_bounds("overview-summary").unwrap().origin.y,
            scrolled
        );

        scroll(position, point(px(0.0), px(16.0)), cx);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        assert!(cx.debug_bounds("overview-summary").unwrap().origin.y > scrolled);
    }

    // Wall-clock assertions are opt-in: run on an idle machine, not alongside
    // the parallel suite. This measures CPU event dispatch + layout/paint,
    // not native GPU presentation or trackpad frame pacing.
    #[gpui::test]
    #[ignore = "manual scroll performance guard; see README"]
    fn overview_scroll_frame_budget(cx: &mut TestAppContext) {
        let (_, cx) = setup_scrollable_overview(cx);
        let started = std::time::Instant::now();
        for frame in 0..60 {
            let delta = if frame < 30 { -8.0 } else { 8.0 };
            scroll(point(px(500.0), px(450.0)), point(px(0.0), px(delta)), cx);
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }
        let elapsed = started.elapsed();
        eprintln!("60 overview scroll steps (event dispatch + draw): {elapsed:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "60 scroll inputs exceeded the 1-second CPU frame budget"
        );
    }

    #[gpui::test]
    fn overview_single_day_trend_fills_the_chart_in_both_themes(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(980.0), px(640.0)));
        for preference in [super::ThemePreference::Light, super::ThemePreference::Dark] {
            for tokens in [0, 61_254_399] {
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| {
                        view.active_page = DashboardPage::Overview;
                        view.set_theme_preference(preference, window, cx);
                        view.snapshot.overview_range.daily = vec![llmeter_storage::DailyUsage {
                            day: "2026-09-05".into(),
                            total_tokens: tokens,
                            estimated_cost_usd: None,
                        }];
                        cx.notify();
                    });
                    window.draw(cx).clear(cx);
                });
                let chart = cx.debug_bounds("trend-chart").expect("trend chart");
                let bar = cx.debug_bounds("trend-bar-0").expect("single day bar");
                assert!(bar.size.width > px(0.0) && bar.size.width <= px(28.0));
                if tokens > 0 {
                    // A lone day is the peak, so its bar spans the whole plot.
                    assert!(
                        bar.size.height >= chart.size.height - px(2.0)
                            && bar.size.height <= chart.size.height,
                        "bar {bar:?} chart {chart:?}"
                    );
                } else {
                    assert!(bar.size.height >= px(2.0) && bar.size.height <= px(4.0));
                }
                let summary = cx.debug_bounds("overview-summary").expect("summary panel");
                assert!(
                    summary.size.width >= px(300.0),
                    "main column must remain readable: {summary:?}"
                );
                assert!(summary.right() <= px(980.0));
            }
        }
    }

    #[gpui::test]
    fn limit_cards_without_windows_stay_hidden(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(980.0), px(760.0)));
        for preference in [super::ThemePreference::Light, super::ThemePreference::Dark] {
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.active_page = DashboardPage::Limits;
                    view.limits.providers = vec![
                        ProviderLimits::not_configured(Provider::Claude, Utc::now()),
                        ProviderLimits::failed(
                            Provider::Grok,
                            Utc::now(),
                            "Grok login expired. Run `grok login` to sign in again.",
                        ),
                    ];
                    view.set_theme_preference(preference, window, cx);
                    cx.notify();
                });
                window.draw(cx).clear(cx);
            });
            assert!(
                cx.debug_bounds("limit-card-claude").is_none(),
                "card without local credentials must stay hidden"
            );
            assert!(
                cx.debug_bounds("limit-card-grok").is_none(),
                "unavailable card without windows must stay hidden"
            );
            // Codex has no entry at all: the check has not run this session,
            // so no pending card flashes before the refresh settles.
            assert!(cx.debug_bounds("limit-card-codex").is_none());
            assert!(
                cx.debug_bounds("limit-cards-empty").is_some(),
                "a settled snapshot with no usable cards should show the hint"
            );

            // A card with real windows renders as soon as data exists.
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    let mut codex = ProviderLimits::not_configured(Provider::Codex, Utc::now());
                    codex.configured = true;
                    codex.windows = vec![llmeter_core::LimitWindow::new("seven_day", 40.0)];
                    view.limits.providers = vec![codex];
                    cx.notify();
                });
                window.draw(cx).clear(cx);
            });
            let card = cx.debug_bounds("limit-card-codex").expect("windowed card");
            assert!(card.size.height > px(0.0));
            assert!(cx.debug_bounds("limit-cards-empty").is_none());
        }
    }

    #[gpui::test]
    fn overview_renders_trend_with_data(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        view.update(cx, |view, _| {
            view.snapshot.overview_range.daily = (0..30)
                .map(|index| llmeter_storage::DailyUsage {
                    day: format!("2026-01-{:02}", index + 1),
                    total_tokens: (index as u64 + 1) * 1_000,
                    estimated_cost_usd: Some(0.1 * (index as f64 + 1.0)),
                })
                .collect();
            view.active_page = crate::views::dashboard::DashboardPage::Overview;
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
    }

    #[gpui::test]
    fn overview_model_ranking_renders_all_models_and_scrolls(cx: &mut TestAppContext) {
        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(1100.0), px(760.0)));
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.active_page = DashboardPage::Overview;
                let mut models: Vec<ModelUsage> = (0..12)
                    .map(|index| ModelUsage {
                        provider: Provider::Pi,
                        model: format!("model-{index:02}"),
                        total_tokens: (12 - index as u64) * 10_000,
                        estimated_cost_usd: Some(1.0),
                    })
                    .collect();
                // Duplicate model name across another provider must merge rather than repeat.
                models.push(ModelUsage {
                    provider: Provider::Codex,
                    model: "model-01".into(),
                    total_tokens: 50_000,
                    estimated_cost_usd: Some(2.0),
                });
                // Zero-token placeholder entries must be omitted.
                models.push(ModelUsage {
                    provider: Provider::OpenCode,
                    model: "unused-model".into(),
                    total_tokens: 0,
                    estimated_cost_usd: None,
                });
                view.snapshot.overview_range.models = models;
                view.snapshot.overview_range.daily = vec![llmeter_storage::DailyUsage {
                    day: "2026-11-30".into(),
                    total_tokens: 1_000_000,
                    estimated_cost_usd: Some(10.0),
                }];
                cx.notify();
            });
            window.draw(cx).clear(cx);
        });

        for selector in [
            "overview-model-row-0",
            "overview-model-row-1",
            "overview-model-row-2",
            "overview-model-row-3",
            "overview-model-row-4",
            "overview-model-row-5",
            "overview-model-row-6",
            "overview-model-row-7",
            "overview-model-row-8",
            "overview-model-row-9",
            "overview-model-row-10",
            "overview-model-row-11",
        ] {
            assert!(
                cx.debug_bounds(selector).is_some(),
                "expected {selector} to be rendered"
            );
        }
        assert!(cx.debug_bounds("overview-model-row-12").is_none());

        let trend_chart = cx.debug_bounds("trend-chart").expect("trend chart");
        assert!(
            trend_chart.size.height < px(320.0),
            "long model list must not stretch trend chart: {trend_chart:?}"
        );

        let scroll_bounds = cx
            .debug_bounds("overview-model-ranking-scroll")
            .expect("model ranking scroll container");
        let summary_before = cx
            .debug_bounds("overview-summary")
            .expect("overview summary")
            .origin
            .y;
        let row0_before = cx
            .debug_bounds("overview-model-row-0")
            .expect("first model row")
            .origin
            .y;

        scroll(scroll_bounds.center(), point(px(0.0), px(-120.0)), cx);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let row0_after = cx
            .debug_bounds("overview-model-row-0")
            .expect("first model row after scroll")
            .origin
            .y;
        let summary_after = cx
            .debug_bounds("overview-summary")
            .expect("overview summary after scroll")
            .origin
            .y;
        assert!(
            row0_after < row0_before,
            "model ranking list should scroll internally: before={row0_before:?}, after={row0_after:?}"
        );
        assert_eq!(
            summary_after, summary_before,
            "scrolling overflowing model list must not also scroll the outer page"
        );
    }

    #[gpui::test]
    fn overview_day_trend_renders_48_half_hour_bars(cx: &mut TestAppContext) {
        let day = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let next = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert!(OverviewPeriod::Day.uses_half_hour_trend((day, next)));
        assert!(OverviewPeriod::Custom.uses_half_hour_trend((day, day)));
        assert!(!OverviewPeriod::Custom.uses_half_hour_trend((day, next)));
        assert!(!OverviewPeriod::Week.uses_half_hour_trend((day, day)));
        assert!(!OverviewPeriod::Month.uses_half_hour_trend((day, day)));
        assert!(!OverviewPeriod::AllTime.uses_half_hour_trend((day, day)));

        let (view, cx) = setup_sessions_page(cx);
        cx.simulate_resize(gpui::size(px(1100.0), px(760.0)));
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.active_page = DashboardPage::Overview;
                view.snapshot.overview_range.half_hourly = vec![
                    llmeter_storage::HalfHourUsage {
                        slot: 18,
                        total_tokens: 500_000,
                        estimated_cost_usd: Some(0.5),
                    },
                    llmeter_storage::HalfHourUsage {
                        slot: 30,
                        total_tokens: 1_000_000,
                        estimated_cost_usd: Some(1.0),
                    },
                ];
                cx.notify();
            });
            window.draw(cx).clear(cx);
        });

        let chart = cx.debug_bounds("trend-chart").expect("trend chart");
        let bar0 = cx.debug_bounds("trend-bar-0").expect("first slot");
        let bar18 = cx.debug_bounds("trend-bar-18").expect("half peak slot");
        let bar30 = cx.debug_bounds("trend-bar-30").expect("peak slot");
        let bar47 = cx.debug_bounds("trend-bar-47").expect("last slot");
        assert!(cx.debug_bounds("trend-bar-48").is_none());
        assert!(bar0.size.height <= px(4.0));
        assert!(bar47.size.height <= px(4.0));
        assert!(
            bar30.size.height >= chart.size.height - px(2.0)
                && bar30.size.height <= chart.size.height,
            "peak half-hour bar should span chart height: bar={bar30:?}, chart={chart:?}"
        );
        assert!(
            bar18.size.height > bar0.size.height && bar18.size.height < bar30.size.height,
            "half-peak bar should scale between empty and peak: {bar18:?}"
        );
    }
}
