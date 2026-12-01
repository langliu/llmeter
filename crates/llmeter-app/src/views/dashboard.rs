use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use chrono::{Datelike, Duration, Local, NaiveDate};
use gpui::{
    AnyElement, Bounds, Context, FontWeight, Hsla, IntoElement, MouseMoveEvent, Render, Rgba,
    canvas, deferred, div, fill, point, prelude::*, px, relative, rgb, size, svg,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, TITLE_BAR_HEIGHT,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    date_picker::DatePicker,
    h_flex,
    scroll::Scrollbar,
    v_flex,
};
use llmeter_core::{Provider, ProviderDetection, ProviderStatus};
use llmeter_storage::{DailyModelUsage, HalfHourUsage, ModelUsage, ProjectUsage, ProviderUsage};
use rust_i18n::t;

use crate::{
    app::{LLMeterView, OverviewPeriod, OverviewProviderFilter, ThemePreference},
    state::UiSnapshot,
    views::{
        limits::limits_page, palette::Palette, provider_brand::provider_logo,
        sessions::sessions_page, settings::settings_page, title_bar::window_grip,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DashboardPage {
    #[default]
    Overview,
    Sessions,
    Limits,
    Providers,
    Projects,
    Settings,
}

impl DashboardPage {
    const ALL: [Self; 6] = [
        Self::Overview,
        Self::Sessions,
        Self::Limits,
        Self::Providers,
        Self::Projects,
        Self::Settings,
    ];

    fn label(self) -> String {
        match self {
            Self::Overview => t!("nav.overview").to_string(),
            Self::Sessions => t!("nav.sessions").to_string(),
            Self::Limits => t!("nav.limits").to_string(),
            Self::Providers => t!("nav.providers").to_string(),
            Self::Projects => t!("nav.projects").to_string(),
            Self::Settings => t!("nav.settings").to_string(),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Overview => IconName::LayoutDashboard,
            Self::Sessions => IconName::Inbox,
            Self::Limits => IconName::ChartPie,
            Self::Providers => IconName::Bot,
            Self::Projects => IconName::Folder,
            Self::Settings => IconName::Settings,
        }
    }
}

pub fn dashboard(view: &LLMeterView, cx: &mut Context<LLMeterView>) -> impl IntoElement {
    let snapshot = &view.snapshot;
    let active_page = view.active_page;
    let p = Palette::from_app(cx);

    let content = match active_page {
        DashboardPage::Overview => overview_page(view, snapshot, p, cx),
        DashboardPage::Sessions => div()
            .size_full()
            .child(sessions_page(view, cx))
            .into_any_element(),
        DashboardPage::Limits => div()
            .w_full()
            .child(limits_page(view, cx))
            .into_any_element(),
        DashboardPage::Providers => providers_page(view, snapshot, p),
        DashboardPage::Projects => projects_page(view, snapshot, p),
        DashboardPage::Settings => div()
            .size_full()
            .child(settings_page(view, cx))
            .into_any_element(),
    };

    let main = div().flex().flex_1().min_w(px(0.0)).child(
        div()
            .flex()
            .flex_col()
            .size_full()
            .py_6()
            .bg(p.background)
            .text_color(p.foreground)
            .overflow_hidden()
            .child(
                div()
                    .id("main-scroll")
                    .w_full()
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .on_scroll(cx.listener(|view, _, _, cx| {
                        view.heatmap
                            .update(cx, |heatmap, cx| heatmap.clear_hover(cx));
                    }))
                    .child(content),
            ),
    );

    div()
        .relative()
        .flex()
        .size_full()
        .bg(p.background)
        .child(sidebar(view, active_page, cx))
        .child(main)
        // Keep the empty top padding draggable even when the page scrolls.
        .child(
            window_grip("top-grip")
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .h_6(),
        )
}

fn providers_page(view: &LLMeterView, snapshot: &UiSnapshot, p: Palette) -> gpui::AnyElement {
    let mut provider_rows = div().flex().flex_col().gap_2();
    for provider in &snapshot.providers {
        provider_rows = provider_rows.child(provider_row(provider, view, p));
    }
    if snapshot.providers.is_empty() {
        provider_rows = provider_rows.child(empty_state(t!("overview.no_usage").to_string(), p));
    }

    // Models whose every event recorded zero tokens carry no signal in this
    // ranking; showing them only pads the list below the models actually used.
    let models_with_usage: Vec<&ModelUsage> = visible_model_usage(&snapshot.models).collect();
    let mut model_rows = div().flex().flex_col().gap_2();
    for model in &models_with_usage {
        model_rows = model_rows.child(model_row(model, view, p));
    }
    if models_with_usage.is_empty() {
        model_rows = model_rows.child(empty_state(t!("overview.models_pending").to_string(), p));
    }

    div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .child(page_heading(
            t!("providers.title").to_string(),
            t!("providers.subtitle").to_string(),
            p,
        ))
        .child(
            div()
                .flex()
                .gap_4()
                .child(panel(
                    t!("providers.usage_30").to_string(),
                    provider_rows,
                    p,
                ))
                .child(panel(t!("providers.model_30").to_string(), model_rows, p)),
        )
        .child(panel(
            t!("providers.status").to_string(),
            provider_statuses(snapshot, p),
            p,
        ))
        .into_any_element()
}

fn projects_page(view: &LLMeterView, snapshot: &UiSnapshot, p: Palette) -> gpui::AnyElement {
    let mut project_rows = div().flex().flex_col();
    for project in &snapshot.projects {
        project_rows = project_rows.child(project_row(project, view, p));
    }
    if snapshot.projects.is_empty() {
        project_rows =
            project_rows.child(empty_state(t!("overview.projects_pending").to_string(), p));
    }

    div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .child(page_heading(
            t!("projects.title").to_string(),
            t!("projects.subtitle").to_string(),
            p,
        ))
        .child(panel(t!("projects.usage_30").to_string(), project_rows, p))
        .into_any_element()
}

fn overview_page(
    view: &LLMeterView,
    snapshot: &UiSnapshot,
    p: Palette,
    cx: &mut Context<LLMeterView>,
) -> gpui::AnyElement {
    let heading = page_heading(
        t!("nav.overview").to_string(),
        t!("overview.subtitle").to_string(),
        p,
    );
    if snapshot.today_start.is_none() {
        return v_flex()
            .gap_4()
            .px_6()
            .child(heading)
            .child(
                surface_card(p).child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(empty_state(t!("overview.load_failed").to_string(), p))
                        .child(
                            Button::new("overview-retry")
                                .debug_selector(|| "overview-retry-control".into())
                                .outline()
                                .label(t!("overview.retry").to_string())
                                .disabled(view.snapshot_refreshing())
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.reload_snapshot(None);
                                    cx.notify();
                                })),
                        ),
                ),
            )
            .into_any_element();
    }
    let range = &snapshot.overview_range;
    let all_models = aggregate_model_usage(&range.models);
    let model_total = all_models
        .iter()
        .map(|model| model.total_tokens)
        .sum::<u64>()
        .max(1);
    let mut ranking = v_flex().w_full().gap(px(10.0)).pr_2();
    for (index, model) in all_models.iter().enumerate() {
        let ratio = (model.total_tokens as f32 / model_total as f32).clamp(0.0, 1.0);
        let percent = ratio as f64 * 100.0;
        let is_top = index == 0;
        ranking = ranking.child(
            v_flex()
                .debug_selector(move || format!("overview-model-row-{index}"))
                .w_full()
                .gap(px(5.0))
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w(px(0.0))
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w(px(20.0))
                                        .h(px(20.0))
                                        .px_1()
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(if is_top { p.accent } else { p.muted })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_top {
                                            p.link
                                        } else {
                                            p.muted_foreground
                                        })
                                        .child((index + 1).to_string()),
                                )
                                .child(
                                    div()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.foreground)
                                        .child(model.model.clone()),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .items_baseline()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted_foreground)
                                        .child(format_tokens(model.total_tokens)),
                                )
                                .child(
                                    div()
                                        .w(px(42.0))
                                        .text_right()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.foreground)
                                        .child(format!("{percent:.1}%")),
                                ),
                        ),
                )
                .child(
                    div()
                        .h(px(4.0))
                        .w_full()
                        .overflow_hidden()
                        .rounded_full()
                        .bg(p.muted)
                        .child(
                            div()
                                .h_full()
                                .w(relative(ratio))
                                .rounded_full()
                                .bg(if is_top { p.link } else { p.link.opacity(0.65) }),
                        ),
                ),
        );
    }

    let started = snapshot
        .sessions
        .iter()
        .map(|session| session.started_at)
        .min()
        .map(|value| value.with_timezone(&Local).format("%Y-%m-%d").to_string())
        .or_else(|| {
            snapshot
                .heatmap_daily
                .iter()
                .chain(range.daily.iter())
                .filter(|day| day.total_tokens > 0)
                .map(|day| day.day.as_str())
                .min()
                .map(str::to_string)
        })
        .unwrap_or_else(|| "-".into());
    let active_days = snapshot
        .heatmap_daily
        .iter()
        .filter(|day| day.total_tokens > 0)
        .count();
    let stats = h_flex()
        .w_full()
        .gap_3()
        .child(stat_card(
            t!("overview.today").to_string(),
            format_tokens(snapshot.today.total_tokens),
            view.format_cost(snapshot.today.estimated_cost_usd),
            p,
        ))
        .child(stat_card(
            t!("overview.days_7").to_string(),
            format_tokens(snapshot.seven_days.total_tokens),
            view.format_cost(snapshot.seven_days.estimated_cost_usd),
            p,
        ))
        .child(stat_card(
            t!("overview.days_30").to_string(),
            format_tokens(snapshot.thirty_days.total_tokens),
            view.format_cost(snapshot.thirty_days.estimated_cost_usd),
            p,
        ))
        .child(stat_card(
            t!("overview.conversations").to_string(),
            format_tokens(snapshot.session_count),
            t!("overview.active_days", days = active_days).to_string(),
            p,
        ));
    let ranking_body = if all_models.is_empty() {
        div()
            .flex_1()
            .pt_3()
            .child(empty_state(t!("overview.models_pending").to_string(), p))
            .into_any_element()
    } else {
        // Keep the model card bottom-aligned with the trend chart via `items_stretch`
        // without letting a long model list stretch the left column; overflow scrolls
        // smoothly inside the card.
        let min_list_height = ((all_models.len().min(5) as f32) * 39.0).max(48.0);
        let models_scroll = view.overview_models_scroll.clone();
        div()
            .relative()
            .flex_1()
            .min_h(px(min_list_height))
            .mt_3()
            .child(
                div()
                    .id("overview-model-ranking-scroll")
                    .debug_selector(|| "overview-model-ranking-scroll".into())
                    .absolute()
                    .inset_0()
                    .overflow_y_scroll()
                    .track_scroll(&view.overview_models_scroll)
                    .on_scroll(move |_, _, cx| {
                        if models_scroll.max_offset().y > px(0.0) {
                            cx.stop_propagation();
                        }
                    })
                    .child(ranking),
            )
            .child(Scrollbar::vertical(&view.overview_models_scroll))
            .into_any_element()
    };
    let model_ranking = surface_card(p)
        .flex_1()
        .child(
            h_flex()
                .w_full()
                .items_baseline()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child(t!("overview.model_usage")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child(t!("overview.model_count", count = all_models.len())),
                ),
        )
        .child(ranking_body)
        .child(
            div()
                .mt_4()
                .pt_3()
                .border_t_1()
                .border_color(p.border.opacity(0.75))
                .flex()
                .justify_between()
                .gap_2()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(format!("{} {}", t!("overview.started"), started))
                .child(t!("overview.active_days", days = active_days)),
        );

    let provider_total = snapshot
        .overview_range
        .providers
        .iter()
        .map(|provider| provider.total_tokens)
        .sum::<u64>()
        .max(1);
    let mut model_counts = HashMap::<Provider, usize>::new();
    for model in &range.models {
        *model_counts.entry(model.provider).or_default() += 1;
    }
    let mut share_bar = h_flex()
        .h(px(8.0))
        .w_full()
        .gap(px(2.0))
        .overflow_hidden()
        .rounded_full()
        .bg(p.muted);
    for provider in &range.providers {
        let ratio = provider.total_tokens as f32 / provider_total as f32;
        if ratio <= 0.0 {
            continue;
        }
        share_bar = share_bar.child(
            div()
                .h_full()
                .w(relative(ratio))
                .rounded_full()
                .bg(provider_color(provider.provider, p)),
        );
    }
    let card_columns = provider_card_columns(view.overview_cards_width);
    let view_entity = cx.entity();
    let mut provider_cards = div()
        .id("overview-provider-grid")
        .w_full()
        .grid()
        .grid_cols(card_columns)
        .gap_3();
    provider_cards = provider_cards.child(share_card(
        t!("overview.share_all").to_string(),
        if range.overview.total_tokens > 0 {
            100.0
        } else {
            0.0
        },
        range.overview.total_tokens,
        all_models.len(),
        None,
        p,
        view.overview_provider == OverviewProviderFilter::All,
        cx,
    ));
    for provider in &range.providers {
        let percent = provider.total_tokens as f64 / provider_total as f64 * 100.0;
        provider_cards = provider_cards.child(share_card(
            provider.provider.display_name().to_string(),
            percent,
            provider.total_tokens,
            model_counts.get(&provider.provider).copied().unwrap_or(0),
            Some(provider.provider),
            p,
            view.overview_provider == OverviewProviderFilter::Provider(provider.provider),
            cx,
        ));
    }
    let provider_grid = div()
        .w_full()
        .relative()
        .child(
            canvas(
                move |bounds, window, app| {
                    let width = bounds.size.width.as_f32();
                    let next = provider_card_columns(width);
                    let current = provider_card_columns(view_entity.read(app).overview_cards_width);
                    if next == current {
                        return;
                    }
                    let view_entity = view_entity.clone();
                    window.on_next_frame(move |_, app| {
                        view_entity.update(app, |view, cx| {
                            if view.set_overview_cards_width(width) {
                                cx.notify();
                            }
                        });
                    });
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .child(provider_cards);

    let provider_detail = match view.overview_provider {
        OverviewProviderFilter::None => None,
        OverviewProviderFilter::All => Some(all_model_detail(
            &all_models,
            range.overview.total_tokens,
            view,
            p,
        )),
        OverviewProviderFilter::Provider(selected) => range
            .providers
            .iter()
            .find(|usage| usage.provider == selected)
            .map(|usage| provider_model_detail(usage, &range.models, view, p)),
    };

    let breakdown_pills = h_flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(token_breakdown_pill(
            t!("overview.input").to_string(),
            format_tokens(range.overview.input_tokens),
            p,
        ))
        .child(token_breakdown_pill(
            t!("overview.output").to_string(),
            format_tokens(range.overview.output_tokens),
            p,
        ))
        .child(token_breakdown_pill(
            t!("overview.cached").to_string(),
            format_tokens(range.overview.cached_input_tokens),
            p,
        ));

    let hero = surface_card(p)
        .p_5()
        .debug_selector(|| "overview-summary".into())
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_end()
                .justify_between()
                .gap_4()
                .child(
                    v_flex()
                        .items_start()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.muted_foreground)
                                .child(t!("overview.token_total")),
                        )
                        .child(
                            div()
                                .pt_1()
                                .text_size(px(34.0))
                                .line_height(px(40.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.foreground)
                                .child(format_full_number(range.overview.total_tokens)),
                        )
                        .child(
                            h_flex()
                                .pt_2()
                                .items_baseline()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted_foreground)
                                        .child(t!("overview.estimated_cost")),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.foreground)
                                        .child(view.format_cost(range.overview.estimated_cost_usd)),
                                ),
                        ),
                )
                .child(breakdown_pills),
        )
        .child(div().pt_5().child(share_bar))
        .child(div().w_full().pt_4().child(provider_grid))
        .when_some(provider_detail, |this, detail| this.child(detail));

    let show_half_hourly = !range.half_hourly.is_empty();
    let daily_series = (!show_half_hourly).then(|| build_daily_trend_series(&range.daily));
    let trend_peak = if show_half_hourly {
        range
            .half_hourly
            .iter()
            .map(|slot| slot.total_tokens)
            .max()
            .unwrap_or(0)
    } else {
        daily_series
            .as_ref()
            .and_then(|series| {
                series
                    .buckets
                    .iter()
                    .map(|bucket| bucket.total_tokens)
                    .max()
            })
            .unwrap_or(0)
    };
    let trend_peak_label = if show_half_hourly {
        t!(
            "overview.trend_peak_half_hour",
            value = format_tokens(trend_peak)
        )
        .to_string()
    } else {
        match daily_series.as_ref().map(|series| series.granularity) {
            Some(DailyTrendGranularity::Week) => t!(
                "overview.trend_peak_week",
                value = format_tokens(trend_peak)
            )
            .to_string(),
            Some(DailyTrendGranularity::Month) => t!(
                "overview.trend_peak_month",
                value = format_tokens(trend_peak)
            )
            .to_string(),
            _ => t!("overview.trend_peak", value = format_tokens(trend_peak)).to_string(),
        }
    };
    let trend_body = if show_half_hourly {
        half_hour_trend(&range.half_hourly, view, p)
    } else {
        let buckets = daily_series
            .as_ref()
            .map(|series| series.buckets.as_slice())
            .unwrap_or(&[]);
        trend(buckets, view, p)
    };
    let trend_card = surface_card(p)
        .flex_1()
        .min_w(px(0.0))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child(
                            t!(
                                "overview.token_trend_period",
                                period = view.overview_period.label()
                            )
                            .to_string(),
                        ),
                )
                .when(trend_peak > 0, |this| {
                    this.child(
                        div()
                            .flex_shrink_0()
                            .px(px(10.0))
                            .py(px(2.0))
                            .rounded_full()
                            .border_1()
                            .border_color(p.border.opacity(0.75))
                            .bg(p.background)
                            .text_xs()
                            .text_color(p.muted_foreground)
                            .child(trend_peak_label),
                    )
                }),
        )
        .child(
            div()
                .pt_4()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .child(trend_body),
        );

    div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(heading)
                .child(overview_period_filter(view, p, cx)),
        )
        .child(stats)
        .child(
            div()
                .flex()
                // Both columns share one height so the trend chart and model
                // ranking align flush at the bottom without leaving a gap.
                .items_stretch()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(hero)
                        .child(trend_card),
                )
                .child(
                    div()
                        .w(px(356.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(heatmap(view, p, cx))
                        .child(model_ranking),
                ),
        )
        .into_any_element()
}

