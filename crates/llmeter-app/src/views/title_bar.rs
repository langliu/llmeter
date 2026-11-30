//! Window grips for the transparent title bar.
//!
//! The main window uses a transparent title bar and draws its own headings,
//! so the top of the window is plain content: AppKit neither moves the
//! window from there nor zooms it on a double-click. A [`window_grip`] adds
//! both behaviours back, the same way the native title bar would behave.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    InteractiveElement, MouseButton, MouseMoveEvent, MouseUpEvent, Stateful, div, prelude::*,
};

/// Makes an element act as the window's title bar.
///
/// Dragging it moves the window; a double-click zooms (or fills, or
/// minimizes, following the system's "Double-click a window's title bar"
/// setting). Controls inside that take the press themselves (`Button`,
/// `Select`, …) call `prevent_default` and never start a move.
pub(crate) fn window_grip(id: &'static str) -> Stateful<gpui::Div> {
    let should_move = Rc::new(Cell::new(false));
    div()
        .id(id)
        .on_click(|event, window, _| {
            if event.click_count() == 2 {
                window.titlebar_double_click();
            }
        })
        .on_mouse_down(MouseButton::Left, {
            let should_move = should_move.clone();
            move |_, window, _| should_move.set(!window.default_prevented())
        })
        .on_mouse_up(MouseButton::Left, {
            let should_move = should_move.clone();
            move |_: &MouseUpEvent, _, _| should_move.set(false)
        })
        .on_mouse_move(move |event: &MouseMoveEvent, window, _| {
            if event.pressed_button != Some(MouseButton::Left) {
                should_move.set(false);
                return;
            }
            // Only a press that no control claimed turns into a move, and
            // only once the pointer actually moves.
            if should_move.replace(false) {
                window.start_window_move();
            }
        })
}
