//! Menu bar integration: a macOS status item showing today's tokens and cost,
//! each with a small caption under the number, preceded by the app icon.
//! Clicking it opens the popover panel ([`crate::panel`]); its position is
//! anchored to the item.
//!
//! [`StatusLine`] is a pure model so the text can be unit tested; the AppKit
//! binding lives in [`platform`]. Clicks are routed back into GPUI by
//! [`MenuCommand`] because AppKit runs it outside any GPUI borrow.

use crate::views::limits::window_label;

/// Action the status item triggers. It runs on GPUI's foreground executor
/// because AppKit calls it outside any GPUI borrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuCommand {
    /// Show the panel under the item, or hide it when it is already open.
    TogglePanel,
}

/// What the status bar item shows: today's tokens and cost.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatusLine {
    /// Today's tokens across every provider, compact like `49.07M`.
    pub tokens: String,
    /// Today's estimated cost in the display currency.
    pub cost: Option<String>,
}

impl StatusLine {
    pub(crate) fn new(today_tokens: u64, cost: Option<String>) -> Self {
        Self {
            tokens: compact_tokens(today_tokens),
            cost,
        }
    }
}

/// Compact token formatting shared with the dashboard: `12.3K`, `49.07M`,
/// `1.20B`.
pub(crate) fn compact_tokens(value: u64) -> String {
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

/// Short window names for the panel; falls back to the full page label.
pub(crate) fn compact_window_label(key: &str) -> String {
    match key {
        "five_hour" | "cl_five_hour" | "gemini_five_hour" => match key {
            "cl_five_hour" => "CL 5h".to_string(),
            "gemini_five_hour" => "Gemini 5h".to_string(),
            _ => "5h".to_string(),
        },
        "seven_day" | "cl_seven_day" | "gemini_seven_day" => match key {
            "cl_seven_day" => "CL 7d".to_string(),
            "gemini_seven_day" => "Gemini 7d".to_string(),
            _ => "7d".to_string(),
        },
        "zcode_mcp_credits" => "MCP".to_string(),
        other => window_label(other),
    }
}

/// Where the panel opens: the screen of the clicked status item, the click
/// position, and the screen's usable area, all in points. `x` and `top` are
/// distances from the left and top edges of the screen, which is also how
/// GPUI positions windows.
/// Lower bound for the panel when the screen is too short to fit it.
pub(crate) const MIN_PANEL_HEIGHT: f32 = 320.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PanelAnchor {
    pub display: gpui::DisplayId,
    /// Horizontal position of the click, from the left edge of the screen.
    pub x: f32,
    /// Top of the usable area (just below the menu bar).
    pub top: f32,
    /// Left edge of the usable area, from the left edge of the screen.
    pub visible_left: f32,
    pub visible_width: f32,
    /// Height of the usable area, from `top` to the bottom of the screen.
    pub visible_height: f32,
}

impl PanelAnchor {
    /// Horizontal origin for a panel of `width` points centered on the click,
    /// kept inside the usable area. Returns the origin and where the arrow
    /// points inside the panel.
    pub(crate) fn place(&self, width: f32, margin: f32) -> (f32, f32) {
        let left = self.visible_left + margin;
        let right = (self.visible_left + self.visible_width - margin - width).max(left);
        let origin = (self.x - width / 2.0).clamp(left, right);
        let arrow = (self.x - origin).clamp(24.0, width - 24.0);
        (origin, arrow)
    }

    /// Panel height: what the content wants, capped by the room below the
    /// menu bar so the panel never runs off the bottom of the screen.
    pub(crate) fn height(&self, wanted: f32, margin: f32) -> f32 {
        wanted.min((self.visible_height - self.top - margin).max(MIN_PANEL_HEIGHT))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use gpui::AsyncApp;
    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2::{
        AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
    };
    use objc2_app_kit::{
        NSColor, NSFont, NSImage, NSImageView, NSLayoutAttribute, NSStackView, NSStatusBar,
        NSStatusItem, NSTextField, NSUserInterfaceLayoutOrientation, NSVariableStatusItemLength,
        NSView,
    };
    use objc2_foundation::{NSArray, NSData, NSEdgeInsets, NSPoint, NSRect, NSSize, NSString};
    use rust_i18n::t;

    use super::{MenuCommand, StatusLine};

    struct TargetIvars {
        async_app: AsyncApp,
    }

    define_class!(
        // Receives the status item's button action.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "LLMeterMenuBarTarget"]
        #[ivars = TargetIvars]
        struct Target;

        impl Target {
            // Actions always receive the sender as their only argument.
            #[unsafe(method(togglePanel:))]
            fn toggle_panel(&self, _sender: &objc2_app_kit::NSStatusBarButton) {
                self.dispatch(MenuCommand::TogglePanel);
            }
        }
    );

    impl Target {
        fn new(mtm: MainThreadMarker, async_app: AsyncApp) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(TargetIvars { async_app });
            unsafe { msg_send![super(this), init] }
        }

        /// Actions fire outside any GPUI borrow. Hand them to a foreground
        /// task so the `App` is only ever touched from GPUI's own executor.
        fn dispatch(&self, command: MenuCommand) {
            let executor = self.ivars().async_app.foreground_executor().clone();
            let cx = self.ivars().async_app.clone();
            executor
                .spawn(async move {
                    cx.update(|cx| crate::shell::handle_menu_command(command, cx));
                })
                .detach();
        }
    }

    define_class!(
        // Holds the status item's controls but never takes the click, so the
        // status bar button below it keeps its highlight and action.
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        #[name = "LLMeterStatusContainer"]
        #[ivars = StatusContainerIvars]
        struct StatusContainer;

        impl StatusContainer {
            #[unsafe(method_id(hitTest:))]
            fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
                None
            }

            #[unsafe(method(isOpaque))]
            fn is_opaque(&self) -> bool {
                false
            }
        }
    );

    /// Keeps a retain on the controls so they live as long as the item.
    struct StatusContainerIvars {
        fields: StatusFields,
    }

    impl StatusContainer {
        fn fields(&self) -> &StatusFields {
            &self.ivars().fields
        }

        fn new(mtm: MainThreadMarker, frame: NSRect, fields: StatusFields) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(StatusContainerIvars { fields });
            let view: Retained<Self> = unsafe { msg_send![super(this), init] };
            view.setFrame(frame);
            view
        }
    }

    /// Font weights as AppKit's `NSFontWeight` values.
    const WEIGHT_REGULAR: f64 = 0.0;
    const WEIGHT_BOLD: f64 = 0.4;
    /// Size of the app icon, in points.
    const ICON_SIZE: f64 = 18.0;

    /// The status item's controls, updated in place when the numbers change.
    struct StatusFields {
        stack: Retained<NSStackView>,
        tokens: Retained<NSTextField>,
        cost: Retained<NSTextField>,
    }

    impl StatusFields {
        fn new(mtm: MainThreadMarker) -> Self {
            let label_color = NSColor::labelColor();
            let caption_color = NSColor::secondaryLabelColor();
            let (tokens_block, tokens) = metric_block(
                "",
                &t!("menu_bar.tokens"),
                &label_color,
                &caption_color,
                mtm,
            );
            let (cost_block, cost) =
                metric_block("", &t!("menu_bar.cost"), &label_color, &caption_color, mtm);

            let icon = app_icon_view(mtm);
            let views: Vec<&NSView> = vec![&icon, &tokens_block, &cost_block];
            let stack = NSStackView::stackViewWithViews(&NSArray::from_slice(&views), mtm);
            stack.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
            stack.setAlignment(NSLayoutAttribute::CenterY);
            stack.setSpacing(7.0);
            stack.setEdgeInsets(NSEdgeInsets {
                top: 0.0,
                left: 6.0,
                bottom: 0.0,
                right: 6.0,
            });

            Self {
                stack,
                tokens,
                cost,
            }
        }

        fn update(&self, status: &StatusLine) {
            self.tokens
                .setStringValue(&NSString::from_str(&status.tokens));
            self.cost
                .setStringValue(&NSString::from_str(status.cost.as_deref().unwrap_or("")));
        }

        /// The width the status item needs for its current content.
        fn width(&self) -> f64 {
            self.stack.fittingSize().width
        }
    }

    /// A bold number over a small caption, as in the reference item.
    fn metric_block(
        value: &str,
        caption: &str,
        value_color: &NSColor,
        caption_color: &NSColor,
        mtm: MainThreadMarker,
    ) -> (Retained<NSStackView>, Retained<NSTextField>) {
        let value = label(value, 12.5, WEIGHT_BOLD, value_color, mtm);
        let caption = label(caption, 8.5, WEIGHT_REGULAR, caption_color, mtm);
        let texts: Vec<&NSView> = vec![&value, &caption];
        let block = NSStackView::stackViewWithViews(&NSArray::from_slice(&texts), mtm);
        block.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        block.setAlignment(NSLayoutAttribute::CenterX);
        block.setSpacing(0.0);
        (block, value)
    }

    /// The app icon at menu bar size. This is the cut-out squirrel without
    /// the app tile so it sits directly on the menu bar like other items.
    fn app_icon_view(mtm: MainThreadMarker) -> Retained<NSImageView> {
        let data = NSData::with_bytes(include_bytes!("../assets/MenuBarIcon.png"));
        let image = NSImage::initWithData(NSImage::alloc(), &data).expect("app icon");
        image.setSize(NSSize::new(ICON_SIZE, ICON_SIZE));
        NSImageView::imageViewWithImage(&image, mtm)
    }

    /// Owns the `NSStatusItem`; dropping it removes the item from the bar.
    pub(crate) struct MenuBar {
        item: Option<Retained<NSStatusItem>>,
        target: Option<Retained<Target>>,
        container: Option<Retained<StatusContainer>>,
        content: StatusLine,
    }

    impl MenuBar {
        /// `enabled` is ignored off the main thread (tests): AppKit status
        /// items only exist on the main thread.
        pub(crate) fn new(cx: &gpui::App, enabled: bool) -> Self {
            let target = MainThreadMarker::new().map(|mtm| Target::new(mtm, cx.to_async()));
            let mut menu_bar = Self {
                item: None,
                target,
                container: None,
                content: StatusLine::default(),
            };
            menu_bar.set_enabled(enabled);
            menu_bar
        }

        pub(crate) fn set_enabled(&mut self, enabled: bool) {
            if enabled {
                if self.item.is_none() {
                    let Some(mtm) = MainThreadMarker::new() else {
                        tracing::warn!("menu bar: not on the main thread, status item skipped");
                        return;
                    };
                    let item = NSStatusBar::systemStatusBar()
                        .statusItemWithLength(NSVariableStatusItemLength);
                    let Some(button) = item.button(mtm) else {
                        tracing::warn!("menu bar: status item has no button");
                        return;
                    };
                    // The button only supplies the click and highlight;
                    // everything visible is drawn by our own controls.
                    button.setImage(None);
                    unsafe {
                        button.setAction(Some(sel!(togglePanel:)));
                    }
                    if let Some(target) = &self.target {
                        unsafe {
                            button.setTarget(Some(target as &objc2::runtime::AnyObject));
                        }
                    }

                    let height = NSStatusBar::systemStatusBar().thickness();
                    let container = StatusContainer::new(
                        mtm,
                        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, height)),
                        StatusFields::new(mtm),
                    );
                    let fields = container.fields();
                    container.addSubview(&fields.stack);
                    button.addSubview(&container);
                    self.item = Some(item);
                    self.container = Some(container);
                    self.rebuild();
                    tracing::debug!(
                        "menu bar: status item created, width={}",
                        self.container.as_ref().map_or(0.0, |c| c.fields().width())
                    );
                }
            } else if let Some(item) = self.item.take() {
                NSStatusBar::systemStatusBar().removeStatusItem(&item);
                self.container = None;
            }
        }

        /// Refreshes the status item when the content changed; cheap when it
        /// did not.
        pub(crate) fn set_content(&mut self, content: StatusLine) {
            if self.content == content {
                return;
            }
            self.content = content;
            self.rebuild();
        }

        fn rebuild(&self) {
            let (Some(item), Some(container), Some(_mtm)) =
                (&self.item, &self.container, MainThreadMarker::new())
            else {
                return;
            };
            let fields = container.fields();
            fields.update(&self.content);
            // The item is exactly as wide as its content, and both the
            // container and the stack are sized to match (no autoresizing:
            // the status bar button only changes size here).
            let size = NSSize::new(fields.width(), NSStatusBar::systemStatusBar().thickness());
            container.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), size));
            fields.stack.setFrameSize(size);
            item.setLength(size.width);
            tracing::trace!("menu bar: status item width={}", size.width);
        }

        /// The panel anchor for the item: the center of its button when the
        /// status bar exposes a real window for it, else the mouse (which is
        /// where the user just clicked).
        pub(crate) fn anchor(&self) -> Option<super::PanelAnchor> {
            let item = self.item.as_ref()?;
            let mtm = MainThreadMarker::new()?;
            let button = item.button(mtm)?;
            let mouse = objc2_app_kit::NSEvent::mouseLocation();
            let frame = button.window().map(|window| window.frame());
            anchor_at(frame.map_or(mouse, |frame| {
                NSPoint::new(frame.origin.x + frame.size.width / 2.0, frame.origin.y)
            }))
        }
    }

    /// The anchor under a point in AppKit screen coordinates (origin at the
    /// bottom-left of the primary display).
    fn anchor_at(point: NSPoint) -> Option<super::PanelAnchor> {
        let mtm = MainThreadMarker::new()?;
        for screen in objc2_app_kit::NSScreen::screens(mtm) {
            let frame = screen.frame();
            let inside = point.x >= frame.origin.x
                && point.x <= frame.origin.x + frame.size.width
                && point.y >= frame.origin.y
                && point.y <= frame.origin.y + frame.size.height;
            if !inside {
                continue;
            }
            let visible = screen.visibleFrame();
            let description = screen.deviceDescription();
            let display = description
                .objectForKey(&NSString::from_str("NSScreenNumber"))
                .and_then(|value| value.downcast::<objc2_foundation::NSNumber>().ok())
                .map(|number| gpui::DisplayId::new(number.unsignedIntValue() as u64))
                .unwrap_or_else(|| gpui::DisplayId::new(0));
            return Some(super::PanelAnchor {
                display,
                x: (point.x - frame.origin.x) as f32,
                top: (frame.origin.y + frame.size.height - (visible.origin.y + visible.size.height))
                    as f32,
                visible_left: (visible.origin.x - frame.origin.x) as f32,
                visible_width: visible.size.width as f32,
                visible_height: visible.size.height as f32,
            });
        }
        None
    }

    fn label(
        text: &str,
        size: f64,
        weight: f64,
        color: &NSColor,
        mtm: MainThreadMarker,
    ) -> Retained<NSTextField> {
        let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
        // Monospaced digits keep the item from jittering as counts change.
        label.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
            size, weight,
        )));
        label.setTextColor(Some(color));
        label
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    /// Status items are macOS-only; other platforms keep the app window-only.
    pub(crate) struct MenuBar;

    impl MenuBar {
        pub(crate) fn new(_cx: &gpui::App, _enabled: bool) -> Self {
            Self
        }

        pub(crate) fn set_enabled(&mut self, _enabled: bool) {}

        pub(crate) fn set_content(&mut self, _content: super::StatusLine) {}
    }
}