fn overview_period_filter(
    view: &LLMeterView,
    p: Palette,
    cx: &mut Context<LLMeterView>,
) -> impl IntoElement {
    let mut switcher = h_flex()
        .id("overview-period-filter")
        .debug_selector(|| "overview-period-switcher".into())
        .h(px(32.0))
        .items_center()
        .p(px(3.0))
        .gap(px(2.0))
        .rounded_lg()
        .border_1()
        .border_color(p.border)
        .bg(p.surface);
    for (index, period) in OverviewPeriod::ALL.into_iter().enumerate() {
        let active = view.overview_period == period;
        switcher = switcher.child(
            div()
                .id(("overview-period", index))
                .h_full()
                .flex()
                .items_center()
                .px(px(11.0))
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .when(active, |this| {
                    this.bg(p.accent)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.link)
                })
                .when(!active, |this| {
                    this.text_color(p.muted_foreground).hover(move |style| {
                        style.bg(p.muted.opacity(0.65)).text_color(p.foreground)
                    })
                })
                .child(period.label())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.set_overview_period(period, cx);
                })),
        );
    }

    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap_2()
        .child(switcher)
        .when(view.overview_period == OverviewPeriod::Custom, |this| {
            this.child(
                div()
                    .debug_selector(|| "overview-date-picker".into())
                    .w(px(236.0))
                    .child(
                        DatePicker::new(&view.overview_date_range)
                            .number_of_months(1)
                            .placeholder(t!("overview.custom_range_placeholder").to_string()),
                    ),
            )
        })
}

