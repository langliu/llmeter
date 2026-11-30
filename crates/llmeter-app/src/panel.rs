//! The menu bar panel: a compact dashboard shown in a popup window under the
//! status item — today's headline, usage totals, provider limits, the
//! activity heatmap and a token trend, plus the actions the item used to
//! offer in its dropdown.

use std::collections::HashMap;
use std::rc::Rc;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Utc};
use gpui::{
    App, AppContext, Bounds, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Pixels, Point, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, TextAlign, TextRun, Window, canvas, div, point, px, relative, size,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use llmeter_core::{LimitWindow, LimitsSnapshot, Provider, ProviderLimits};
use llmeter_storage::{
    DailyModelUsage, DailyUsage, DashboardQuery, HalfHourUsage, Overview, SessionLoad,
};
use rust_i18n::t;

use crate::currency::{DisplayCurrency, format_amount};
use crate::limit_store::LimitStore;
use crate::menu_bar::{compact_tokens, compact_window_label};
use crate::state::local_midnight;
use crate::views::dashboard::{
    HEATMAP_CELL, HEATMAP_GAP, HeatmapCell, HeatmapView, build_heatmap_cells, heatmap_level_color,
};
use crate::views::limits::{LIMIT_PROVIDERS, relative_duration};
use crate::views::palette::Palette;
use crate::views::provider_brand::provider_logo;

/// Conditional builder helpers for element chains.
trait WhenExt: Sized {
    fn when(self, condition: bool, then: impl FnOnce(Self) -> Self) -> Self;
    fn when_some<T>(self, value: Option<T>, then: impl FnOnce(Self, T) -> Self) -> Self;
}

impl<T> WhenExt for T {
    fn when(self, condition: bool, then: impl FnOnce(Self) -> Self) -> Self {
        if condition { then(self) } else { self }
    }

    fn when_some<U>(self, value: Option<U>, then: impl FnOnce(Self, U) -> Self) -> Self {
        match value {
            Some(value) => then(self, value),
            None => self,
        }
    }
}

/// Panel size in points; the content is laid out for this width.
pub(crate) const PANEL_WIDTH: f32 = 540.0;
pub(crate) const PANEL_HEIGHT: f32 = 800.0;
/// Outer horizontal padding of the scrollable panel body.
const PANEL_BODY_PADDING_X: f32 = 16.0;
/// Inner horizontal padding of the activity card.
const PANEL_CARD_PADDING_X: f32 = 14.0;
/// Height of the arrow pointing at the status item.
const ARROW_HEIGHT: f32 = 10.0;
const ARROW_HALF: f32 = 9.0;
const CORNER: f32 = 16.0;
/// Weeks shown in the activity heatmap inside the activity card.
/// Card inner width is 540 - 32 - 28 = 480px; 18 + 3 for the weekday column
/// plus 30 × 12 + 29 × 3 = 468px fills the card cleanly with even margins.
const PANEL_HEATMAP_WEEKS: i64 = 30;

/// Everything the panel shows, loaded in one dashboard query.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PanelData {
    pub today: Overview,
    pub seven_days: Overview,
    pub thirty_days: Overview,
    pub all_time: Overview,
    /// Thirty weeks of daily totals ending today.
    pub heatmap_daily: Vec<DailyUsage>,
    pub heatmap_models: Vec<DailyModelUsage>,
    /// All-time daily totals, ascending by day.
    pub daily: Vec<DailyUsage>,
    /// Today's local half-hour buckets (0..=47).
    pub today_half_hourly: Vec<HalfHourUsage>,
    pub loaded_at: DateTime<Utc>,
}

impl PanelData {
    pub(crate) fn load(
        repository: &llmeter_storage::UsageRepository,
    ) -> Result<Self, llmeter_storage::StorageError> {
        let today_start = local_midnight(Local::now().date_naive());
        let now = Utc::now();
        let now_end = now + Duration::seconds(1);
        let data = repository.load_dashboard(DashboardQuery {
            today_start,
            seven_start: now - Duration::days(7),
            thirty_start: now - Duration::days(30),
            heatmap_start: now - Duration::days((PANEL_HEATMAP_WEEKS + 1) * 7),
            overview_start: DateTime::<Utc>::from_timestamp(0, 0).unwrap_or(now),
            overview_end: now_end,
            now_end,
            session_load: SessionLoad::Skip,
        })?;
        let today_half_hourly = repository.get_half_hour_usage(today_start, now_end)?;
        Ok(Self {
            today: data.today,
            seven_days: data.seven_days,
            thirty_days: data.thirty_days,
            all_time: data.overview,
            heatmap_daily: data.heatmap_daily,
            heatmap_models: data.heatmap_models,
            daily: data.overview_daily,
            today_half_hourly,
            loaded_at: now,
        })
    }

    pub(crate) fn is_same_local_day(&self, today: NaiveDate) -> bool {
        self.loaded_at.with_timezone(&Local).date_naive() == today
    }

    pub(crate) fn same_content(&self, other: &Self) -> bool {
        self.today == other.today
            && self.seven_days == other.seven_days
            && self.thirty_days == other.thirty_days
            && self.all_time == other.all_time
            && self.heatmap_daily == other.heatmap_daily
            && self.heatmap_models == other.heatmap_models
            && self.daily == other.daily
            && self.today_half_hourly == other.today_half_hourly
    }

    /// The recorded day -> tokens map for all-time history.
    fn by_day(&self) -> HashMap<NaiveDate, u64> {
        self.daily
            .iter()
            .filter_map(|entry| {
                NaiveDate::parse_from_str(&entry.day, "%Y-%m-%d")
                    .ok()
                    .map(|day| (day, entry.total_tokens))
            })
            .collect()
    }
}

/// Trend periods matching the dashboard overview (`Day`, `Week`, `Month`, `Total`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TrendRange {
    /// Today broken into 48 half-hour buckets (`00:00`-`24:00`).
    #[default]
    Day,
    /// This calendar week (Monday through today), daily.
    Week,
    /// This calendar month (1st through today), daily.
    Month,
    /// All recorded history (first active day through today), daily.
    Total,
}

impl TrendRange {
    fn label(self) -> String {
        match self {
            Self::Day => t!("panel.day").to_string(),
            Self::Week => t!("panel.week").to_string(),
            Self::Month => t!("panel.month").to_string(),
            Self::Total => t!("panel.cumulative").to_string(),
        }
    }
}

/// One point of the trend chart: a label for the first/last point and a
/// token count. Gaps are filled with zero so the x axis is a real time axis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrendPoint {
    pub label: String,
    pub tokens: u64,
}