pub(crate) use platform::MenuBar;

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::DisplayId;

    #[test]
    fn compact_tokens_matches_dashboard_style() {
        assert_eq!(compact_tokens(0), "0");
        assert_eq!(compact_tokens(12_345), "12.3K");
        assert_eq!(compact_tokens(49_070_000), "49.07M");
        assert_eq!(compact_tokens(2_000_000_000), "2.00B");
    }

    #[test]
    fn status_line_shows_tokens_and_cost() {
        let status = StatusLine::new(49_070_000, Some("¥84.84".to_string()));
        assert_eq!(status.tokens, "49.07M");
        assert_eq!(status.cost.as_deref(), Some("¥84.84"));

        let idle = StatusLine::new(0, None);
        assert_eq!(idle.tokens, "0");
        assert!(idle.cost.is_none());
    }

    #[test]
    fn window_labels_stay_short() {
        assert_eq!(compact_window_label("five_hour"), "5h");
        assert_eq!(compact_window_label("cl_seven_day"), "CL 7d");
        assert_eq!(compact_window_label("gemini_five_hour"), "Gemini 5h");
        assert_eq!(compact_window_label("other"), window_label("other"));
    }

    #[test]
    fn anchor_centers_the_panel_and_keeps_it_on_screen() {
        let anchor = PanelAnchor {
            display: DisplayId::new(1),
            x: 100.0,
            top: 24.0,
            visible_left: 0.0,
            visible_width: 1000.0,
            visible_height: 900.0,
        };
        // Near the left edge the panel is pushed in and the arrow follows.
        assert_eq!(anchor.place(400.0, 8.0), (8.0, 92.0));
        // Centered when there is room on both sides.
        let centered = PanelAnchor { x: 500.0, ..anchor };
        assert_eq!(centered.place(400.0, 8.0), (300.0, 200.0));
        // Near the right edge the arrow stays inside the panel.
        let right = PanelAnchor { x: 990.0, ..anchor };
        assert_eq!(right.place(400.0, 8.0), (592.0, 376.0));
        // Height follows the room below the menu bar, with a floor.
        assert_eq!(anchor.height(800.0, 8.0), 800.0);
        assert_eq!(anchor.height(1200.0, 8.0), 868.0);
        assert_eq!(
            PanelAnchor {
                top: 700.0,
                ..anchor
            }
            .height(800.0, 8.0),
            320.0
        );
    }
}