fn surface_card(p: Palette) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .p_4()
        .rounded_xl()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
}

fn stat_card(label: String, value: String, subtitle: String, p: Palette) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w(px(0.0))
        .gap_1()
        .px_4()
        .py_3()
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
                .text_size(px(24.0))
                .line_height(px(30.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.foreground)
                .whitespace_nowrap()
                .child(value),
        )
        .child(
            div()
                .truncate()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(subtitle),
        )
}

fn token_breakdown_pill(label: String, value: String, p: Palette) -> impl IntoElement {
    v_flex()
        .min_w(px(76.0))
        .px(px(10.0))
        .py(px(7.0))
        .rounded_lg()
        .border_1()
        .border_color(p.border.opacity(0.75))
        .bg(p.background)
        .gap(px(2.0))
        .child(div().text_xs().text_color(p.muted_foreground).child(label))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(value),
        )
}

pub(crate) fn provider_card_columns(width: f32) -> u16 {
    const GAP: f32 = 12.0;
    const MIN_COLUMN: f32 = 160.0;
    if width <= 0.0 {
        return 3;
    }
    ((width + GAP) / (MIN_COLUMN + GAP)).floor().clamp(1.0, 4.0) as u16
}

#[allow(clippy::too_many_arguments)]
fn share_card(
    title: String,
    percent: f64,
    tokens: u64,
    models: usize,
    provider: Option<Provider>,
    p: Palette,
    selected: bool,
    cx: &mut Context<LLMeterView>,
) -> impl IntoElement {
    let marker = match provider {
        Some(provider) => provider_logo(provider, 20.0),
        None => all_models_icon(20.0, if selected { p.link } else { p.foreground }),
    };
    let dot_color = provider.map(|provider| provider_color(provider, p));
    let provider_key = provider.map(Provider::as_str).unwrap_or("all");
    div()
        .id(format!("overview-provider-card-{provider_key}"))
        .w_full()
        .rounded_lg()
        .border_1()
        .border_color(if selected {
            p.link.opacity(0.8)
        } else {
            p.border.opacity(0.75)
        })
        .bg(if selected { p.accent } else { p.background })
        .px_3()
        .py_3()
        .cursor_pointer()
        .hover(move |style| style.border_color(p.link.opacity(0.55)).bg(p.accent))
        .on_click(cx.listener(move |view, _, _, cx| {
            let filter = match provider {
                Some(provider) => OverviewProviderFilter::Provider(provider),
                None => OverviewProviderFilter::All,
            };
            view.set_overview_provider(filter, cx);
        }))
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
                        .child(marker)
                        .child(
                            div()
                                .min_w(px(0.0))
                                .truncate()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .child(title),
                        ),
                )
                .when_some(dot_color, |this, color| {
                    this.child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(color))
                }),
        )
        .child(
            h_flex()
                .w_full()
                .pt_2()
                .items_baseline()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::BOLD)
                        .text_color(if selected { p.link } else { p.foreground })
                        .child(format!("{percent:.2}%")),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.muted_foreground)
                        .child(format_tokens(tokens)),
                ),
        )
        .child(
            div()
                .pt_1()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(t!("overview.model_count", count = models)),
        )
}

#[derive(Clone, Debug, PartialEq)]
struct DetailModelUsage {
    model: String,
    total_tokens: u64,
    estimated_cost_usd: Option<f64>,
}

fn aggregate_model_usage(models: &[ModelUsage]) -> Vec<DetailModelUsage> {
    let mut aggregated = HashMap::<String, DetailModelUsage>::new();
    for model in visible_model_usage(models) {
        let entry = aggregated
            .entry(model.model.clone())
            .or_insert_with(|| DetailModelUsage {
                model: model.model.clone(),
                total_tokens: 0,
                estimated_cost_usd: None,
            });
        entry.total_tokens = entry.total_tokens.saturating_add(model.total_tokens);
        if let Some(cost) = model.estimated_cost_usd {
            entry.estimated_cost_usd = Some(entry.estimated_cost_usd.unwrap_or_default() + cost);
        }
    }
    let mut models = aggregated.into_values().collect::<Vec<_>>();
    models.sort_by(|left, right| {
        right
            .total_tokens
            .cmp(&left.total_tokens)
            .then_with(|| left.model.cmp(&right.model))
    });
    models
}

fn all_model_detail(
    models: &[DetailModelUsage],
    total_tokens: u64,
    view: &LLMeterView,
    p: Palette,
) -> gpui::AnyElement {
    div()
        .mt_5()
        .pt_5()
        .border_t_1()
        .border_color(p.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(all_models_icon(22.0, p.foreground))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("overview.all_models")),
                ),
        )
        .child(
            div()
                .pt_2()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(t!("overview.all_models_description")),
        )
        .child(div().pt_2().child(model_detail_rows(
            models,
            total_tokens,
            p.link.into(),
            view,
            p,
        )))
        .into_any_element()
}

fn all_models_icon(size: f32, color: Hsla) -> gpui::AnyElement {
    div()
        .size(px(size))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            svg()
                .path("icons/layers.svg")
                .size(px(size * 0.72))
                .text_color(color),
        )
        .into_any_element()
}

fn provider_model_detail(
    provider: &ProviderUsage,
    models: &[ModelUsage],
    view: &LLMeterView,
    p: Palette,
) -> gpui::AnyElement {
    let provider_models = models
        .iter()
        .filter(|model| model.provider == provider.provider)
        .map(|model| DetailModelUsage {
            model: model.model.clone(),
            total_tokens: model.total_tokens,
            estimated_cost_usd: model.estimated_cost_usd,
        })
        .collect::<Vec<_>>();
    let total_prompt_input = total_prompt_input(
        provider.provider,
        provider.input_tokens,
        provider.cached_input_tokens,
        provider.cache_creation_input_tokens,
    );
    let cache_rate = cache_hit_rate(provider.cached_input_tokens, total_prompt_input);
    let rows = model_detail_rows(
        &provider_models,
        provider.total_tokens,
        provider_color(provider.provider, p),
        view,
        p,
    );

    div()
        .mt_5()
        .pt_5()
        .border_t_1()
        .border_color(p.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(provider_logo(provider.provider, 22.0))
                .child(
                    div().text_base().font_weight(FontWeight::SEMIBOLD).child(
                        t!(
                            "overview.agent_breakdown",
                            provider = provider.provider.display_name()
                        )
                        .to_string(),
                    ),
                ),
        )
        .child(
            div().pt_3().text_xs().text_color(p.muted_foreground).child(
                t!(
                    "overview.cache_summary",
                    rate = format_detail_percentage(cache_rate),
                    cached = format_full_number(provider.cached_input_tokens),
                    input = format_full_number(total_prompt_input)
                )
                .to_string(),
            ),
        )
        .child(div().pt_2().child(rows))
        .into_any_element()
}

fn model_detail_rows(
    models: &[DetailModelUsage],
    total_tokens: u64,
    color: Rgba,
    view: &LLMeterView,
    p: Palette,
) -> gpui::AnyElement {
    let mut rows = div().flex().flex_col();
    for model in models {
        let ratio = model.total_tokens as f32 / total_tokens.max(1) as f32;
        let percentage = ratio as f64 * 100.0;
        rows = rows.child(
            div()
                .py_3()
                .border_b_1()
                .border_color(p.border.opacity(0.7))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .min_w(px(0.0))
                                .flex_1()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(model.model.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_4()
                                .text_sm()
                                .child(
                                    div()
                                        .w(px(108.0))
                                        .text_right()
                                        .text_color(p.muted_foreground)
                                        .child(format_full_number(model.total_tokens)),
                                )
                                .child(
                                    div()
                                        .w(px(120.0))
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .text_right()
                                        .text_color(p.muted_foreground)
                                        .child(view.format_cost(model.estimated_cost_usd)),
                                )
                                .child(
                                    div()
                                        .w(px(54.0))
                                        .text_right()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(format_detail_percentage(percentage)),
                                ),
                        ),
                )
                .child(
                    div()
                        .mt_2()
                        .h(px(4.0))
                        .w_full()
                        .overflow_hidden()
                        .rounded_full()
                        .bg(p.muted)
                        .child(
                            div()
                                .h_full()
                                .w(relative(ratio.clamp(0.0, 1.0)))
                                .rounded_full()
                                .bg(color),
                        ),
                ),
        );
    }
    if models.is_empty() {
        rows = rows.child(empty_state(
            t!("overview.agent_models_empty").to_string(),
            p,
        ));
    }
    rows.into_any_element()
}

fn total_prompt_input(
    provider: Provider,
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
) -> u64 {
    match provider {
        // Codex reports cached input as a subset of input_tokens. The other
        // supported providers report uncached, cache-read, and cache-write
        // input as separate categories.
        Provider::Codex => input_tokens,
        _ => input_tokens
            .saturating_add(cached_input_tokens)
            .saturating_add(cache_creation_input_tokens),
    }
}

fn cache_hit_rate(cached_input_tokens: u64, total_prompt_input: u64) -> f64 {
    if total_prompt_input == 0 {
        0.0
    } else {
        (cached_input_tokens as f64 / total_prompt_input as f64 * 100.0).min(100.0)
    }
}

fn format_detail_percentage(value: f64) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{value:.0}%")
    } else {
        format!("{value:.1}%")
    }
}