#[cfg(test)]
pub(crate) fn trend_series(
    data: &PanelData,
    range: TrendRange,
    today: NaiveDate,
) -> Vec<TrendPoint> {
    let by_day = data.by_day();
    trend_series_from_data(&data.today_half_hourly, &by_day, range, today)
}

fn trend_series_from_data(
    today_half_hourly: &[HalfHourUsage],
    by_day: &HashMap<NaiveDate, u64>,
    range: TrendRange,
    today: NaiveDate,
) -> Vec<TrendPoint> {
    match range {
        TrendRange::Day => {
            let mut slots = [0u64; 48];
            for entry in today_half_hourly {
                if let Some(slot) = slots.get_mut(usize::from(entry.slot)) {
                    *slot = slot.saturating_add(entry.total_tokens);
                }
            }
            slots
                .into_iter()
                .enumerate()
                .map(|(index, tokens)| TrendPoint {
                    label: if index == 47 {
                        "24:00".to_string()
                    } else {
                        format!("{:02}:{:02}", index / 2, (index % 2) * 30)
                    },
                    tokens,
                })
                .collect()
        }
        TrendRange::Week => {
            let start = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            daily_span_series(by_day, start, today, "%-m/%-d")
        }
        TrendRange::Month => {
            let start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
            daily_span_series(by_day, start, today, "%-m/%-d")
        }
        TrendRange::Total => {
            let Some(start) = by_day
                .iter()
                .filter(|(day, tokens)| **day <= today && **tokens > 0)
                .map(|(day, _)| *day)
                .min()
            else {
                return Vec::new();
            };
            daily_span_series(by_day, start, today, "%Y/%-m/%-d")
        }
    }
}

fn daily_span_series(
    by_day: &HashMap<NaiveDate, u64>,
    start: NaiveDate,
    end: NaiveDate,
    format: &str,
) -> Vec<TrendPoint> {
    if start > end {
        return Vec::new();
    }
    let days = (end - start).num_days();
    (0..=days)
        .map(|offset| {
            let day = start + Duration::days(offset);
            TrendPoint {
                label: day.format(format).to_string(),
                tokens: by_day.get(&day).copied().unwrap_or(0),
            }
        })
        .collect()
}

#[derive(Clone, Debug)]
struct PreparedResetCard {
    expires_label: SharedString,
    ratio: f32,
}

/// Precomputed per-data/per-range values so scrolling the panel does not
/// re-parse every historical date string or rebuild HashMaps on every frame.
struct PanelDerived {
    today: NaiveDate,
    trend_range: TrendRange,
    data_version: u64,
    has_data: bool,
    active_days_7: usize,
    daily_average_30: u64,
    active_days_total: usize,
    month_headers: Vec<Option<u32>>,
    trend_max: u64,
    trend_first: SharedString,
    trend_last: SharedString,
    trend_ratios: Rc<Vec<f32>>,
}

impl PanelDerived {
    fn compute(
        data: Option<&PanelData>,
        trend_range: TrendRange,
        today: NaiveDate,
        data_version: u64,
    ) -> Self {
        let start = today
            - Duration::days(i64::from(today.weekday().num_days_from_sunday()))
            - Duration::days((PANEL_HEATMAP_WEEKS - 1) * 7);
        let month_headers = (0..PANEL_HEATMAP_WEEKS)
            .map(|week| {
                let week_start = start + Duration::days(week * 7);
                if week == 0 {
                    (week_start.day() <= 14).then_some(week_start.month())
                } else {
                    (0..7).find_map(|offset| {
                        let date = week_start + Duration::days(offset);
                        (date <= today && date.day() == 1).then_some(date.month())
                    })
                }
            })
            .collect();

        let Some(data) = data else {
            return Self {
                today,
                trend_range,
                data_version,
                has_data: false,
                active_days_7: 0,
                daily_average_30: 0,
                active_days_total: 0,
                month_headers,
                trend_max: 0,
                trend_first: SharedString::default(),
                trend_last: SharedString::default(),
                trend_ratios: Rc::new(Vec::new()),
            };
        };

        let by_day = data.by_day();
        let since_7 = today - Duration::days(7);
        let mut active_days_7 = 0usize;
        let mut active_days_total = 0usize;
        let mut max_span: Option<i64> = None;
        for (&day, &tokens) in &by_day {
            if tokens == 0 {
                continue;
            }
            if day <= today {
                active_days_total += 1;
                if day > since_7 {
                    active_days_7 += 1;
                }
            }
            let days = (today - day).num_days() + 1;
            max_span = Some(max_span.map_or(days, |current| current.max(days)));
        }
        let span = max_span.map_or(30, |days| days.clamp(1, 30));
        let daily_average_30 = data.thirty_days.total_tokens / span as u64;

        let series = trend_series_from_data(&data.today_half_hourly, &by_day, trend_range, today);
        let trend_max = series.iter().map(|point| point.tokens).max().unwrap_or(0);
        let trend_first = series
            .first()
            .map(|point| SharedString::from(point.label.clone()))
            .unwrap_or_default();
        let trend_last = series
            .last()
            .map(|point| SharedString::from(point.label.clone()))
            .unwrap_or_default();
        let denom = trend_max.max(1) as f64;
        let trend_ratios = Rc::new(
            series
                .iter()
                .map(|entry| (entry.tokens as f64 / denom) as f32)
                .collect(),
        );

        Self {
            today,
            trend_range,
            data_version,
            has_data: true,
            active_days_7,
            daily_average_30,
            active_days_total,
            month_headers,
            trend_max,
            trend_first,
            trend_last,
            trend_ratios,
        }
    }
}

fn prepare_reset_cards(
    snapshot: &LimitsSnapshot,
    now: DateTime<Utc>,
) -> HashMap<Provider, Vec<PreparedResetCard>> {
    let mut prepared = HashMap::new();
    for item in &snapshot.providers {
        let mut cards = item
            .reset_cards
            .iter()
            .filter(|card| !card.is_expired(now))
            .collect::<Vec<_>>();
        if cards.is_empty() {
            continue;
        }
        cards.sort_by_key(|card| card.expires_at);
        prepared.insert(
            item.provider,
            cards
                .into_iter()
                .map(|card| PreparedResetCard {
                    expires_label: SharedString::from(
                        card.expires_at
                            .with_timezone(&Local)
                            .format("%-m/%d %H:%M")
                            .to_string(),
                    ),
                    ratio: card.remaining_ratio(now).unwrap_or(1.0) as f32,
                })
                .collect(),
        );
    }
    prepared
}

