//! Process-wide shell behind the windows.
//!
//! The app stays resident in the menu bar after the last window closes, so
//! the pieces that must outlive a window live here: the collector background
//! thread, the shared [`LimitStore`], the status item, the popover panel
//! under it and the logic that recreates the main window (which holds
//! window-bound state and is therefore rebuilt for every new window).

use std::time::Duration;

use chrono::{Local, Utc};
use gpui::{
    App, AppContext, Bounds, Context, Entity, Global, Styled, Subscription, Task, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, point, px,
    size,
};
use gpui_component::{ActiveTheme, Root, TitleBar};
use llmeter_collector::Collector;
use llmeter_storage::{Database, UsageRepository};

use crate::{
    app::LLMeterView,
    currency::{CURRENCY_SETTING, DisplayCurrency},
    limit_store::LimitStore,
    menu_bar::{MenuBar, MenuCommand, PanelAnchor, StatusLine},
    panel::{MenuBarPanel, PANEL_HEIGHT, PANEL_WIDTH, PanelData},
    single_instance::Instance,
    state::local_midnight,
    views::dashboard::DashboardPage,
};

/// Setting key for the menu bar switch (`"true"` / `"false"`, default on).
pub(crate) const MENU_BAR_SETTING: &str = "menu_bar";

/// How often the resident shell recomputes today's total for the status item
/// while no window is open.
const RESIDENT_TICK: Duration = Duration::from_secs(60);

/// How often the shell checks whether another process asked for the window.
const INSTANCE_TICK: Duration = Duration::from_millis(250);

/// Notification tags raised by the limit store all start with this.
const LIMIT_ALERT_TAG_PREFIX: &str = "limit-";

/// Reads a boolean setting that defaults to on until explicitly disabled.
pub(crate) fn setting_flag(database: &Database, key: &str) -> bool {
    database
        .get_setting(key)
        .ok()
        .flatten()
        .is_none_or(|value| matches!(value.trim(), "1" | "true"))
}

/// Entry point for the native status item, which fires outside any GPUI
/// borrow.
pub(crate) fn handle_menu_command(command: MenuCommand, cx: &mut App) {
    let Some(shell) = cx
        .try_global::<AppShellGlobal>()
        .map(|shell| shell.0.clone())
    else {
        return;
    };
    shell.update(cx, |shell, cx| match command {
        MenuCommand::TogglePanel => shell.toggle_panel(cx),
    });
}

/// Closes the panel (when open) and shows the main window on `page`. Called
/// from the panel's own controls, which defer it until the click handler is
/// done with the window.
pub(crate) fn open_dashboard(page: Option<DashboardPage>, _window: &mut Window, cx: &mut App) {
    let Some(shell) = cx
        .try_global::<AppShellGlobal>()
        .map(|shell| shell.0.clone())
    else {
        return;
    };
    shell.update(cx, |shell, cx| {
        shell.close_panel(cx);
        shell.open_window(page, cx);
    });
}

/// Reloads the panel's usage data (after a refresh click).
pub(crate) fn refresh_panel(cx: &mut App) {
    let Some(shell) = cx
        .try_global::<AppShellGlobal>()
        .map(|shell| shell.0.clone())
    else {
        return;
    };
    shell.update(cx, |shell, cx| shell.load_panel_data(cx));
}

pub(crate) struct AppShellGlobal(pub(crate) Entity<AppShell>);

impl Global for AppShellGlobal {}

pub struct AppShell {
    collector: Collector,
    limits: Entity<LimitStore>,
    menu_bar: MenuBar,
    menu_bar_enabled: bool,
    content: StatusLine,
    panel: Option<WindowHandle<MenuBarPanel>>,
    // Dropping the lock releases the data directory for the next process.
    _instance: Option<Instance>,
    _window_closed: Subscription,
    _resident_task: Task<()>,
    _instance_task: Task<()>,
}