fn sidebar(
    view: &LLMeterView,
    active_page: DashboardPage,
    cx: &mut Context<LLMeterView>,
) -> impl IntoElement {
    let p = Palette::from_app(cx);
    let sidebar_foreground = cx.theme().sidebar_foreground;
    let sidebar_background = cx.theme().sidebar;

    let mut navigation = div().flex().flex_col().gap_1().pt_6();
    for page in DashboardPage::ALL {
        let item = page.label();
        let is_active = page == active_page;
        let variant = if is_active {
            ButtonCustomVariant::new(cx)
                .color(p.accent)
                .foreground(p.link)
                .hover(p.accent)
                .active(p.accent)
        } else {
            ButtonCustomVariant::new(cx)
                .color(gpui::transparent_black())
                .foreground(p.muted_foreground)
                .hover(p.muted)
                .active(p.muted)
        };
        navigation = navigation.child(
            Button::new(item.clone())
                .custom(variant)
                .selected(is_active)
                .icon(page.icon())
                .w_full()
                .h(px(34.0))
                .text_sm()
                .justify_start()
                .child(div().flex_1().min_w(px(0.0)).child(item))
                .on_click(cx.listener(move |view, _, _, cx| view.navigate(page, cx))),
        );
    }
    div()
        .flex()
        .flex_col()
        .w(px(196.0))
        .flex_shrink_0()
        .px_3()
        .pb_4()
        .when(cfg!(target_os = "macos"), |this| this.pt(TITLE_BAR_HEIGHT))
        .when(!cfg!(target_os = "macos"), |this| this.pt_4())
        .bg(sidebar_background)
        .border_r_1()
        .border_color(p.border)
        .text_color(sidebar_foreground)
        .child(
            window_grip("sidebar-grip")
                .flex()
                .flex_col()
                .px_2()
                .pt_3()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .size(px(24.0))
                                .rounded_md()
                                .bg(p.link)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(p.surface)
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .child("L"),
                        )
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(t!("app.name")),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted_foreground)
                        .child(t!("app.tagline")),
                ),
        )
        .child(navigation)
        .child(div().flex_1())
        .child(sidebar_footer(view, p, cx))
}

/// Bottom sidebar row: quick theme switching and a GitHub star badge. The
/// theme menu opens upward because the row sits at the window edge.
fn sidebar_footer(
    view: &LLMeterView,
    p: Palette,
    cx: &mut Context<LLMeterView>,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .px_2()
        .pt_2()
        .child(
            div()
                .relative()
                .child(
                    Button::new("sidebar-theme")
                        .outline()
                        .compact()
                        .rounded_full()
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.theme_menu_open = !view.theme_menu_open;
                            cx.notify();
                        }))
                        .child(theme_option_icon(view.theme_pref, p.muted_foreground)),
                )
                .when(view.theme_menu_open, |this| {
                    this.child(deferred(theme_menu(view, p, cx)).with_priority(1))
                }),
        )
        .child(
            Button::new("sidebar-star")
                .outline()
                .compact()
                .rounded_full()
                .on_click(cx.listener(|_view, _, _, cx| {
                    cx.open_url(llmeter_collector::repo::GITHUB_REPO_URL);
                }))
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(Icon::new(IconName::Github).size_3())
                        .child(div().text_xs().text_color(p.muted_foreground).child("Star"))
                        .when_some(view.star_count, |this, count| {
                            this.child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(count.to_string()),
                            )
                        }),
                ),
        )
}

fn theme_menu(
    view: &LLMeterView,
    p: Palette,
    cx: &mut Context<LLMeterView>,
) -> gpui::Stateful<gpui::Div> {
    let options = [
        ThemePreference::Light,
        ThemePreference::Dark,
        ThemePreference::System,
    ];
    let mut menu = v_flex()
        .id("sidebar-theme-menu")
        .absolute()
        .bottom_full()
        .left_0()
        .mb_1()
        .w(px(112.0))
        .gap_0p5()
        .rounded_lg()
        .border_1()
        .border_color(p.border)
        .bg(p.popover)
        .shadow_md()
        .p_1()
        .occlude();
    for (index, preference) in options.into_iter().enumerate() {
        let is_selected = view.theme_pref == preference;
        // Subtle highlight instead of the default solid selected fill, which
        // reads as a heavy block next to the small menu.
        let variant = if is_selected {
            ButtonCustomVariant::new(cx)
                .color(p.muted)
                .foreground(p.foreground)
                .hover(p.muted)
                .active(p.muted)
        } else {
            ButtonCustomVariant::new(cx)
                .color(gpui::transparent_black())
                .foreground(p.muted_foreground)
                .hover(p.muted)
                .active(p.muted)
        };
        let icon_color = if is_selected {
            p.foreground
        } else {
            p.muted_foreground
        };
        // Button centers its built-in icon+label pair; build the row as a
        // full-width child so the icon and text sit flush left.
        menu = menu.child(
            Button::new(("sidebar-theme-item", index))
                .custom(variant)
                .compact()
                .w_full()
                .h(px(30.0))
                .text_sm()
                .justify_start()
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_1p5()
                        .child(theme_option_icon(preference, icon_color))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .child(preference.label()),
                        ),
                )
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.theme_menu_open = false;
                    view.set_theme_preference(preference, window, cx);
                })),
        );
    }
    menu
}

/// Icon for a theme option; "system" uses a monitor glyph that is not part
/// of the bundled icon set, so it loads from the app asset directory.
fn theme_option_icon(preference: ThemePreference, color: gpui::Hsla) -> AnyElement {
    match preference {
        ThemePreference::Light => Icon::new(IconName::Sun)
            .size_3()
            .text_color(color)
            .into_any_element(),
        ThemePreference::Dark => Icon::new(IconName::Moon)
            .size_3()
            .text_color(color)
            .into_any_element(),
        ThemePreference::System => svg()
            .path("icons/monitor.svg")
            .size(px(12.0))
            .text_color(color)
            .into_any_element(),
    }
}

fn page_heading(title: String, subtitle: String, p: Palette) -> impl IntoElement {
    window_grip("page-heading")
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_xl()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(
            div()
                .text_sm()
                .text_color(p.muted_foreground)
                .child(subtitle),
        )
}

fn provider_statuses(snapshot: &UiSnapshot, p: Palette) -> impl IntoElement {
    let mut statuses = div().flex().flex_col().gap_2();
    for detection in &snapshot.detections {
        statuses = statuses.child(provider_status_row(detection, p));
    }
    if snapshot.detections.is_empty() {
        statuses = statuses.child(empty_state(
            t!("providers.detection_unavailable").to_string(),
            p,
        ));
    }
    statuses
}

fn provider_status_row(detection: &ProviderDetection, p: Palette) -> impl IntoElement {
    let (label, color) = match detection.status {
        ProviderStatus::DataFound => (t!("providers.data_found").to_string(), p.success),
        ProviderStatus::Installed => (t!("providers.installed").to_string(), p.link),
        ProviderStatus::NotInstalled => {
            (t!("providers.not_detected").to_string(), p.muted_foreground)
        }
        ProviderStatus::UnsupportedVersion => (t!("providers.unsupported").to_string(), p.warning),
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .rounded_lg()
        .bg(p.muted.opacity(0.34))
        .px_3()
        .py_2()
        .text_xs()
        .child(
            div()
                .flex()
                .min_w(px(0.0))
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(provider_logo(detection.provider, 22.0))
                        .child(detection.provider.display_name()),
                )
                .when_some(detection.detail.clone(), |this, detail| {
                    this.child(div().text_color(p.muted_foreground).child(detail))
                }),
        )
        .child(div().text_color(color).child(label))
}

fn panel(title: String, content: impl IntoElement, p: Palette) -> impl IntoElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .min_w(px(0.0))
        .p_4()
        .rounded_lg()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(title),
        )
        .child(
            div()
                .pt_3()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .child(content),
        )
}

fn provider_row(provider: &ProviderUsage, view: &LLMeterView, p: Palette) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .py_3()
        .border_b_1()
        .border_color(p.border)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(provider_logo(provider.provider, 24.0))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .child(provider.provider.display_name()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format_tokens(provider.total_tokens)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted_foreground)
                                .child(view.format_cost(provider.estimated_cost_usd)),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .gap_2()
                .child(metric_chip(
                    t!("overview.input").to_string(),
                    provider.input_tokens,
                    p,
                ))
                .child(metric_chip(
                    t!("overview.output").to_string(),
                    provider.output_tokens,
                    p,
                ))
                .child(metric_chip(
                    t!("overview.cached").to_string(),
                    provider.cached_input_tokens,
                    p,
                )),
        )
}

fn project_row(project: &ProjectUsage, view: &LLMeterView, p: Palette) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .py_3()
        .border_b_1()
        .border_color(p.border)
        .child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(project.project_name.clone()),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(format!(
                    "{} · {}",
                    format_tokens(project.total_tokens),
                    view.format_cost(project.estimated_cost_usd)
                )),
        )
}

/// The providers-page model list keeps only models that recorded tokens in the
/// 30-day window. Entries with zero total tokens (every event was empty) carry
/// no signal in the ranking and only pad the list below models actually used;
/// hiding them also keeps the empty state honest when nothing was used at all.
fn visible_model_usage(models: &[ModelUsage]) -> impl Iterator<Item = &ModelUsage> {
    models.iter().filter(|model| model.total_tokens > 0)
}

fn model_row(model: &ModelUsage, view: &LLMeterView, p: Palette) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .py_3()
        .border_b_1()
        .border_color(p.border)
        .child(
            div()
                .flex()
                .min_w(px(0.0))
                .items_center()
                .gap_3()
                .child(provider_logo(model.provider, 24.0))
                .child(
                    div()
                        .flex()
                        .min_w(px(0.0))
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .child(model.model.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted_foreground)
                                .child(model.provider.display_name()),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .child(token_pill(model.total_tokens, p))
                .child(pricing_pill(model.estimated_cost_usd, view, p)),
        )
}