/// The popover content. It is the root view of its own window, so it draws
/// the rounded surface and the arrow itself on a transparent background.
pub(crate) struct MenuBarPanel {
    limit_store: Entity<LimitStore>,
    limits: LimitsSnapshot,
    limits_refreshing: bool,
    prepared_resets: HashMap<Provider, Vec<PreparedResetCard>>,
    data: Option<PanelData>,
    data_version: u64,
    derived: PanelDerived,
    loading: bool,
    trend_range: TrendRange,
    heatmap: Entity<HeatmapView>,
    heatmap_cells: Rc<Vec<HeatmapCell>>,
    heatmap_day: NaiveDate,
    heatmap_synced_dark: Option<bool>,
    currency: DisplayCurrency,
    rates: llmeter_collector::fx::ExchangeRates,
    arrow_x: f32,
    was_active: bool,
    _subscription: Subscription,
    _activation: Subscription,
}

impl MenuBarPanel {
    pub(crate) fn new(
        limit_store: Entity<LimitStore>,
        initial_data: Option<PanelData>,
        arrow_x: f32,
        currency: DisplayCurrency,
        rates: llmeter_collector::fx::ExchangeRates,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let heatmap = cx.new(|_| HeatmapView::default().with_weeks(PANEL_HEATMAP_WEEKS));
        let (limits, limits_refreshing) = limit_store.read_with(cx, |store, _| {
            (store.snapshot().clone(), store.refreshing())
        });
        let prepared_resets = prepare_reset_cards(&limits, Utc::now());
        let _subscription = cx.subscribe(&limit_store, |this, store, _, cx| {
            this.sync_limits(store.read(cx));
            cx.notify();
        });
        // The panel closes as soon as it stops being the key window: a click
        // elsewhere, another app coming to the front, or Escape.
        let _activation = cx.observe_window_activation(window, |this, window, _| {
            if window.is_window_active() {
                this.was_active = true;
            } else if this.was_active {
                window.remove_window();
            }
        });
        let today = Local::now().date_naive();
        let loading = initial_data.is_none();
        let heatmap_cells = initial_data
            .as_ref()
            .map(|data| {
                Rc::new(build_heatmap_cells(
                    &data.heatmap_daily,
                    &data.heatmap_models,
                    today,
                    PANEL_HEATMAP_WEEKS,
                ))
            })
            .unwrap_or_else(|| Rc::new(Vec::new()));
        let trend_range = TrendRange::default();
        let derived = PanelDerived::compute(initial_data.as_ref(), trend_range, today, 0);
        Self {
            limit_store,
            limits,
            limits_refreshing,
            prepared_resets,
            data: initial_data,
            data_version: 0,
            derived,
            loading,
            trend_range,
            heatmap,
            heatmap_cells,
            heatmap_day: today,
            heatmap_synced_dark: None,
            currency,
            rates,
            arrow_x,
            was_active: window.is_window_active(),
            _subscription,
            _activation,
        }
    }

    fn sync_limits(&mut self, store: &LimitStore) {
        self.limits = store.snapshot().clone();
        self.limits_refreshing = store.refreshing();
        self.prepared_resets = prepare_reset_cards(&self.limits, Utc::now());
    }

    fn ensure_derived(&mut self, today: NaiveDate) {
        if self.derived.today == today
            && self.derived.trend_range == self.trend_range
            && self.derived.data_version == self.data_version
            && self.derived.has_data == self.data.is_some()
        {
            return;
        }
        self.derived = PanelDerived::compute(
            self.data.as_ref(),
            self.trend_range,
            today,
            self.data_version,
        );
    }