impl AppShell {
    /// Starts the process-wide services. Call once from `main`.
    pub(crate) fn init(cx: &mut App, collector: Collector, instance: Option<Instance>) {
        cx.set_app_identity("io.github.langliu.llmeter", "LLMeter");
        if !cfg!(test) {
            collector.start_background();
        }
        let database = collector.engine().database().clone();
        let menu_bar_enabled = setting_flag(&database, MENU_BAR_SETTING);
        // The store reads both switches itself; the shell only needs the
        // menu bar one for the status item.
        let limits = cx.new(|cx| LimitStore::new(database, cx));
        let menu_bar = MenuBar::new(cx, menu_bar_enabled);

        let _window_closed = cx.on_window_closed(|cx, _window| {
            let Some(shell) = cx
                .try_global::<AppShellGlobal>()
                .map(|shell| shell.0.clone())
            else {
                return;
            };
            shell.update(cx, |shell, cx| shell.window_closed(cx));
        });
        // Activating a limit alert notification opens the Limits page.
        cx.on_system_notification_response(|response, cx| {
            if !response.tag.starts_with(LIMIT_ALERT_TAG_PREFIX) {
                return;
            }
            let Some(shell) = cx
                .try_global::<AppShellGlobal>()
                .map(|shell| shell.0.clone())
            else {
                return;
            };
            shell.update(cx, |shell, cx| {
                shell.open_window(Some(DashboardPage::Limits), cx)
            });
        });

        let shell = cx.new(|cx| {
            let _resident_task = Self::spawn_resident_timer(cx);
            let _instance_task = Self::spawn_instance_listener(cx);
            Self {
                collector,
                limits,
                menu_bar,
                menu_bar_enabled,
                content: StatusLine::default(),
                panel: None,
                _instance: instance,
                _window_closed,
                _resident_task,
                _instance_task,
            }
        });
        shell.update(cx, |shell, cx| shell.refresh_today(cx));
        cx.set_global(AppShellGlobal(shell));
    }