fn metric_chip(label: String, value: u64, p: Palette) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.0))
        .rounded_md()
        .bg(p.muted)
        .px_3()
        .py_2()
        .child(div().text_xs().text_color(p.muted_foreground).child(label))
        .child(
            div()
                .pt_1()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .child(format_tokens(value)),
        )
}

fn token_pill(value: u64, p: Palette) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .rounded_md()
        .bg(p.muted)
        .px_3()
        .py_1()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.foreground)
        .child(format_tokens(value))
}

fn pricing_pill(value: Option<f64>, view: &LLMeterView, p: Palette) -> impl IntoElement {
    let (label, background, foreground): (String, gpui::Hsla, gpui::Hsla) = match value {
        Some(value) => (
            view.format_amount(value),
            p.success.opacity(0.12),
            p.success,
        ),
        None => (
            t!("overview.unpriced").to_string(),
            p.muted,
            p.muted_foreground,
        ),
    };
    div()
        .flex_shrink_0()
        .rounded_full()
        .bg(background)
        .px_3()
        .py_1()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(foreground)
        .child(label)
}

fn provider_color(provider: Provider, p: Palette) -> Rgba {
    // Chart colors are not logos: neutral brands still need visible marks on
    // dark surfaces. Keep the same hue identity across both appearances.
    match provider {
        Provider::Codex => p.link.into(),
        Provider::Claude => rgb(if p.is_dark { 0xe0aa81 } else { 0xb47952 }),
        Provider::Cursor | Provider::Zed => rgb(if p.is_dark { 0xb1b5c2 } else { 0x565b6b }),
        Provider::Qoder | Provider::Trae => p.success.into(),
        Provider::OpenCode | Provider::Omp => rgb(if p.is_dark { 0x71b9c5 } else { 0x438591 }),
        Provider::Pi => rgb(if p.is_dark { 0xc19be5 } else { 0x9364b7 }),
        Provider::Grok | Provider::Hermes => rgb(if p.is_dark { 0x929eb8 } else { 0x64748b }),
        Provider::Antigravity => rgb(if p.is_dark { 0x7cacf8 } else { 0x4285f4 }),
        Provider::ZCode => rgb(if p.is_dark { 0x8b93ff } else { 0x5259d6 }),
        Provider::Copilot => rgb(if p.is_dark { 0xa489bd } else { 0x6e4080 }),
        Provider::Cline => rgb(if p.is_dark { 0x3fcf8e } else { 0x1a7f57 }),
        Provider::Roo => rgb(if p.is_dark { 0xffa24d } else { 0xc2620f }),
        Provider::Kilo => rgb(if p.is_dark { 0x9d8bff } else { 0x6046e8 }),
    }
}

pub(crate) const HEATMAP_WEEKS: i64 = 20;
pub(crate) const HEATMAP_CELL: f32 = 12.0;
pub(crate) const HEATMAP_GAP: f32 = 3.0;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeatmapCell {
    date_text: String,
    value: u64,
    level: usize,
    models: Vec<(String, u64)>,
}

/// Caches the per-day heatmap cells so the overview page does not re-parse
/// hundreds of date strings and rebuild the model map on every frame.
#[derive(Default)]
pub(crate) struct HeatmapCellsCache {
    pub valid: bool,
    pub revision: u64,
    pub today: chrono::NaiveDate,
    pub cells: Rc<Vec<HeatmapCell>>,
}

/// Paints the 20×7 weekly calendar as a single canvas so scrolling the overview
/// does not thrash 140+ stateful hover/tooltip elements.
pub(crate) struct HeatmapView {
    cells: Rc<Vec<HeatmapCell>>,
    levels: Rc<Vec<usize>>,
    colors: [Hsla; 5],
    hover: Option<usize>,
    weeks: i64,
}

impl Default for HeatmapView {
    fn default() -> Self {
        Self {
            cells: Rc::new(Vec::new()),
            levels: Rc::new(Vec::new()),
            colors: [gpui::black(); 5],
            hover: None,
            weeks: HEATMAP_WEEKS,
        }
    }
}

impl HeatmapView {
    /// Shows `weeks` columns instead of the dashboard default; the cells
    /// must be built with the same count.
    pub(crate) fn with_weeks(mut self, weeks: i64) -> Self {
        self.weeks = weeks;
        self
    }

    pub(crate) fn sync(
        &mut self,
        cells: Rc<Vec<HeatmapCell>>,
        colors: [Hsla; 5],
        cx: &mut Context<Self>,
    ) {
        let cells_changed =
            !Rc::ptr_eq(&self.cells, &cells) && self.cells.as_ref() != cells.as_ref();
        if cells_changed || self.colors != colors {
            if cells_changed {
                self.levels = Rc::new(cells.iter().map(|item| item.level).collect());
                self.cells = cells;
            }
            self.colors = colors;
            cx.notify();
        }
    }

    pub(crate) fn clear_hover(&mut self, cx: &mut Context<Self>) {
        if self.hover.take().is_some() {
            cx.notify();
        }
    }
}

impl Render for HeatmapView {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cell = HEATMAP_CELL;
        let gap = HEATMAP_GAP;
        let weeks = self.weeks;
        let width = px(weeks as f32 * cell + (weeks - 1) as f32 * gap);
        let height = px(7.0 * cell + 6.0 * gap);
        let colors = self.colors;
        let levels = self.levels.clone();
        let grid_bounds = Rc::new(Cell::new(Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(width, height),
        }));

        let mut grid = div()
            .id("heatmap-grid")
            .relative()
            .w(width)
            .h(height)
            .flex_shrink_0()
            .child(
                canvas(
                    {
                        let grid_bounds = grid_bounds.clone();
                        move |bounds, _, _| grid_bounds.set(bounds)
                    },
                    move |bounds, _, window, _| {
                        if !bounds.intersects(&window.content_mask().bounds) {
                            return;
                        }
                        let mouse = window.mouse_position();
                        let hovered = bounds
                            .contains(&mouse)
                            .then(|| heatmap_hit_index(mouse, bounds, cell, gap, weeks))
                            .flatten()
                            .filter(|index| *index < levels.len());
                        for (index, level) in levels.iter().copied().enumerate() {
                            let week = (index / 7) as f32;
                            let weekday = (index % 7) as f32;
                            let origin = point(
                                bounds.origin.x + px(week * (cell + gap)),
                                bounds.origin.y + px(weekday * (cell + gap)),
                            );
                            let mut color = colors[level.min(4)];
                            if hovered == Some(index) {
                                color = color.opacity(0.78);
                            }
                            window.paint_quad(
                                fill(
                                    Bounds {
                                        origin,
                                        size: size(px(cell), px(cell)),
                                    },
                                    color,
                                )
                                .corner_radii(px(4.0)),
                            );
                        }
                    },
                )
                .size_full(),
            )
            .on_mouse_move(cx.listener({
                let grid_bounds = grid_bounds.clone();
                move |this, event: &MouseMoveEvent, _, cx| {
                    let next =
                        heatmap_hit_index(event.position, grid_bounds.get(), cell, gap, weeks)
                            .filter(|index| *index < this.cells.len());
                    if this.hover != next {
                        this.hover = next;
                        cx.notify();
                    }
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered && this.hover.take().is_some() {
                    cx.notify();
                }
            }));

        if let Some(index) = self.hover
            && let Some(item) = self.cells.get(index).cloned()
        {
            let week = (index / 7) as f32;
            let weekday = (index % 7) as f32;
            grid = grid.child(
                div()
                    .id(("heatmap-hover", index))
                    .absolute()
                    .left(px(week * (cell + gap)))
                    .top(px(weekday * (cell + gap)))
                    .size(px(cell))
                    .tooltip_show_delay(std::time::Duration::ZERO)
                    .tooltip(move |_, cx| {
                        cx.new(|_| HeatmapTooltip {
                            date: item.date_text.clone(),
                            level: item.level,
                            total_tokens: item.value,
                            models: item.models.clone(),
                        })
                        .into()
                    }),
            );
        }

        grid
    }
}

fn heatmap_hit_index(
    position: gpui::Point<gpui::Pixels>,
    bounds: Bounds<gpui::Pixels>,
    cell: f32,
    gap: f32,
    weeks: i64,
) -> Option<usize> {
    if !bounds.contains(&position) {
        return None;
    }
    let local_x = (position.x - bounds.origin.x).as_f32();
    let local_y = (position.y - bounds.origin.y).as_f32();
    let stride = cell + gap;
    let week = (local_x / stride).floor();
    let weekday = (local_y / stride).floor();
    if week < 0.0 || weekday < 0.0 {
        return None;
    }
    let week = week as i64;
    let weekday = weekday as i64;
    if week >= weeks || weekday >= 7 {
        return None;
    }
    let x_in_cell = local_x - week as f32 * stride;
    let y_in_cell = local_y - weekday as f32 * stride;
    if x_in_cell > cell || y_in_cell > cell {
        return None;
    }
    Some((week * 7 + weekday) as usize)
}