    pub(crate) fn apply_data(&mut self, data: PanelData, cx: &mut Context<Self>) {
        let today = Local::now().date_naive();
        let data_changed = self
            .data
            .as_ref()
            .is_none_or(|previous| !previous.same_content(&data));
        let should_notify = self.loading || data_changed || today != self.heatmap_day;
        if data_changed || today != self.heatmap_day {
            self.heatmap_cells = Rc::new(build_heatmap_cells(
                &data.heatmap_daily,
                &data.heatmap_models,
                today,
                PANEL_HEATMAP_WEEKS,
            ));
            self.heatmap_day = today;
            self.heatmap_synced_dark = None;
            self.data_version = self.data_version.wrapping_add(1);
        }
        self.data = Some(data);
        self.loading = false;
        if should_notify {
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_loading(&self) -> bool {
        self.loading
    }

    #[cfg(test)]
    pub(crate) fn data(&self) -> Option<&PanelData> {
        self.data.as_ref()
    }

    pub(crate) fn set_loading(&mut self, loading: bool, cx: &mut Context<Self>) {
        self.loading = loading;
        cx.notify();
    }

    fn cost(&self, usd: Option<f64>) -> Option<String> {
        usd.map(|usd| format_amount(usd, self.currency, &self.rates))
    }

    fn sync_heatmap(&mut self, today: NaiveDate, p: Palette, cx: &mut Context<Self>) {
        if today != self.heatmap_day && self.data.is_some() {
            if let Some(data) = &self.data {
                self.heatmap_cells = Rc::new(build_heatmap_cells(
                    &data.heatmap_daily,
                    &data.heatmap_models,
                    today,
                    PANEL_HEATMAP_WEEKS,
                ));
            }
            self.heatmap_day = today;
            self.heatmap_synced_dark = None;
        }
        if self.heatmap_synced_dark == Some(p.is_dark) {
            return;
        }
        let colors = [
            heatmap_level_color(0, p),
            heatmap_level_color(1, p),
            heatmap_level_color(2, p),
            heatmap_level_color(3, p),
            heatmap_level_color(4, p),
        ];
        let cells = self.heatmap_cells.clone();
        self.heatmap
            .update(cx, |heatmap, cx| heatmap.sync(cells, colors, cx));
        self.heatmap_synced_dark = Some(p.is_dark);
    }

    fn refresh(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.limit_store.update(cx, |store, cx| store.refresh(cx));
        self.loading = true;
        cx.notify();
        crate::shell::refresh_panel(cx);
    }

    fn render_header(
        &self,
        refreshing: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let today = self.data.as_ref().map(|data| data.today.total_tokens);
        let headline = today
            .map(|tokens| t!("panel.today", tokens = compact_tokens(tokens).as_str()).to_string());
        h_flex()
            .debug_selector(|| "panel-header".into())
            .w_full()
            .flex_shrink_0()
            .items_center()
            .gap(px(10.0))
            .px(px(PANEL_BODY_PADDING_X))
            .py(px(12.0))
            .border_b_1()
            .border_color(p.border.opacity(0.75))
            .child(
                div()
                    .size(px(36.0))
                    .flex_shrink_0()
                    .child(gpui::img("menu-bar-icon.png").size_full()),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded_full()
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .when_some(headline.as_ref(), |this, _| {
                        this.child(
                            Icon::new(IconName::ChartPie)
                                .size(px(14.0))
                                .text_color(p.link),
                        )
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(headline.unwrap_or_else(|| t!("panel.loading").to_string())),
                    ),
            )
            .child(div().flex_1())
            .child(
                Button::new("panel-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .loading(refreshing || self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            )
            .into_any_element()
    }

    fn render_cards(&self, p: Palette) -> gpui::AnyElement {
        let today = self.data.as_ref().map(|data| data.today.total_tokens);
        let cards = [
            (
                t!("panel.today_label"),
                today,
                self.data
                    .as_ref()
                    .and_then(|data| self.cost(data.today.estimated_cost_usd)),
            ),
            (
                t!("panel.days_7"),
                self.data.as_ref().map(|data| data.seven_days.total_tokens),
                self.data.as_ref().map(|_| {
                    t!("panel.active_days", count = self.derived.active_days_7).to_string()
                }),
            ),
            (
                t!("panel.days_30"),
                self.data.as_ref().map(|data| data.thirty_days.total_tokens),
                self.data.as_ref().map(|_| {
                    t!(
                        "panel.per_day",
                        tokens = compact_tokens(self.derived.daily_average_30).as_str()
                    )
                    .to_string()
                }),
            ),
            (
                t!("panel.total"),
                self.data.as_ref().map(|data| data.all_time.total_tokens),
                self.data
                    .as_ref()
                    .and_then(|data| self.cost(data.all_time.estimated_cost_usd)),
            ),
        ];
        h_flex()
            .w_full()
            .gap_2()
            .children(
                cards
                    .into_iter()
                    .enumerate()
                    .map(|(index, (label, value, sub))| {
                        v_flex()
                            .id(("panel-card", index))
                            .flex_1()
                            .min_w(px(0.0))
                            .gap_1()
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded_xl()
                            .border_1()
                            .border_color(p.border)
                            .bg(p.surface)
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.muted_foreground)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_lg()
                                    .line_height(px(22.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.foreground)
                                    .child(
                                        value
                                            .map(compact_tokens)
                                            .unwrap_or_else(|| "—".to_string()),
                                    ),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.muted_foreground)
                                    .child(sub.unwrap_or_else(|| " ".to_string())),
                            )
                    }),
            )
            .into_any_element()
    }

    fn render_limits(
        &self,
        limits: &llmeter_core::LimitsSnapshot,
        refreshing: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let now = Utc::now();
        let visible = LIMIT_PROVIDERS
            .iter()
            .filter_map(|provider| limits.provider(*provider))
            .filter(|item| {
                item.configured && (!item.windows.is_empty() || item.authorization_required)
            })
            .collect::<Vec<_>>();
        let mut list = v_flex().w_full().gap(px(10.0));
        if visible.is_empty() {
            list = list.child(
                div()
                    .w_full()
                    .rounded_xl()
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .p_4()
                    .text_sm()
                    .text_color(p.muted_foreground)
                    .child(t!("panel.no_limits")),
            );
        }
        for item in &visible {
            list = list.child(self.render_provider(item, refreshing, p, now, cx));
        }
        v_flex()
            .w_full()
            .gap(px(10.0))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px(px(2.0))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(t!("panel.limits_title")),
                    )
                    .child(
                        Button::new("panel-limits-settings")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Settings)
                            .on_click(|_, window, cx| {
                                window.defer(cx, |window, cx| {
                                    crate::shell::open_dashboard(
                                        Some(crate::views::dashboard::DashboardPage::Limits),
                                        window,
                                        cx,
                                    )
                                })
                            }),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    fn render_provider(
        &self,
        item: &ProviderLimits,
        refreshing: bool,
        p: Palette,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let plan = item
            .plan
            .as_deref()
            .filter(|plan| !plan.is_empty())
            .map(str::to_string);
        let mut body = v_flex().w_full().gap(px(8.0));
        for window in &item.windows {
            body = body.child(limit_row(window, p, now));
        }

        if let Some(cards) = self.prepared_resets.get(&item.provider)
            && !cards.is_empty()
        {
            body = body.child(reset_cards_section(cards, p));
        }

        if item.authorization_required {
            body = body.child(
                h_flex()
                    .w_full()
                    .mt(px(2.0))
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded_lg()
                    .border_1()
                    .border_color(p.border.opacity(0.75))
                    .bg(p.background)
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .child(t!("panel.zcode_hint")),
                    )
                    .child(
                        Button::new("panel-connect-zcode")
                            .outline()
                            .xsmall()
                            .label(t!("limits.zcode_connect"))
                            .disabled(refreshing)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.limit_store
                                    .update(cx, |store, cx| store.connect_zcode(cx));
                            })),
                    ),
            );
        }

