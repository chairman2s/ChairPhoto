//! Tells the core that the person is doing something: every key, click, scroll and drag in a
//! window. What the core makes ahead of their picks (`develop::picks`) stops at it, and goes on
//! once they pause. Heard before anything in the window handles it, so that no handler can keep
//! it to itself; moving the pointer without a button held does not count.

use chairphoto_core::app::editing::person_active;
use chairphoto_core::app::AppState;
use gpui_kit::{canvas, App, IntoElement, MouseDownEvent, MouseMoveEvent, ScrollWheelEvent, Styled, Subscription};

/// Hears the keys of every window, for as long as the subscription is held.
pub fn keys(app: AppState, cx: &mut App) -> Subscription {
    cx.intercept_keystrokes(move |_, _, _| person_active(&app))
}

/// Hears the pointer in the window it is a part of. Takes no room and draws nothing.
pub fn pointer(app: AppState) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let (down, scroll, drag) = (app.clone(), app.clone(), app);
            window.on_mouse_event(move |_: &MouseDownEvent, phase, _, _| {
                if phase.capture() {
                    person_active(&down);
                }
            });
            window.on_mouse_event(move |_: &ScrollWheelEvent, phase, _, _| {
                if phase.capture() {
                    person_active(&scroll);
                }
            });
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, _| {
                if phase.capture() && e.pressed_button.is_some() {
                    person_active(&drag);
                }
            });
        },
    )
    .absolute()
    .size_0()
}