/// Builds the `weeks`×7 grid cells for the weeks ending today. Depends only on
/// the snapshot heatmap aggregates and the calendar day, so callers cache the
/// result instead of rebuilding it during render.
pub(crate) fn build_heatmap_cells(
    daily: &[llmeter_storage::DailyUsage],
    model_usage: &[DailyModelUsage],
    today: NaiveDate,
    weeks: i64,
) -> Vec<HeatmapCell> {
    let current_week_start =
        today - Duration::days(i64::from(today.weekday().num_days_from_sunday()));
    let start = current_week_start - Duration::days((weeks - 1) * 7);

    let totals = daily
        .iter()
        .filter_map(|day| {
            NaiveDate::parse_from_str(&day.day, "%Y-%m-%d")
                .ok()
                .map(|date| (date, day.total_tokens))
        })
        .collect::<HashMap<_, _>>();
    let mut models_by_day = HashMap::<NaiveDate, Vec<(String, u64)>>::new();
    for usage in model_usage {
        if let Ok(date) = NaiveDate::parse_from_str(&usage.day, "%Y-%m-%d") {
            models_by_day
                .entry(date)
                .or_default()
                .push((usage.model.clone(), usage.total_tokens));
        }
    }

    let mut values = Vec::with_capacity((weeks * 7) as usize);
    for week in 0..weeks {
        for weekday in 0..7 {
            let date = start + Duration::days(week * 7 + weekday);
            if date > today {
                continue;
            }
            values.push((date, totals.get(&date).copied().unwrap_or_default()));
        }
    }
    let max_value = values.iter().map(|(_, value)| *value).max().unwrap_or(0);
    values
        .into_iter()
        .map(|(date, value)| HeatmapCell {
            date_text: date.format("%Y-%m-%d").to_string(),
            value,
            level: heatmap_level(value, max_value),
            models: models_by_day.remove(&date).unwrap_or_default(),
        })
        .collect()
}

fn heatmap(view: &LLMeterView, p: Palette, cx: &mut Context<LLMeterView>) -> gpui::AnyElement {
    let cell_size = px(HEATMAP_CELL);
    let gap = px(HEATMAP_GAP);
    let label_width = px(18.0);
    let today = Local::now().date_naive();
    let cells = view.cached_heatmap_cells(today);
    let start = today
        - Duration::days(i64::from(today.weekday().num_days_from_sunday()))
        - Duration::days((HEATMAP_WEEKS - 1) * 7);

    view.heatmap.update(cx, |heatmap, cx| {
        heatmap.sync(
            cells,
            [
                heatmap_level_color(0, p),
                heatmap_level_color(1, p),
                heatmap_level_color(2, p),
                heatmap_level_color(3, p),
                heatmap_level_color(4, p),
            ],
            cx,
        );
    });

    let mut month_grid = div().flex().gap(gap).flex_shrink_0();
    for week in 0..HEATMAP_WEEKS {
        let week_start = start + Duration::days(week * 7);
        let month = if week == 0 {
            // A short partial month collides with the next label (especially
            // English abbreviations) because each week is only 15px wide.
            (week_start.day() <= 14).then_some(week_start.month())
        } else {
            (0..7).find_map(|offset| {
                let date = week_start + Duration::days(offset);
                (date <= today && date.day() == 1).then_some(date.month())
            })
        };
        let month_label = month
            .map(|month| t!("overview.heatmap_month", month = month).to_string())
            .unwrap_or_default();
        month_grid = month_grid.child(
            div().w(cell_size).h(px(18.0)).flex_shrink_0().child(
                div()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(p.muted_foreground)
                    .child(month_label),
            ),
        );
    }

    let weekday_labels = [
        t!("overview.heatmap_sun").to_string(),
        t!("overview.heatmap_mon").to_string(),
        t!("overview.heatmap_tue").to_string(),
        t!("overview.heatmap_wed").to_string(),
        t!("overview.heatmap_thu").to_string(),
        t!("overview.heatmap_fri").to_string(),
        t!("overview.heatmap_sat").to_string(),
    ];
    let mut weekday_column = div()
        .flex()
        .flex_col()
        .gap(gap)
        .w(label_width)
        .flex_shrink_0();
    for label in weekday_labels {
        weekday_column = weekday_column.child(
            div()
                .w(label_width)
                .h(cell_size)
                .flex()
                .items_center()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(label),
        );
    }

    let week_row = div()
        .flex()
        .gap(gap)
        .items_end()
        .child(div().w(label_width).h(px(18.0)).flex_shrink_0())
        .child(month_grid);
    let grid = div()
        .flex()
        .items_start()
        .gap(gap)
        .child(weekday_column)
        .child(view.heatmap.clone());

    let legend_colors = [
        heatmap_level_color(0, p),
        heatmap_level_color(1, p),
        heatmap_level_color(2, p),
        heatmap_level_color(3, p),
        heatmap_level_color(4, p),
    ];
    let mut legend = h_flex()
        .items_center()
        .gap(px(4.0))
        .text_xs()
        .text_color(p.muted_foreground)
        .child(t!("overview.heatmap_less"));
    for color in legend_colors {
        legend = legend.child(div().size(px(10.0)).rounded_sm().bg(color));
    }
    legend = legend.child(t!("overview.heatmap_more"));

    div()
        .w_full()
        .p_4()
        .rounded_xl()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child(t!("overview.heatmap")),
                )
                .child(legend),
        )
        .child(
            v_flex()
                .w_full()
                .items_center()
                .pt_3()
                .child(v_flex().child(week_row).child(div().pt_2().child(grid))),
        )
        .into_any_element()
}

fn heatmap_level(value: u64, max_value: u64) -> usize {
    if value == 0 {
        return 0;
    }
    let ratio = value as f64 / max_value.max(1) as f64;
    if ratio <= 0.05 {
        1
    } else if ratio <= 0.2 {
        2
    } else if ratio <= 0.5 {
        3
    } else {
        4
    }
}