    /// Answers other processes that asked for the window while this one is
    /// resident.
    fn spawn_instance_listener(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(INSTANCE_TICK).await;
                if this
                    .update(cx, |shell, cx| {
                        if shell.instance_requests() > 0 {
                            shell.open_window(None, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn instance_requests(&self) -> usize {
        self._instance.as_ref().map_or(0, Instance::poll)
    }

    /// Dock icon click (`on_reopen`): bring the window back if it was closed.
    pub(crate) fn reopen(cx: &mut App) {
        if let Some(shell) = cx
            .try_global::<AppShellGlobal>()
            .map(|shell| shell.0.clone())
        {
            shell.update(cx, |shell, cx| shell.open_window(None, cx));
        }
    }

    /// Shows the existing window (navigating it to `page`) or builds a fresh
    /// one; the view is window-bound so it cannot be reused across windows.
    pub(crate) fn open_window(&mut self, page: Option<DashboardPage>, cx: &mut Context<Self>) {
        for handle in cx.windows() {
            let view = handle
                .update(cx, |_, window, _| window.root::<LLMeterView>())
                .ok()
                .flatten()
                .flatten();
            if let Some(view) = view {
                if let Some(page) = page {
                    view.update(cx, |view, cx| view.navigate(page, cx));
                }
                cx.activate(true);
                return;
            }
        }
        let collector = self.collector.clone();
        let limits = self.limits.clone();
        cx.spawn(async move |this, cx| {
            let bounds = cx.update(|cx| Bounds::centered(None, size(px(1180.0), px(760.0)), cx));
            let view = cx
                .update(|cx| {
                    let slot: std::rc::Rc<std::cell::RefCell<Option<Entity<LLMeterView>>>> =
                        Default::default();
                    let created = slot.clone();
                    cx.open_window(window_options(bounds), |window, cx| {
                        window.set_window_title("LLMeter");
                        window.set_background_appearance(WindowBackgroundAppearance::Opaque);
                        let view = cx.new(|cx| {
                            LLMeterView::new(collector.clone(), limits.clone(), window, cx)
                        });
                        *created.borrow_mut() = Some(view.clone());
                        cx.new(|cx| Root::new(view, window, cx).bg(cx.theme().background))
                    })?;
                    Ok::<_, anyhow::Error>(slot.borrow_mut().take())
                })?
                .ok_or_else(|| anyhow::anyhow!("window closed before its view was built"))?;
            if let Some(page) = page {
                view.update(cx, |view, cx| view.navigate(page, cx));
            }
            let _ = this.update(cx, |_, cx| cx.activate(true));
            anyhow::Ok(())
        })
        .detach();
    }

    pub(crate) fn set_menu_bar_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.menu_bar_enabled = enabled;
        self.menu_bar.set_enabled(enabled);
        cx.notify();
    }

    /// Shows the panel under the status item, or closes it when it is open.
    pub(crate) fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        if self.panel.take().is_some_and(|handle| {
            handle
                .update(cx, |_, window, _| window.remove_window())
                .is_ok()
        }) {
            return;
        }
        self.open_panel(cx);
    }

    fn close_panel(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.panel.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    fn open_panel(&mut self, cx: &mut Context<Self>) {
        let anchor = self.menu_bar.anchor().unwrap_or_else(|| {
            let visible = cx
                .primary_display()
                .map(|display| display.visible_bounds())
                .unwrap_or_else(|| Bounds {
                    origin: point(px(0.0), px(24.0)),
                    size: size(px(1200.0), px(800.0)),
                });
            PanelAnchor {
                display: gpui::DisplayId::new(0),
                x: f32::from(visible.origin.x + visible.size.width / 2.0),
                top: f32::from(visible.origin.y),
                visible_left: f32::from(visible.origin.x),
                visible_width: f32::from(visible.size.width),
                visible_height: f32::from(visible.size.height),
            }
        });
        let (x, arrow_x) = anchor.place(PANEL_WIDTH, 8.0);
        let height = anchor.height(PANEL_HEIGHT, 8.0);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(x), px(anchor.top + 2.0)),
                size: size(px(PANEL_WIDTH), px(height)),
            })),
            titlebar: None,
            focus: true,
            show: true,
            kind: WindowKind::PopUp,
            display_id: Some(anchor.display),
            window_background: WindowBackgroundAppearance::Transparent,
            is_movable: false,
            window_min_size: None,
            ..Default::default()
        };
        let limits = self.limits.clone();
        let database = self.collector.engine().database().clone();
        let currency =
            DisplayCurrency::from_setting(database.get_setting(CURRENCY_SETTING).ok().flatten());
        let rates = llmeter_collector::fx::load_cached_exchange_rates(
            llmeter_collector::hooks::data_dir().join("cache"),
        );
        let handle = cx.open_window(options, move |window, cx| {
            cx.new(|cx| MenuBarPanel::new(limits.clone(), arrow_x, currency, rates, window, cx))
        });
        match handle {
            Ok(handle) => {
                self.panel = Some(handle);
                self.load_panel_data(cx);
            }
            Err(error) => tracing::warn!("menu bar: panel window failed: {error}"),
        }
    }

    /// Loads the panel's usage data off the main thread and hands it to the
    /// open panel; a panel opened later loads its own.
    fn load_panel_data(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.panel else {
            return;
        };
        let repository = UsageRepository::new(self.collector.engine().database().clone());
        let query = cx.background_spawn(async move { PanelData::load(&repository) });
        cx.spawn(async move |_, cx| match query.await {
            Ok(data) => {
                let _ = handle.update(cx, |panel, _, cx| panel.apply_data(data, cx));
            }
            Err(error) => {
                tracing::warn!("menu bar: panel data failed: {error}");
                let _ = handle.update(cx, |panel, _, cx| panel.set_loading(false, cx));
            }
        })
        .detach();
    }

    /// macOS keeps the app alive after the last window closes; the Dock icon
    /// (`reopen`) or the status item brings the window back.
    fn window_closed(&mut self, cx: &mut Context<Self>) {
        // Another window may still be showing the Limits page (the panel
        // closing must not stop that page from refreshing).
        let limits_visible = cx.windows().into_iter().any(|handle| {
            handle
                .update(cx, |_, window, cx| {
                    window
                        .root::<LLMeterView>()
                        .flatten()
                        .is_some_and(|view| view.read(cx).active_page == DashboardPage::Limits)
                })
                .unwrap_or(false)
        });
        self.limits
            .update(cx, |store, cx| store.set_page_visible(limits_visible, cx));
        self.refresh_today(cx);
    }

    /// Recomputes today's numbers off the main thread for the status item.
    fn refresh_today(&mut self, cx: &mut Context<Self>) {
        let database = self.collector.engine().database().clone();
        let repository = UsageRepository::new(database.clone());
        let start = local_midnight(Local::now().date_naive());
        let end = Utc::now() + chrono::Duration::seconds(1);
        let query = cx.background_spawn(async move {
            let today = repository.get_overview(start, end).unwrap_or_default();
            let cost = today.estimated_cost_usd.map(|usd| {
                let currency = DisplayCurrency::from_setting(
                    database.get_setting(CURRENCY_SETTING).ok().flatten(),
                );
                let rates = llmeter_collector::fx::load_cached_exchange_rates(
                    llmeter_collector::hooks::data_dir().join("cache"),
                );
                crate::currency::format_amount(usd, currency, &rates)
            });
            StatusLine::new(today.total_tokens, cost)
        });
        cx.spawn(async move |this, cx| {
            let status = query.await;
            let _ = this.update(cx, |shell, _| shell.set_status(status));
        })
        .detach();
    }

    /// Replaces everything the status item shows.
    fn set_status(&mut self, status: StatusLine) {
        self.content = status;
        self.push_content();
    }

    fn push_content(&mut self) {
        self.menu_bar.set_content(self.content.clone());
    }

    /// Keeps the status item current; the per-agent block is only known to
    /// this query, so it runs whether or not a window is open.
    fn spawn_resident_timer(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(RESIDENT_TICK).await;
                if this
                    .update(cx, |shell, cx| shell.refresh_today(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }
}

fn window_options(bounds: Bounds<gpui::Pixels>) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitleBar::title_bar_options()),
        window_background: WindowBackgroundAppearance::Opaque,
        window_min_size: Some(size(px(980.0), px(640.0))),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{
        limit_store::LIMIT_ALERTS_SETTING,
        single_instance::{Acquire, Instance, notify_owner},
    };

    #[test]
    fn feature_switches_default_on_and_accept_common_truthy_values() {
        let database = Database::open_in_memory().expect("in-memory database");
        assert!(setting_flag(&database, MENU_BAR_SETTING));
        assert!(setting_flag(&database, LIMIT_ALERTS_SETTING));
        database.set_setting(MENU_BAR_SETTING, "false").unwrap();
        assert!(!setting_flag(&database, MENU_BAR_SETTING));
        assert!(setting_flag(&database, LIMIT_ALERTS_SETTING));
        database.set_setting(MENU_BAR_SETTING, "1").unwrap();
        assert!(setting_flag(&database, MENU_BAR_SETTING));
    }

    #[gpui::test]
    fn shell_tracks_menu_bar_switch_and_today_line(cx: &mut TestAppContext) {
        let database = Database::open_in_memory().expect("in-memory database");
        let collector = Collector::new(database);
        cx.update(|cx| AppShell::init(cx, collector, None));
        let shell = cx.update(|cx| cx.global::<AppShellGlobal>().0.clone());
        // Off the main thread (tests) the status item itself stays absent,
        // but the switch and the content model still track state.
        assert!(shell.read_with(cx, |shell, _| shell.menu_bar_enabled));
        shell.update(cx, |shell, cx| shell.set_menu_bar_enabled(false, cx));
        assert!(!shell.read_with(cx, |shell, _| shell.menu_bar_enabled));

        shell.update(cx, |shell, _| {
            shell.set_status(StatusLine::new(12_345, Some("$1.20".into())));
            assert_eq!(shell.content.tokens, "12.3K");
            assert_eq!(shell.content.cost.as_deref(), Some("$1.20"));
        });
    }

    #[gpui::test]
    fn request_from_a_second_launch_opens_the_window(cx: &mut TestAppContext) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let data_dir = std::env::temp_dir().join(format!(
            "llmeter-shell-instance-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        let socket = data_dir.join("llmeter.sock");
        let instance = match Instance::acquire(&data_dir).unwrap() {
            Acquire::Owner(instance) => instance,
            Acquire::AlreadyRunning => panic!("nothing else is running"),
        };

        let collector = Collector::new(Database::open_in_memory().unwrap());
        cx.update(gpui_component::init);
        cx.update(|cx| AppShell::init(cx, collector, Some(instance)));
        assert_eq!(cx.update(|cx| cx.windows().len()), 0);

        assert!(notify_owner(&socket));
        cx.executor().advance_clock(INSTANCE_TICK * 2);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        std::fs::remove_dir_all(&data_dir).ok();
    }

    use gpui::TestAppContext;
}