        v_flex()
            .w_full()
            .rounded_xl()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .px(px(PANEL_CARD_PADDING_X))
            .py(px(12.0))
            .gap(px(10.0))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .min_w(px(0.0))
                            .items_center()
                            .gap_2()
                            .child(provider_logo(item.provider, 20.0))
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(item.provider.display_name()),
                            )
                            .when_some(plan, |this, plan| {
                                this.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(6.0))
                                        .py(px(1.0))
                                        .rounded_md()
                                        .bg(p.muted)
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.muted_foreground)
                                        .child(plan),
                                )
                            }),
                    )
                    .when(item.stale, |this| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded_full()
                                .bg(p.warning.opacity(0.14))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.warning)
                                .child(t!("limits.cached")),
                        )
                    }),
            )
            .child(body)
            .into_any_element()
    }

    fn render_activity(
        &mut self,
        today: NaiveDate,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.sync_heatmap(today, p, cx);
        let active = self.data.as_ref().map(|_| self.derived.active_days_total);
        let cell = HEATMAP_CELL;
        let gap = HEATMAP_GAP;
        let mut month_grid = h_flex().gap(px(gap));
        for &month in &self.derived.month_headers {
            let mut slot = div().w(px(cell)).flex_shrink_0();
            if let Some(month) = month {
                slot = slot.child(
                    div()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child(t!("overview.heatmap_month", month = month).to_string()),
                );
            }
            month_grid = month_grid.child(slot);
        }
        let weekday_labels = [
            t!("overview.heatmap_sun"),
            t!("overview.heatmap_mon"),
            t!("overview.heatmap_tue"),
            t!("overview.heatmap_wed"),
            t!("overview.heatmap_thu"),
            t!("overview.heatmap_fri"),
            t!("overview.heatmap_sat"),
        ];
        let mut weekday_column = v_flex().gap(px(gap)).w(px(18.0)).flex_shrink_0();
        for label in weekday_labels {
            weekday_column = weekday_column.child(
                div()
                    .h(px(cell))
                    .flex()
                    .items_center()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .child(label),
            );
        }
        v_flex()
            .w_full()
            .rounded_xl()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .px(px(PANEL_CARD_PADDING_X))
            .py(px(12.0))
            .gap(px(10.0))
            .child(
                h_flex()
                    .items_baseline()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(t!("panel.activity")),
                    )
                    .child(
                        div().text_xs().text_color(p.muted_foreground).child(
                            active
                                .map(|count| {
                                    t!("panel.active_days_total", count = count).to_string()
                                })
                                .unwrap_or_default(),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(gap))
                    .items_center()
                    .child(
                        h_flex()
                            .gap(px(gap))
                            .child(div().w(px(18.0)))
                            .child(month_grid),
                    )
                    .child(
                        h_flex()
                            .items_start()
                            .gap(px(gap))
                            .child(weekday_column)
                            .child(self.heatmap.clone()),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .items_center()
                    .gap(px(5.0))
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .child(t!("overview.heatmap_less"))
                    .children((0..5).map(|level| {
                        div()
                            .size(px(11.0))
                            .rounded_sm()
                            .bg(heatmap_level_color(level, p))
                    }))
                    .child(t!("overview.heatmap_more")),
            )
            .into_any_element()
    }

    fn render_trend(&self, p: Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let max = self.derived.trend_max;
        let ratios = self.derived.trend_ratios.clone();
        let points = ratios.len();
        let line = p.link;
        let fill_color = p.link.opacity(0.18);
        let grid = p.border.opacity(0.5);
        let first = self.derived.trend_first.clone();
        let last = self.derived.trend_last.clone();
        let ranges = [
            TrendRange::Day,
            TrendRange::Week,
            TrendRange::Month,
            TrendRange::Total,
        ];
        let selected = self.trend_range;

        let plot_height = 120.0_f32;
        let label_size = px(11.0);
        let label_height = px(14.0);
        let label_color = p.muted_foreground;
        let chart = div()
            .id("panel-trend-chart")
            .debug_selector(|| "panel-trend-chart".into())
            .w_full()
            .h(px(150.0))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        if !bounds.intersects(&window.content_mask().bounds) {
                            return;
                        }
                        // The plot spans the whole width. Scale labels sit just
                        // above their gridlines at the right edge, and the first
                        // and last bucket labels sit under the baseline.
                        let plot = Bounds {
                            origin: point(bounds.origin.x, bounds.origin.y + px(14.0)),
                            size: size(bounds.size.width, px(plot_height)),
                        };
                        let baseline = plot.origin.y + px(plot_height);
                        let font = window.text_style().font();
                        let paint_label = |text: SharedString,
                                           x: Pixels,
                                           top: Pixels,
                                           align: TextAlign,
                                           window: &mut Window,
                                           cx: &mut App| {
                            let run = TextRun {
                                len: text.len(),
                                font: font.clone(),
                                color: label_color,
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            };
                            let line =
                                window
                                    .text_system()
                                    .shape_line(text, label_size, &[run], None);
                            let origin = match align {
                                TextAlign::Right => point(x - line.width(), top),
                                _ => point(x, top),
                            };
                            let _ = line.paint(origin, label_height, align, None, window, cx);
                        };
                        for fraction in [1.0_f64, 0.5, 0.0] {
                            let y = baseline - px(plot_height * fraction as f32);
                            window.paint_quad(gpui::fill(
                                Bounds {
                                    origin: point(plot.origin.x, y),
                                    size: size(plot.size.width, px(1.0)),
                                },
                                grid,
                            ));
                            let label: SharedString =
                                compact_tokens((max as f64 * fraction) as u64).into();
                            paint_label(
                                label,
                                plot.origin.x + plot.size.width,
                                y - label_height - px(2.0),
                                TextAlign::Right,
                                window,
                                cx,
                            );
                        }
                        paint_label(
                            first.clone(),
                            plot.origin.x,
                            baseline + px(3.0),
                            TextAlign::Left,
                            window,
                            cx,
                        );
                        if last != first {
                            paint_label(
                                last.clone(),
                                plot.origin.x + plot.size.width,
                                baseline + px(3.0),
                                TextAlign::Right,
                                window,
                                cx,
                            );
                        }
                        if points == 0 {
                            return;
                        }
                        let curve = if points == 1 {
                            let y = baseline - px(plot_height * ratios[0]);
                            vec![
                                point(plot.origin.x, y),
                                point(plot.origin.x + plot.size.width, y),
                            ]
                        } else {
                            let step = plot.size.width / (points - 1) as f32;
                            ratios
                                .iter()
                                .enumerate()
                                .map(|(index, &ratio)| {
                                    point(
                                        plot.origin.x + step * index as f32,
                                        baseline - px(plot_height * ratio),
                                    )
                                })
                                .collect::<Vec<_>>()
                        };
                        if let Ok(area) = trend_path(&curve, Some(baseline)) {
                            window.paint_path(area, fill_color);
                        }
                        // The line is a thin band: GPUI paints filled paths
                        // only, so stroke it as the area between two curves
                        // offset by a pixel.
                        let upper = curve
                            .iter()
                            .map(|p| point(p.x, p.y - px(1.0)))
                            .collect::<Vec<_>>();
                        let lower = curve
                            .iter()
                            .rev()
                            .map(|p| point(p.x, p.y + px(1.0)))
                            .collect::<Vec<_>>();
                        let mut band = upper;
                        band.extend(lower);
                        if let Ok(band) = trend_path(&band, None) {
                            window.paint_path(band, line);
                        }
                    },
                )
                .size_full(),
            );
        v_flex()
            .w_full()
            .rounded_xl()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .px(px(PANEL_CARD_PADDING_X))
            .py(px(12.0))
            .gap(px(10.0))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(t!("panel.trend")),
                    )
                    .child(
                        h_flex()
                            .id("panel-trend-range")
                            .p(px(2.0))
                            .rounded_md()
                            .border_1()
                            .border_color(p.border.opacity(0.6))
                            .bg(p.background)
                            .children(ranges.into_iter().map(|range| {
                                div()
                                    .id(("panel-trend-range", range as usize))
                                    .px(px(10.0))
                                    .py(px(3.0))
                                    .rounded_sm()
                                    .text_xs()
                                    .cursor_pointer()
                                    .when(range == selected, |this| {
                                        this.bg(p.surface)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                    })
                                    .when(range != selected, |this| {
                                        this.text_color(p.muted_foreground)
                                    })
                                    .child(range.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.trend_range != range {
                                            this.trend_range = range;
                                            cx.notify();
                                        }
                                    }))
                            })),
                    ),
            )
            .child(chart)
            .into_any_element()
    }

    fn render_footer(&self, p: Palette) -> gpui::AnyElement {
        h_flex()
            .w_full()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .px(px(16.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(p.border)
            .rounded_b(px(CORNER - 1.0))
            .bg(p.surface)
            .child(
                Button::new("panel-open")
                    .ghost()
                    .small()
                    .icon(IconName::LayoutDashboard)
                    .label(t!("panel.open").to_string())
                    .on_click(|_, window, cx| {
                        window.defer(cx, |window, cx| {
                            crate::shell::open_dashboard(None, window, cx)
                        });
                    }),
            )
            .child(
                Button::new("panel-quit")
                    .ghost()
                    .small()
                    .icon(IconName::Close)
                    .label(t!("panel.quit").to_string())
                    .on_click(|_, _, cx| cx.quit()),
            )
            .into_any_element()
    }
}

/// A smooth curve through `points` (quadratic segments through midpoints),
/// closed along `baseline` when given so it can be filled.
fn trend_path(points: &[Point<Pixels>], baseline: Option<Pixels>) -> anyhow::Result<gpui::Path> {
    let Some(first) = points.first().copied() else {
        return gpui::PathBuilder::fill().build();
    };
    let Some(last) = points.last().copied() else {
        return gpui::PathBuilder::fill().build();
    };
    let mut path = gpui::PathBuilder::fill();
    if let Some(baseline) = baseline {
        path.move_to(point(first.x, baseline));
        path.line_to(first);
    } else {
        path.move_to(first);
    }
    for pair in points.windows(2) {
        let current = pair[0];
        let next = pair[1];
        path.curve_to(
            point((current.x + next.x) / 2.0, (current.y + next.y) / 2.0),
            current,
        );
    }
    path.line_to(last);
    if let Some(baseline) = baseline {
        path.line_to(point(last.x, baseline));
        path.close();
    }
    path.build()
}

fn limit_row(window: &LimitWindow, p: Palette, now: DateTime<Utc>) -> gpui::AnyElement {
    let ratio = if window.usage_known {
        (window.used_percent / 100.0).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let bar_color = if window.quota_exceeded || window.used_percent >= 90.0 {
        p.danger
    } else if window.used_percent >= 75.0 {
        p.warning
    } else {
        p.link
    };
    let percent_color = if !window.usage_known {
        p.muted_foreground
    } else if window.quota_exceeded || window.used_percent >= 90.0 {
        p.danger
    } else if window.used_percent >= 75.0 {
        p.warning
    } else {
        p.foreground
    };
    let percent_text = if window.usage_known {
        format!("{}%", window.used_percent.round() as i64)
    } else {
        "—".to_string()
    };
    let reset = window.reset_at.map(|reset| relative_duration(reset, now));
    h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(58.0))
                .flex_shrink_0()
                .truncate()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.muted_foreground)
                .child(compact_window_label(&window.key)),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .h(px(6.0))
                .overflow_hidden()
                .rounded_full()
                .bg(p.muted)
                .child(
                    div()
                        .h_full()
                        .w(relative(ratio))
                        .rounded_full()
                        .bg(bar_color),
                ),
        )
        .child(
            div()
                .w(px(38.0))
                .flex_shrink_0()
                .text_right()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(percent_color)
                .child(percent_text),
        )
        .child(
            div()
                .w(px(82.0))
                .flex_shrink_0()
                .whitespace_nowrap()
                .truncate()
                .text_right()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(reset.unwrap_or_default()),
        )
        .into_any_element()
}