pub(crate) fn heatmap_level_color(level: usize, p: Palette) -> gpui::Hsla {
    match level {
        0 => p.muted,
        1 => p.link.opacity(0.22),
        2 => p.link.opacity(0.42),
        3 => p.link.opacity(0.68),
        _ => p.link,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DailyTrendGranularity {
    Day,
    Week,
    Month,
}

#[derive(Clone, Debug, PartialEq)]
struct TrendBucket {
    axis_label: String,
    tooltip_label: String,
    total_tokens: u64,
    estimated_cost_usd: Option<f64>,
}

struct DailyTrendSeries {
    granularity: DailyTrendGranularity,
    buckets: Vec<TrendBucket>,
}

fn add_optional_cost(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a + b),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Keeps multi-month / all-time ranges readable while guaranteeing that the
/// x-axis endpoints, peak pill, and bar tooltips all describe the exact same
/// series (no hidden truncation).
fn build_daily_trend_series(daily: &[llmeter_storage::DailyUsage]) -> DailyTrendSeries {
    if daily.len() <= 31 {
        return DailyTrendSeries {
            granularity: DailyTrendGranularity::Day,
            buckets: daily
                .iter()
                .map(|day| TrendBucket {
                    axis_label: day.day.clone(),
                    tooltip_label: day.day.clone(),
                    total_tokens: day.total_tokens,
                    estimated_cost_usd: day.estimated_cost_usd,
                })
                .collect(),
        };
    }

    let parsed: Vec<(NaiveDate, &llmeter_storage::DailyUsage)> = daily
        .iter()
        .filter_map(|day| {
            NaiveDate::parse_from_str(&day.day, "%Y-%m-%d")
                .ok()
                .map(|date| (date, day))
        })
        .collect();
    let (Some((first_date, _)), Some((last_date, _))) = (parsed.first(), parsed.last()) else {
        return DailyTrendSeries {
            granularity: DailyTrendGranularity::Day,
            buckets: daily
                .iter()
                .map(|day| TrendBucket {
                    axis_label: day.day.clone(),
                    tooltip_label: day.day.clone(),
                    total_tokens: day.total_tokens,
                    estimated_cost_usd: day.estimated_cost_usd,
                })
                .collect(),
        };
    };

    let span_days = (*last_date - *first_date).num_days() + 1;
    if span_days <= 210 {
        let first_week =
            *first_date - Duration::days(i64::from(first_date.weekday().num_days_from_monday()));
        let last_week =
            *last_date - Duration::days(i64::from(last_date.weekday().num_days_from_monday()));
        let week_count = ((last_week - first_week).num_days() / 7 + 1).max(1) as usize;
        let mut buckets: Vec<TrendBucket> = (0..week_count)
            .map(|index| {
                let start = first_week + Duration::weeks(index as i64);
                let end = start + Duration::days(6);
                let axis_label = start.format("%Y-%m-%d").to_string();
                let tooltip_label = if start.year() == end.year() {
                    format!("{} ~ {}", start.format("%Y-%m-%d"), end.format("%m-%d"))
                } else {
                    format!("{} ~ {}", start.format("%Y-%m-%d"), end.format("%Y-%m-%d"))
                };
                TrendBucket {
                    axis_label,
                    tooltip_label,
                    total_tokens: 0,
                    estimated_cost_usd: None,
                }
            })
            .collect();
        for (date, day) in parsed {
            let week_start =
                date - Duration::days(i64::from(date.weekday().num_days_from_monday()));
            let index = ((week_start - first_week).num_days() / 7) as usize;
            if let Some(bucket) = buckets.get_mut(index) {
                bucket.total_tokens = bucket.total_tokens.saturating_add(day.total_tokens);
                bucket.estimated_cost_usd =
                    add_optional_cost(bucket.estimated_cost_usd, day.estimated_cost_usd);
            }
        }
        return DailyTrendSeries {
            granularity: DailyTrendGranularity::Week,
            buckets,
        };
    }

    let first_ym = first_date.year() * 12 + first_date.month0() as i32;
    let last_ym = last_date.year() * 12 + last_date.month0() as i32;
    let month_count = (last_ym - first_ym + 1).max(1) as usize;
    let mut buckets: Vec<TrendBucket> = (0..month_count)
        .map(|offset| {
            let ym = first_ym + offset as i32;
            let year = ym.div_euclid(12);
            let month = ym.rem_euclid(12) + 1;
            let label = format!("{year:04}-{month:02}");
            TrendBucket {
                axis_label: label.clone(),
                tooltip_label: label,
                total_tokens: 0,
                estimated_cost_usd: None,
            }
        })
        .collect();
    for (date, day) in parsed {
        let ym = date.year() * 12 + date.month0() as i32;
        let index = (ym - first_ym) as usize;
        if let Some(bucket) = buckets.get_mut(index) {
            bucket.total_tokens = bucket.total_tokens.saturating_add(day.total_tokens);
            bucket.estimated_cost_usd =
                add_optional_cost(bucket.estimated_cost_usd, day.estimated_cost_usd);
        }
    }
    DailyTrendSeries {
        granularity: DailyTrendGranularity::Month,
        buckets,
    }
}

fn trend(buckets: &[TrendBucket], view: &LLMeterView, p: Palette) -> gpui::AnyElement {
    if buckets.is_empty() {
        return div()
            .size_full()
            .child(empty_state(t!("overview.no_daily").to_string(), p))
            .into_any_element();
    }
    let max = buckets
        .iter()
        .map(|bucket| bucket.total_tokens)
        .max()
        .unwrap_or(0);
    let scale_max = max.max(1);
    let dense = buckets.len() > 36;
    let mut chart = div()
        .debug_selector(|| "trend-chart".into())
        .relative()
        .flex()
        .items_end()
        .gap(if dense { px(2.0) } else { px(4.0) })
        .flex_1()
        .min_h(px(136.0))
        .w_full()
        .border_b_1()
        .border_color(p.border)
        .child(
            div().absolute().inset_0().child(
                div()
                    .w_full()
                    .h(relative(0.5))
                    .border_t_1()
                    .border_b_1()
                    .border_color(p.border.opacity(0.35)),
            ),
        );
    for (index, bucket) in buckets.iter().enumerate() {
        let active = bucket.total_tokens > 0;
        let ratio =
            (bucket.total_tokens as f32 / scale_max as f32).max(if active { 0.04 } else { 0.01 });
        let tooltip_text = trend_tooltip_text(bucket, view);
        chart = chart.child(
            div()
                .id(("trend-bar", index))
                .debug_selector(move || format!("trend-bar-{index}"))
                .flex_1()
                .min_w(if dense { px(2.0) } else { px(4.0) })
                .max_w(px(28.0))
                .h(relative(ratio))
                .min_h(px(2.0))
                .rounded_t_md()
                .bg(if active {
                    p.link.opacity(0.82)
                } else {
                    p.muted
                })
                .hover(move |style| style.bg(if active { p.link } else { p.link.opacity(0.45) }))
                .tooltip(move |_, cx| cx.new(|_| TrendTooltip(tooltip_text.clone())).into()),
        );
    }
    let first = buckets.first().expect("buckets is not empty");
    let last = buckets.last().expect("buckets is not empty");
    let axis_right = if first.axis_label == last.axis_label {
        let mut summary = format_tokens(first.total_tokens);
        if let Some(cost) = first.estimated_cost_usd {
            summary.push_str(&format!(" · {}", view.format_amount(cost)));
        }
        summary
    } else {
        last.axis_label.clone()
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .gap_2()
        .child(chart)
        .child(
            div()
                .flex()
                .justify_between()
                .text_xs()
                .text_color(p.muted_foreground)
                .child(first.axis_label.clone())
                .child(axis_right),
        )
        .into_any_element()
}

const HALF_HOUR_SLOTS: usize = 48;

fn expand_half_hour_slots(slots: &[HalfHourUsage]) -> [HalfHourUsage; HALF_HOUR_SLOTS] {
    let mut buckets = std::array::from_fn(|index| HalfHourUsage {
        slot: index as u8,
        total_tokens: 0,
        estimated_cost_usd: None,
    });
    for entry in slots {
        let index = usize::from(entry.slot);
        if let Some(bucket) = buckets.get_mut(index) {
            bucket.total_tokens = bucket.total_tokens.saturating_add(entry.total_tokens);
            bucket.estimated_cost_usd = match (bucket.estimated_cost_usd, entry.estimated_cost_usd)
            {
                (Some(left), Some(right)) => Some(left + right),
                (Some(left), None) => Some(left),
                (None, Some(right)) => Some(right),
                (None, None) => None,
            };
        }
    }
    buckets
}

fn half_hour_slot_label(slot: u8) -> String {
    let index = u32::from(slot.min((HALF_HOUR_SLOTS - 1) as u8));
    let start_hour = index / 2;
    let start_min = (index % 2) * 30;
    let end_index = index + 1;
    let end_hour = end_index / 2;
    let end_min = (end_index % 2) * 30;
    format!("{start_hour:02}:{start_min:02}-{end_hour:02}:{end_min:02}")
}

fn half_hour_trend(slots: &[HalfHourUsage], view: &LLMeterView, p: Palette) -> gpui::AnyElement {
    let buckets = expand_half_hour_slots(slots);
    let max = buckets
        .iter()
        .map(|slot| slot.total_tokens)
        .max()
        .unwrap_or(0);
    let scale_max = max.max(1);
    let mut chart = div()
        .debug_selector(|| "trend-chart".into())
        .relative()
        .flex()
        .items_end()
        .gap(px(2.0))
        .flex_1()
        .min_h(px(136.0))
        .w_full()
        .border_b_1()
        .border_color(p.border)
        .child(
            div().absolute().inset_0().child(
                div()
                    .w_full()
                    .h(relative(0.5))
                    .border_t_1()
                    .border_b_1()
                    .border_color(p.border.opacity(0.35)),
            ),
        );
    for (index, bucket) in buckets.iter().enumerate() {
        let active = bucket.total_tokens > 0;
        let ratio =
            (bucket.total_tokens as f32 / scale_max as f32).max(if active { 0.04 } else { 0.01 });
        let tooltip_text = half_hour_tooltip_text(bucket, view);
        chart = chart.child(
            div()
                .id(("trend-bar", index))
                .debug_selector(move || format!("trend-bar-{index}"))
                .flex_1()
                .min_w(px(2.0))
                .h(relative(ratio))
                .min_h(px(2.0))
                .rounded_t_sm()
                .bg(if active {
                    p.link.opacity(0.82)
                } else {
                    p.muted
                })
                .hover(move |style| style.bg(if active { p.link } else { p.link.opacity(0.45) }))
                .tooltip(move |_, cx| cx.new(|_| TrendTooltip(tooltip_text.clone())).into()),
        );
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .gap_2()
        .child(chart)
        .child(
            div()
                .flex()
                .justify_between()
                .text_xs()
                .text_color(p.muted_foreground)
                .child("00:00")
                .child("06:00")
                .child("12:00")
                .child("18:00")
                .child("24:00"),
        )
        .into_any_element()
}

fn half_hour_tooltip_text(slot: &HalfHourUsage, view: &LLMeterView) -> String {
    let label = half_hour_slot_label(slot.slot);
    let tokens = format_tokens(slot.total_tokens);
    let mut text = t!(
        "overview.trend_tooltip",
        label = label.as_str(),
        tokens = tokens.as_str()
    )
    .to_string();
    if let Some(cost) = slot.estimated_cost_usd {
        text.push_str(&format!(" · {}", view.format_amount(cost)));
    }
    text
}

fn trend_tooltip_text(bucket: &TrendBucket, view: &LLMeterView) -> String {
    let tokens = format_tokens(bucket.total_tokens);
    let mut text = t!(
        "overview.trend_tooltip",
        label = bucket.tooltip_label.as_str(),
        tokens = tokens.as_str()
    )
    .to_string();
    if let Some(cost) = bucket.estimated_cost_usd {
        text.push_str(&format!(" · {}", view.format_amount(cost)));
    }
    text
}

struct TrendTooltip(String);

impl Render for TrendTooltip {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .px_2()
            .py_1()
            .text_xs()
            .child(self.0.clone())
    }
}

struct HeatmapTooltip {
    date: String,
    level: usize,
    total_tokens: u64,
    models: Vec<(String, u64)>,
}

impl Render for HeatmapTooltip {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let total_tokens = self.total_tokens.max(1);
        let mut model_rows = div().flex().flex_col().gap_3();
        for (model, tokens) in self.models.iter().take(5) {
            let ratio = (*tokens as f32 / total_tokens as f32).min(1.0);
            let percentage = (*tokens as f64 / total_tokens as f64 * 100.0).round() as u64;
            model_rows = model_rows.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(model.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(format!(
                                        "{} · {}%",
                                        format_heatmap_tokens(*tokens),
                                        percentage
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .h(px(6.0))
                            .w_full()
                            .overflow_hidden()
                            .rounded_full()
                            .bg(theme.muted)
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(ratio))
                                    .rounded_full()
                                    .bg(theme.link),
                            ),
                    ),
            );
        }
        if self.models.is_empty() {
            model_rows = model_rows.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t!("overview.heatmap_no_models")),
            );
        }

        div()
            .w(px(280.0))
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .px_4()
            .py_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(self.date.clone()),
                    )
                    .child(
                        div()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.link.opacity(0.3))
                            .bg(theme.link.opacity(0.1))
                            .px_2()
                            .py_0p5()
                            .text_xs()
                            .whitespace_nowrap()
                            .text_color(theme.link)
                            .child(t!("overview.heatmap_level", level = self.level)),
                    ),
            )
            .child(
                div()
                    .pt_2()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::BOLD)
                            .line_height(relative(1.0))
                            .child(format_heatmap_tokens(self.total_tokens)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(t!("overview.heatmap_token_unit")),
                    ),
            )
            .child(
                div()
                    .mt_3()
                    .pt_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .pb_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(t!("overview.heatmap_models")),
                    )
                    .child(model_rows),
            )
    }
}

fn empty_state(text: String, p: Palette) -> impl IntoElement {
    div().text_sm().text_color(p.muted_foreground).child(text)
}

fn format_full_number(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, character) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(character);
    }
    grouped.chars().rev().collect()
}

