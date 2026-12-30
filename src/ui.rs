use gpui::prelude::*;
use gpui::{
    App, ClickEvent, Div, FontWeight, Stateful, Window, div, linear_color_stop, linear_gradient, px,
    rgba,
};

use crate::theme::t;

#[derive(Clone, Copy)]
pub(crate) enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

pub(crate) fn button(
    id: &'static str,
    label: &'static str,
    kind: ButtonKind,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let base = div()
        .id(id)
        .debug_selector(move || id.to_string())
        .px(px(22.0))
        .py(px(10.0))
        .rounded_xl()
        .border_1()
        .text_sm()
        .font_weight(FontWeight::BOLD)
        .child(label);

    let theme = t();
    let styled = match (kind, enabled) {
        (ButtonKind::Primary, true) => base
            .bg(linear_gradient(
                180.0,
                linear_color_stop(rgba(theme.accent_top), 0.0),
                linear_color_stop(rgba(theme.accent_bottom), 1.0),
            ))
            .border_color(rgba(theme.accent_border))
            .text_color(rgba(theme.accent_fg))
            .shadow_md()
            .cursor_pointer()
            .hover(|s| {
                s.bg(linear_gradient(
                    180.0,
                    linear_color_stop(rgba(theme.accent_hover_top), 0.0),
                    linear_color_stop(rgba(theme.accent_hover_bottom), 1.0),
                ))
            }),
        (ButtonKind::Primary, false) => base
            .bg(rgba(theme.accent_disabled))
            .border_color(rgba(theme.border))
            .text_color(rgba(theme.dim)),
        (ButtonKind::Secondary, true) => base
            .bg(rgba(theme.panel))
            .border_color(rgba(theme.border))
            .text_color(rgba(theme.text))
            .cursor_pointer()
            .hover(|s| s.bg(rgba(theme.panel_hover))),
        (ButtonKind::Secondary, false) => base
            .bg(rgba(theme.panel))
            .border_color(rgba(theme.border))
            .text_color(rgba(theme.dim)),
        (ButtonKind::Danger, true) => base
            .bg(rgba(theme.red_bg))
            .border_color(rgba(theme.red_border))
            .text_color(rgba(theme.red))
            .cursor_pointer()
            .hover(|s| s.bg(rgba(theme.red_hover_bg))),
        (ButtonKind::Danger, false) => base
            .bg(rgba(theme.panel))
            .border_color(rgba(theme.border))
            .text_color(rgba(theme.dim)),
    };

    if enabled { styled.on_click(on_click) } else { styled }
}

pub(crate) fn overlay(card: impl IntoElement) -> Stateful<Div> {
    div()
        .id("popup-overlay")
        .occlude()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(t().overlay))
        .child(
            div()
                .flex()
                .flex_col()
                .bg(rgba(t().bg))
                .border_1()
                .border_color(rgba(t().border))
                .rounded_xl()
                .shadow_lg()
                .overflow_hidden()
                .child(card),
        )
}