fn reset_cards_section(cards: &[PreparedResetCard], p: Palette) -> gpui::AnyElement {
    let mut grid = v_flex().w_full().gap(px(6.0));
    for (pair_index, pair) in cards.chunks(2).enumerate() {
        let mut row = h_flex().w_full().gap(px(6.0));
        for (offset, card) in pair.iter().enumerate() {
            row = row.child(reset_card_chip(pair_index * 2 + offset, card, p));
        }
        if pair.len() == 1 && cards.len() > 1 {
            row = row.child(div().flex_1().min_w(px(0.0)));
        }
        grid = grid.child(row);
    }

    v_flex()
        .w_full()
        .mt(px(2.0))
        .pt(px(8.0))
        .border_t_1()
        .border_color(p.border.opacity(0.6))
        .gap(px(6.0))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.muted_foreground)
                        .child(t!("limits.reset_title")),
                )
                .child(
                    div()
                        .px(px(5.0))
                        .py(px(0.5))
                        .rounded_full()
                        .bg(p.muted)
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child(cards.len().to_string()),
                ),
        )
        .child(grid)
        .into_any_element()
}

fn reset_card_chip(index: usize, card: &PreparedResetCard, p: Palette) -> gpui::AnyElement {
    let expires = card.expires_label.clone();
    let ratio = card.ratio;
    v_flex()
        .flex_1()
        .min_w(px(0.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded_lg()
        .border_1()
        .border_color(p.border.opacity(0.65))
        .bg(p.background)
        .gap(px(5.0))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child(format!("{} {}", t!("limits.reset_card"), index + 1)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(p.foreground.opacity(0.85))
                        .child(expires),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(4.0))
                .overflow_hidden()
                .rounded_full()
                .bg(p.muted)
                .child(
                    div()
                        .h_full()
                        .w(relative(ratio))
                        .rounded_full()
                        .bg(p.muted_foreground.opacity(0.65)),
                ),
        )
        .into_any_element()
}

impl Render for MenuBarPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::from_app(cx);
        let today = Local::now().date_naive();
        self.ensure_derived(today);
        let refreshing = self.limits_refreshing;
        let surface = p.background;
        let border = p.border;
        let arrow_x = self.arrow_x;
        let header = self.render_header(refreshing, p, cx);
        let cards = self.render_cards(p);
        let limits = self.render_limits(&self.limits, refreshing, p, cx);
        let activity = self.render_activity(today, p, cx);
        let trend = self.render_trend(p, cx);
        let footer = self.render_footer(p);

        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family(cx.theme().font_family.clone())
            .text_color(p.foreground)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.0))
                    .pt(px(ARROW_HEIGHT))
                    .child(
                        v_flex()
                            .w_full()
                            .h_full()
                            .rounded(px(CORNER))
                            .border_1()
                            .border_color(border)
                            .bg(surface)
                            .overflow_hidden()
                            .child(header)
                            .child(
                                div()
                                    .id("panel-scroll")
                                    .flex_1()
                                    .min_h(px(0.0))
                                    .overflow_y_scroll()
                                    .on_scroll(cx.listener(|this, _, _, cx| {
                                        this.heatmap
                                            .update(cx, |heatmap, cx| heatmap.clear_hover(cx));
                                    }))
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .px(px(PANEL_BODY_PADDING_X))
                                            .py(px(14.0))
                                            .gap(px(14.0))
                                            .child(cards)
                                            .child(limits)
                                            .child(activity)
                                            .child(trend),
                                    ),
                            )
                            .child(footer),
                    )
                    // Painted after the surface so it covers the top border
                    // directly beneath the arrow without clipping its tip.
                    .child(
                        canvas(
                            move |_, _, _| (),
                            move |bounds, _, window, _| {
                                let x = bounds.origin.x + px(arrow_x);
                                let base = bounds.origin.y + px(ARROW_HEIGHT + 1.0);
                                let outer_tip = point(x, bounds.origin.y);
                                let inner_tip = point(x, bounds.origin.y + px(1.4));
                                let mut outer = gpui::PathBuilder::fill();
                                outer.move_to(point(x - px(ARROW_HALF + 1.0), base));
                                outer.line_to(point(x + px(ARROW_HALF + 1.0), base));
                                outer.line_to(outer_tip);
                                outer.close();
                                if let Ok(path) = outer.build() {
                                    window.paint_path(path, border);
                                }
                                let mut inner = gpui::PathBuilder::fill();
                                inner.move_to(point(x - px(ARROW_HALF), base));
                                inner.line_to(point(x + px(ARROW_HALF), base));
                                inner.line_to(inner_tip);
                                inner.close();
                                if let Ok(path) = inner.build() {
                                    window.paint_path(path, surface);
                                }
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .h(px(ARROW_HEIGHT + 1.0)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(day: &str, tokens: u64) -> DailyUsage {
        DailyUsage {
            day: day.to_string(),
            total_tokens: tokens,
            estimated_cost_usd: None,
        }
    }

    #[test]
    fn day_trend_expands_today_into_48_half_hour_slots() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let data = PanelData {
            today_half_hourly: vec![
                HalfHourUsage {
                    slot: 0,
                    total_tokens: 100,
                    estimated_cost_usd: None,
                },
                HalfHourUsage {
                    slot: 29,
                    total_tokens: 450,
                    estimated_cost_usd: None,
                },
            ],
            ..PanelData::default()
        };
        let series = trend_series(&data, TrendRange::Day, today);
        assert_eq!(series.len(), 48);
        assert_eq!(series[0].label, "00:00");
        assert_eq!(series[0].tokens, 100);
        assert_eq!(series[1].tokens, 0);
        assert_eq!(series[29].label, "14:30");
        assert_eq!(series[29].tokens, 450);
        assert_eq!(series[47].label, "24:00");
    }

    #[test]
    fn week_and_month_trends_match_overview_calendar_periods() {
        let sunday = NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        let monday = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let data = PanelData {
            daily: vec![
                day("2026-11-23", 10), // Mon of week
                day("2026-11-25", 20), // Wed of week
                day("2026-11-16", 40), // earlier this month
                day("2026-10-01", 5),  // previous month
                day("2026-11-30", 80), // next Monday
            ],
            ..PanelData::default()
        };
        let week = trend_series(&data, TrendRange::Week, sunday);
        assert_eq!(week.len(), 7);
        assert_eq!(week[0].label, "11/23");
        assert_eq!(week[0].tokens, 10);
        assert_eq!(week[1].tokens, 0);
        assert_eq!(week[2].tokens, 20);
        assert_eq!(week[6].label, "11/29");

        // On Monday, this week contains just today.
        let monday_week = trend_series(&data, TrendRange::Week, monday);
        assert_eq!(monday_week.len(), 1);
        assert_eq!(monday_week[0].label, "11/30");
        assert_eq!(monday_week[0].tokens, 80);

        let month = trend_series(&data, TrendRange::Month, sunday);
        assert_eq!(month.len(), 29);
        assert_eq!(month[0].label, "11/1");
        assert_eq!(month[15].tokens, 40);
        assert_eq!(month[28].label, "11/29");
    }

    #[test]
    fn total_trend_spans_first_recorded_day_through_today() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 4).unwrap();
        let data = PanelData {
            daily: vec![day("2026-10-03", 5), day("2026-10-01", 7)],
            ..PanelData::default()
        };
        let series = trend_series(&data, TrendRange::Total, today);
        assert_eq!(series.len(), 4);
        assert_eq!(series[0].label, "2026/10/1");
        assert_eq!(series[0].tokens, 7);
        assert_eq!(series[1].tokens, 0);
        assert_eq!(series[2].tokens, 5);
        assert_eq!(series[3].label, "2026/10/4");
        assert_eq!(series[3].tokens, 0);
    }

    /// The panel is the root of its own window: it must render every
    /// section, in every trend range, without a `Root` wrapper.
    #[gpui::test]
    fn panel_renders_every_section_and_trend_range(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext;
        use llmeter_core::{LimitWindow, LimitsSnapshot, Provider, ProviderLimits, ResetCredit};
        use llmeter_storage::Database;

        let database = Database::open_in_memory().expect("in-memory database");
        cx.update(gpui_component::init);
        let (panel, cx) = cx.add_window_view(|window, cx| {
            let store = cx.new(|cx| LimitStore::new(database.clone(), cx));
            MenuBarPanel::new(
                store,
                None,
                120.0,
                DisplayCurrency::default(),
                Default::default(),
                window,
                cx,
            )
        });
        let now = Utc::now();
        let reset_at = now + Duration::hours(3);
        let limits = LimitsSnapshot {
            fetched_at: Some(now),
            providers: vec![ProviderLimits {
                provider: Provider::Codex,
                configured: true,
                plan: Some("Plus".into()),
                windows: vec![
                    LimitWindow::new("five_hour", 2.0),
                    LimitWindow::new("seven_day", 95.0),
                ],
                reset_cards: (0..3)
                    .map(|index| ResetCredit {
                        granted_at: Some(now - Duration::days(1)),
                        expires_at: reset_at + Duration::days(index),
                        title: String::new(),
                    })
                    .collect(),
                captured_at: now,
                ..ProviderLimits::not_configured(Provider::Codex, now)
            }],
        };
        let mut data = PanelData::default();
        data.today.total_tokens = 49_300_000;
        data.all_time.estimated_cost_usd = Some(5970.74);
        data.daily = (0..40)
            .map(|back| {
                let date = Local::now().date_naive() - Duration::days(back);
                day(
                    &date.format("%Y-%m-%d").to_string(),
                    1_000_000 * (40 - back) as u64,
                )
            })
            .collect();
        panel.update(cx, |panel, cx| {
            panel.limit_store.update(cx, |store, cx| {
                store.apply(crate::limit_store::LimitUpdate::All(limits), cx)
            });
            panel.apply_data(data, cx);
        });
        cx.run_until_parked();
        for range in [
            TrendRange::Week,
            TrendRange::Month,
            TrendRange::Total,
            TrendRange::Day,
        ] {
            panel.update(cx, |panel, cx| {
                panel.trend_range = range;
                cx.notify();
            });
            cx.run_until_parked();
        }
        // A fresh panel (still loading, no limits) renders too.
        panel.update(cx, |panel, cx| {
            panel.data = None;
            panel.loading = true;
            cx.notify();
        });
        cx.run_until_parked();
    }

    #[test]
    fn heatmap_fills_the_panel_content_width() {
        let content = PANEL_WIDTH - PANEL_BODY_PADDING_X * 2.0 - PANEL_CARD_PADDING_X * 2.0;
        let weekday_column = 18.0 + HEATMAP_GAP;
        let grid = PANEL_HEATMAP_WEEKS as f32 * HEATMAP_CELL
            + (PANEL_HEATMAP_WEEKS - 1) as f32 * HEATMAP_GAP;
        let total = weekday_column + grid;
        assert!(total <= content, "{total} exceeds {content}");
        assert!(total >= content - 40.0, "{total} leaves the row unfilled");
    }

    #[test]
    fn averages_and_active_days_follow_the_recorded_history() {
        let today = Local::now().date_naive();
        let mut data = PanelData::default();
        data.thirty_days.total_tokens = 3_000_000;

        let empty = PanelDerived::compute(Some(&data), TrendRange::Day, today, 0);
        assert_eq!(empty.active_days_7, 0);
        assert_eq!(empty.active_days_total, 0);
        assert_eq!(empty.daily_average_30, 100_000);

        data.daily = vec![day(&today.format("%Y-%m-%d").to_string(), 1_000)];
        let one_day = PanelDerived::compute(Some(&data), TrendRange::Day, today, 1);
        assert_eq!(one_day.active_days_7, 1);
        assert_eq!(one_day.active_days_total, 1);
        assert_eq!(one_day.daily_average_30, 3_000_000);

        let ten_days_span = today - Duration::days(9);
        data.daily
            .push(day(&ten_days_span.format("%Y-%m-%d").to_string(), 1_000));
        let ten_days = PanelDerived::compute(Some(&data), TrendRange::Day, today, 2);
        assert_eq!(ten_days.active_days_7, 1);
        assert_eq!(ten_days.active_days_total, 2);
        assert_eq!(ten_days.daily_average_30, 300_000);
    }

    fn setup_scrollable_panel(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<MenuBarPanel>, &mut gpui::VisualTestContext) {
        use gpui::AppContext;
        use llmeter_core::{LimitWindow, LimitsSnapshot, Provider, ProviderLimits, ResetCredit};
        use llmeter_storage::Database;

        let database = Database::open_in_memory().expect("in-memory database");
        cx.update(gpui_component::init);
        let (panel, cx) = cx.add_window_view(|window, cx| {
            let store = cx.new(|cx| LimitStore::new(database.clone(), cx));
            MenuBarPanel::new(
                store,
                None,
                270.0,
                DisplayCurrency::default(),
                Default::default(),
                window,
                cx,
            )
        });
        cx.simulate_resize(size(px(PANEL_WIDTH), px(PANEL_HEIGHT)));
        let now = Utc::now();
        let reset_at = now + Duration::hours(3);
        let providers = [Provider::Codex, Provider::ZCode, Provider::Antigravity]
            .into_iter()
            .map(|provider| ProviderLimits {
                provider,
                configured: true,
                plan: Some("Plus".into()),
                windows: vec![
                    LimitWindow::new("five_hour", 42.0),
                    LimitWindow::new("seven_day", 60.0),
                ],
                reset_cards: (0..4)
                    .map(|index| ResetCredit {
                        granted_at: Some(now - Duration::days(1)),
                        expires_at: reset_at + Duration::days(index),
                        title: String::new(),
                    })
                    .collect(),
                captured_at: now,
                ..ProviderLimits::not_configured(provider, now)
            })
            .collect();
        let limits = LimitsSnapshot {
            fetched_at: Some(now),
            providers,
        };
        let mut data = PanelData::default();
        data.today.total_tokens = 30_810_000;
        data.seven_days.total_tokens = 450_910_000;
        data.thirty_days.total_tokens = 1_780_000_000;
        data.all_time.total_tokens = 10_930_000_000;
        data.all_time.estimated_cost_usd = Some(14_500.0);
        data.daily = (0..180)
            .map(|back| {
                let date = Local::now().date_naive() - Duration::days(back);
                day(
                    &date.format("%Y-%m-%d").to_string(),
                    1_000_000 * ((back % 17) as u64 + 1),
                )
            })
            .collect();
        data.heatmap_daily = data.daily.clone();
        panel.update(cx, |panel, cx| {
            panel.limit_store.update(cx, |store, cx| {
                store.apply(crate::limit_store::LimitUpdate::All(limits), cx)
            });
            panel.apply_data(data, cx);
        });
        cx.run_until_parked();
        for _ in 0..2 {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }
        (panel, cx)
    }

    #[gpui::test]
    fn panel_scrolls_body_while_keeping_header_fixed(cx: &mut gpui::TestAppContext) {
        let (_, cx) = setup_scrollable_panel(cx);
        let header_before = cx.debug_bounds("panel-header").unwrap().origin.y;
        let chart_before = cx.debug_bounds("panel-trend-chart").unwrap().origin.y;
        cx.simulate_event(gpui::ScrollEvent {
            position: point(px(270.0), px(300.0)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let header_after = cx.debug_bounds("panel-header").unwrap().origin.y;
        let chart_after = cx.debug_bounds("panel-trend-chart").unwrap().origin.y;
        assert_eq!(header_after, header_before, "panel header must stay fixed");
        assert!(
            chart_after < chart_before,
            "panel scroll must move content upward"
        );
    }

    #[gpui::test]
    #[ignore = "manual scroll performance guard; see README"]
    fn panel_scroll_frame_budget(cx: &mut gpui::TestAppContext) {
        let (_, cx) = setup_scrollable_panel(cx);
        let started = std::time::Instant::now();
        for frame in 0..60 {
            let delta = if frame < 30 { -16.0 } else { 16.0 };
            cx.simulate_event(gpui::ScrollEvent {
                position: point(px(270.0), px(300.0)),
                delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(delta))),
                modifiers: gpui::Modifiers::default(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            });
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }
        let elapsed = started.elapsed();
        eprintln!("60 panel scroll steps (event dispatch + draw): {elapsed:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "60 panel scroll inputs exceeded the 1-second CPU frame budget"
        );
    }
}