fn format_tokens(value: u64) -> String {
    if value >= 1_000_000_000 {
        format!("{:.2}B", value as f64 / 1_000_000_000.0)
    } else if value >= 1_000_000 {
        format!("{:.2}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}K", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

fn format_heatmap_tokens(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}K", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, NaiveDate};

    use super::{
        DailyTrendGranularity, HALF_HOUR_SLOTS, HEATMAP_CELL, HEATMAP_GAP, HEATMAP_WEEKS,
        aggregate_model_usage, build_daily_trend_series, cache_hit_rate, expand_half_hour_slots,
        format_detail_percentage, half_hour_slot_label, heatmap_hit_index, provider_card_columns,
        total_prompt_input, visible_model_usage,
    };
    use gpui::{Bounds, point, px, size};
    use llmeter_core::Provider;
    use llmeter_storage::ModelUsage;

    fn grid_bounds() -> Bounds<gpui::Pixels> {
        let width = HEATMAP_WEEKS as f32 * HEATMAP_CELL + (HEATMAP_WEEKS - 1) as f32 * HEATMAP_GAP;
        let height = 7.0 * HEATMAP_CELL + 6.0 * HEATMAP_GAP;
        Bounds {
            origin: point(px(10.0), px(20.0)),
            size: size(px(width), px(height)),
        }
    }

    #[test]
    fn provider_card_columns_follow_container_breakpoints() {
        assert_eq!(provider_card_columns(0.0), 3);
        assert_eq!(provider_card_columns(159.0), 1);
        assert_eq!(provider_card_columns(332.0), 2);
        assert_eq!(provider_card_columns(504.0), 3);
        assert_eq!(provider_card_columns(676.0), 4);
        assert_eq!(provider_card_columns(1600.0), 4);
    }

    #[test]
    fn heatmap_hit_index_maps_cells_and_skips_gaps() {
        let bounds = grid_bounds();
        assert_eq!(
            heatmap_hit_index(
                point(px(10.0), px(20.0)),
                bounds,
                HEATMAP_CELL,
                HEATMAP_GAP,
                HEATMAP_WEEKS
            ),
            Some(0)
        );
        assert_eq!(
            heatmap_hit_index(
                point(px(21.0), px(31.0)),
                bounds,
                HEATMAP_CELL,
                HEATMAP_GAP,
                HEATMAP_WEEKS
            ),
            Some(0)
        );
        assert_eq!(
            heatmap_hit_index(
                point(px(23.0), px(20.0)),
                bounds,
                HEATMAP_CELL,
                HEATMAP_GAP,
                HEATMAP_WEEKS
            ),
            None
        );
        assert_eq!(
            heatmap_hit_index(
                point(px(25.0), px(20.0)),
                bounds,
                HEATMAP_CELL,
                HEATMAP_GAP,
                HEATMAP_WEEKS
            ),
            Some(7)
        );
        assert_eq!(
            heatmap_hit_index(
                point(px(9.0), px(20.0)),
                bounds,
                HEATMAP_CELL,
                HEATMAP_GAP,
                HEATMAP_WEEKS
            ),
            None
        );
    }

    #[test]
    fn cache_hit_rate_handles_usage_and_zero_input() {
        let codex_input = total_prompt_input(Provider::Codex, 388, 370, 0);
        assert_eq!(codex_input, 388);
        assert_eq!(cache_hit_rate(370, codex_input), 370.0 / 388.0 * 100.0);
        assert_eq!(
            format_detail_percentage(cache_hit_rate(370, codex_input)),
            "95.4%"
        );

        let pi_input = total_prompt_input(Provider::Pi, 100, 300, 20);
        assert_eq!(pi_input, 420);
        assert_eq!(cache_hit_rate(300, pi_input), 300.0 / 420.0 * 100.0);
        assert_eq!(cache_hit_rate(10, 0), 0.0);
        assert_eq!(format_detail_percentage(87.0), "87%");
    }

    #[test]
    fn all_model_usage_merges_names_across_providers_and_sorts_by_tokens() {
        let models = vec![
            ModelUsage {
                provider: Provider::Codex,
                model: "shared-model".into(),
                total_tokens: 100,
                estimated_cost_usd: Some(0.4),
            },
            ModelUsage {
                provider: Provider::Pi,
                model: "shared-model".into(),
                total_tokens: 50,
                estimated_cost_usd: Some(0.1),
            },
            ModelUsage {
                provider: Provider::Grok,
                model: "larger-model".into(),
                total_tokens: 200,
                estimated_cost_usd: None,
            },
            ModelUsage {
                provider: Provider::OpenCode,
                model: "zero-token-model".into(),
                total_tokens: 0,
                estimated_cost_usd: Some(0.0),
            },
        ];

        let aggregated = aggregate_model_usage(&models);
        assert_eq!(aggregated.len(), 2);
        assert_eq!(aggregated[0].model, "larger-model");
        assert_eq!(aggregated[0].total_tokens, 200);
        assert_eq!(aggregated[0].estimated_cost_usd, None);
        assert_eq!(aggregated[1].model, "shared-model");
        assert_eq!(aggregated[1].total_tokens, 150);
        assert_eq!(aggregated[1].estimated_cost_usd, Some(0.5));
    }

    #[test]
    fn model_usage_list_hides_zero_token_entries() {
        let models = vec![
            ModelUsage {
                provider: Provider::Codex,
                model: "gpt-6-astra".into(),
                total_tokens: 0,
                estimated_cost_usd: Some(0.0),
            },
            ModelUsage {
                provider: Provider::ZCode,
                model: "glm-5.3".into(),
                total_tokens: 36_820_000,
                estimated_cost_usd: Some(51.63),
            },
            ModelUsage {
                provider: Provider::Pi,
                model: "gpt-5.6-luna".into(),
                total_tokens: 20_000,
                estimated_cost_usd: Some(0.0),
            },
        ];

        let visible: Vec<&str> = visible_model_usage(&models)
            .map(|model| model.model.as_str())
            .collect();
        assert_eq!(visible, vec!["glm-5.3", "gpt-5.6-luna"]);
    }

    #[test]
    fn model_usage_list_hides_everything_when_no_tokens_recorded() {
        let models = vec![ModelUsage {
            provider: Provider::OpenCode,
            model: "glm-5.3".into(),
            total_tokens: 0,
            estimated_cost_usd: Some(0.0),
        }];
        assert_eq!(visible_model_usage(&models).count(), 0);
        assert_eq!(visible_model_usage(&[]).count(), 0);
    }

    #[test]
    fn half_hour_slots_expand_to_48_and_format_labels() {
        let expanded = expand_half_hour_slots(&[
            llmeter_storage::HalfHourUsage {
                slot: 0,
                total_tokens: 1_000,
                estimated_cost_usd: Some(0.1),
            },
            llmeter_storage::HalfHourUsage {
                slot: 47,
                total_tokens: 2_500,
                estimated_cost_usd: Some(0.25),
            },
        ]);
        assert_eq!(expanded.len(), HALF_HOUR_SLOTS);
        assert_eq!(expanded[0].total_tokens, 1_000);
        assert_eq!(expanded[24].total_tokens, 0);
        assert_eq!(expanded[47].total_tokens, 2_500);
        assert_eq!(half_hour_slot_label(0), "00:00-00:30");
        assert_eq!(half_hour_slot_label(1), "00:30-01:00");
        assert_eq!(half_hour_slot_label(29), "14:30-15:00");
        assert_eq!(half_hour_slot_label(47), "23:30-24:00");
    }

    #[test]
    fn daily_trend_series_buckets_long_histories_so_bars_and_axis_match() {
        let make_day = |date: NaiveDate, tokens: u64, cost: f64| llmeter_storage::DailyUsage {
            day: date.format("%Y-%m-%d").to_string(),
            total_tokens: tokens,
            estimated_cost_usd: Some(cost),
        };

        // <= 31 recorded days stays daily and preserves first/last exactly.
        let start_short = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let short: Vec<_> = (0..30)
            .map(|offset| make_day(start_short + Duration::days(offset), 100, 0.1))
            .collect();
        let short_series = build_daily_trend_series(&short);
        assert_eq!(short_series.granularity, DailyTrendGranularity::Day);
        assert_eq!(short_series.buckets.len(), 30);
        assert_eq!(
            short_series.buckets.first().unwrap().axis_label,
            "2026-11-01"
        );
        assert_eq!(
            short_series.buckets.last().unwrap().axis_label,
            "2026-11-30"
        );

        // 60 consecutive days (> 31 days, <= 210 day span) aggregates by week.
        let start_week = NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
        let medium: Vec<_> = (0..60)
            .map(|offset| make_day(start_week + Duration::days(offset), 100, 0.1))
            .collect();
        let medium_series = build_daily_trend_series(&medium);
        assert_eq!(medium_series.granularity, DailyTrendGranularity::Week);
        assert_eq!(medium_series.buckets[0].axis_label, "2026-08-31");
        assert_eq!(medium_series.buckets[0].total_tokens, 600); // Tue Sep 1 .. Sun Sep 6
        assert_eq!(
            medium_series
                .buckets
                .iter()
                .map(|b| b.total_tokens)
                .sum::<u64>(),
            6_000
        );

        // Multi-month all-time history (> 210 day span) aggregates by month and
        // starts on the true first recorded month rather than truncating to 30 days.
        let mut long = vec![make_day(
            NaiveDate::from_ymd_opt(2025, 9, 15).unwrap(),
            500,
            0.5,
        )];
        let recent_start = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        for offset in 0..42 {
            long.push(make_day(recent_start + Duration::days(offset), 100, 0.1));
        }
        let long_series = build_daily_trend_series(&long);
        assert_eq!(long_series.granularity, DailyTrendGranularity::Month);
        assert_eq!(long_series.buckets.len(), 15); // 2025-09 .. 2026-11
        assert_eq!(long_series.buckets[0].axis_label, "2025-09");
        assert_eq!(long_series.buckets[0].tooltip_label, "2025-09");
        assert_eq!(long_series.buckets[0].total_tokens, 500);
        assert_eq!(long_series.buckets[1].axis_label, "2025-10");
        assert_eq!(long_series.buckets[1].total_tokens, 0);
        assert_eq!(long_series.buckets.last().unwrap().axis_label, "2026-11");
    }
}
