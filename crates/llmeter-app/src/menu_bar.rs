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
    use block2::RcBlock;
    use gpui::AsyncApp;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, NSObject};
    use objc2::{
        AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
    };
    use objc2_app_kit::{
        NSColor, NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSImage, NSStatusBar,
        NSStatusItem, NSStringDrawing, NSView, NSWindowStyleMask,
    };
    use objc2_foundation::{
        NSAttributedStringKey, NSData, NSDictionary, NSPoint, NSRect, NSSize, NSString,
    };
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

    /// Font weights as AppKit's `NSFontWeight` values.
    const WEIGHT_MEDIUM: f64 = 0.23;
    const WEIGHT_BOLD: f64 = 0.4;
    /// Opacity applied to `NSColor::labelColor()` for the small caption line.
    /// `secondaryLabelColor()` resolves to a dim non-vibrant gray inside a
    /// non-template `NSImage`, which nearly disappears on translucent dark
    /// menu bars; translucent `labelColor()` stays crisp on both light and
    /// dark menu bars.
    const CAPTION_ALPHA: f64 = 0.80;
    /// Size of the app icon, in points.
    const ICON_SIZE: f64 = 18.0;
    const PADDING_X: f64 = 6.0;
    const ITEM_SPACING: f64 = 7.0;
    /// Tight overlap between the bold metric line and its small caption so both
    /// fit cleanly inside macOS's 22pt menu bar without clipping.
    const LINE_OVERLAP: f64 = 3.0;

    fn load_app_icon() -> Retained<NSImage> {
        let data = NSData::with_bytes(include_bytes!("../assets/MenuBarIcon.png"));
        let image = NSImage::initWithData(NSImage::alloc(), &data).expect("app icon");
        image.setSize(NSSize::new(ICON_SIZE, ICON_SIZE));
        image
    }

    fn text_attributes(
        font: &NSFont,
        color: &NSColor,
    ) -> Retained<NSDictionary<NSAttributedStringKey, AnyObject>> {
        let keys: [&NSAttributedStringKey; 2] =
            unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
        let objects: [&AnyObject; 2] = [font.as_ref(), color.as_ref()];
        NSDictionary::from_slices(&keys, &objects)
    }

    struct MeasuredBlock {
        value: Retained<NSString>,
        caption: Retained<NSString>,
        value_size: NSSize,
        caption_size: NSSize,
        width: f64,
    }

    impl MeasuredBlock {
        fn new(
            value: &str,
            caption: &str,
            value_attrs: &NSDictionary<NSAttributedStringKey, AnyObject>,
            caption_attrs: &NSDictionary<NSAttributedStringKey, AnyObject>,
        ) -> Self {
            let value = NSString::from_str(value);
            let caption = NSString::from_str(caption);
            let value_size = unsafe { value.sizeWithAttributes(Some(value_attrs)) };
            let caption_size = unsafe { caption.sizeWithAttributes(Some(caption_attrs)) };
            let width = value_size.width.max(caption_size.width).ceil();
            Self {
                value,
                caption,
                value_size,
                caption_size,
                width,
            }
        }
    }

    /// Renders the status item as a dynamic `NSImage` instead of adding custom
    /// `NSStackView`/`NSTextField` subviews to `NSStatusBarButton`.
    ///
    /// On multi-display macOS setups, AppKit's `NSStatusItem` replicant system
    /// snapshots custom subviews by toggling `setAppearance:` during layout,
    /// which invalidates Auto Layout constraints and triggers an infinite
    /// `_updateReplicants` redraw loop (~95% main-thread CPU). Drawing into a
    /// block-backed `NSImage` avoids custom subviews completely while still
    /// resolving `labelColor` dynamically for light and dark menu bars on
    /// every display.
    fn render_status_image(
        icon: &Retained<NSImage>,
        status: &StatusLine,
        height: f64,
    ) -> (Retained<NSImage>, f64) {
        let value_font = NSFont::monospacedDigitSystemFontOfSize_weight(12.0, WEIGHT_BOLD);
        let caption_font = NSFont::monospacedDigitSystemFontOfSize_weight(8.5, WEIGHT_MEDIUM);
        let measure_label_color = NSColor::labelColor();
        let measure_caption_color = measure_label_color.colorWithAlphaComponent(CAPTION_ALPHA);
        let measure_value_attrs = text_attributes(&value_font, &measure_label_color);
        let measure_caption_attrs = text_attributes(&caption_font, &measure_caption_color);

        let mut blocks = Vec::new();
        if !status.tokens.is_empty() {
            blocks.push(MeasuredBlock::new(
                &status.tokens,
                &t!("menu_bar.tokens"),
                &measure_value_attrs,
                &measure_caption_attrs,
            ));
        }
        if let Some(cost) = status.cost.as_deref().filter(|cost| !cost.is_empty()) {
            blocks.push(MeasuredBlock::new(
                cost,
                &t!("menu_bar.cost"),
                &measure_value_attrs,
                &measure_caption_attrs,
            ));
        }

        let mut width = PADDING_X + ICON_SIZE + PADDING_X;
        for block in &blocks {
            width += ITEM_SPACING + block.width;
        }
        let width = width.ceil();
        let size = NSSize::new(width, height);
        let icon = icon.clone();

        let handler = RcBlock::new(move |dst_rect: NSRect| -> Bool {
            let origin_x = dst_rect.origin.x;
            let origin_y = dst_rect.origin.y;
            let icon_y = origin_y + ((height - ICON_SIZE) / 2.0).round();
            icon.drawInRect(NSRect::new(
                NSPoint::new(origin_x + PADDING_X, icon_y),
                NSSize::new(ICON_SIZE, ICON_SIZE),
            ));

            if !blocks.is_empty() {
                let label_color = NSColor::labelColor();
                let caption_color = label_color.colorWithAlphaComponent(CAPTION_ALPHA);
                let value_attrs = text_attributes(&value_font, &label_color);
                let caption_attrs = text_attributes(&caption_font, &caption_color);
                let mut x = origin_x + PADDING_X + ICON_SIZE;
                for block in &blocks {
                    x += ITEM_SPACING;
                    let block_height =
                        block.value_size.height + block.caption_size.height - LINE_OVERLAP;
                    let top_y = origin_y + ((height - block_height) / 2.0).floor();
                    let value_x = x + ((block.width - block.value_size.width) / 2.0).round();
                    let caption_x = x + ((block.width - block.caption_size.width) / 2.0).round();
                    let caption_y = top_y + block.value_size.height - LINE_OVERLAP;
                    unsafe {
                        block.value.drawAtPoint_withAttributes(
                            NSPoint::new(value_x, top_y),
                            Some(&value_attrs),
                        );
                        block.caption.drawAtPoint_withAttributes(
                            NSPoint::new(caption_x, caption_y),
                            Some(&caption_attrs),
                        );
                    }
                    x += block.width;
                }
            }
            Bool::YES
        });

        let image = NSImage::imageWithSize_flipped_drawingHandler(size, true, &handler);
        (image, width)
    }

    /// Owns the `NSStatusItem`; dropping it removes the item from the bar.
    pub(crate) struct MenuBar {
        item: Option<Retained<NSStatusItem>>,
        target: Option<Retained<Target>>,
        icon: Option<Retained<NSImage>>,
        content: StatusLine,
        locale: String,
    }

    impl MenuBar {
        /// `enabled` is ignored off the main thread (tests): AppKit status
        /// items only exist on the main thread.
        pub(crate) fn new(cx: &gpui::App, enabled: bool) -> Self {
            let target = MainThreadMarker::new().map(|mtm| Target::new(mtm, cx.to_async()));
            let mut menu_bar = Self {
                item: None,
                target,
                icon: None,
                content: StatusLine::default(),
                locale: rust_i18n::locale().to_string(),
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
                        .statusItemWithLength(objc2_app_kit::NSVariableStatusItemLength);
                    let Some(button) = item.button(mtm) else {
                        tracing::warn!("menu bar: status item has no button");
                        return;
                    };
                    unsafe {
                        button.setAction(Some(sel!(togglePanel:)));
                    }
                    if let Some(target) = &self.target {
                        unsafe {
                            button.setTarget(Some(target as &AnyObject));
                        }
                    }

                    if self.icon.is_none() {
                        self.icon = Some(load_app_icon());
                    }
                    self.item = Some(item);
                    self.rebuild();
                }
            } else if let Some(item) = self.item.take() {
                NSStatusBar::systemStatusBar().removeStatusItem(&item);
            }
        }

        /// Refreshes the status item when the content or locale changed; cheap
        /// when neither did.
        pub(crate) fn set_content(&mut self, content: StatusLine) {
            let locale = rust_i18n::locale().to_string();
            if self.content == content && self.locale == locale {
                return;
            }
            self.content = content;
            self.locale = locale;
            self.rebuild();
        }

        /// Re-renders localized captions after an in-app language change.
        pub(crate) fn refresh_locale(&mut self) {
            let locale = rust_i18n::locale().to_string();
            if self.locale == locale {
                return;
            }
            self.locale = locale;
            self.rebuild();
        }

        fn rebuild(&self) {
            let (Some(item), Some(icon), Some(mtm)) =
                (&self.item, &self.icon, MainThreadMarker::new())
            else {
                return;
            };
            let Some(button) = item.button(mtm) else {
                return;
            };
            let height = NSStatusBar::systemStatusBar().thickness();
            let (image, width) = render_status_image(icon, &self.content, height);
            button.setImage(Some(&image));
            item.setLength(width);
            tracing::trace!("menu bar: status item width={width}");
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

    /// Strips `NSWindowStyleMask::Titled` from GPUI's popup `NSPanel` so macOS
    /// does not draw a system rounded window frame around the transparent
    /// top arrow strip, while keeping the panel non-activating and shadowed.
    pub(crate) fn configure_panel_window(window: &mut gpui::Window) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return;
        };
        // SAFETY: `ns_view` is a live `NSView` owned by GPUI's `Window` on the
        // main thread.
        unsafe {
            let ns_view: *mut NSView = appkit.ns_view.as_ptr().cast();
            let Some(ns_window) = (&*ns_view).window() else {
                return;
            };
            let frame = ns_window.frame();
            ns_window.setStyleMask(
                NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            );
            ns_window.setOpaque(false);
            ns_window.setBackgroundColor(Some(&NSColor::clearColor()));
            ns_window.setHasShadow(true);
            ns_window.setFrame_display(frame, true);
            ns_window.makeKeyAndOrderFront(None);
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

        pub(crate) fn refresh_locale(&mut self) {}
    }

    pub(crate) fn configure_panel_window(_window: &mut gpui::Window) {}
}

pub(crate) use platform::{MenuBar, configure_panel_window};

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
