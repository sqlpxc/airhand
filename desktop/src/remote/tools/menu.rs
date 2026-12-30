//! Shared flyout controls. Keep idle, hover, pressed and selected distinct
//! even over a tinted video frame. Native tooltips can fall behind the video.
use super::*;
use gpui_kit::component::button::ButtonCustomVariant;

pub(in crate::remote) fn button(id: impl Into<ElementId>, active: bool, cx: &App) -> Button {
    Button::new(id)
        .compact()
        .cursor_pointer()
        .rounded(px(8.))
        .aria_selected(active)
        .custom(
            ButtonCustomVariant::new(cx)
                .foreground(shade(if active { BLUE } else { TEXT }).into())
                .hover_foreground(shade(BLUE).into())
                .hover(shade(BLUE).opacity(if active { 0.21 } else { 0.12 }).into())
                .active(shade(BLUE).opacity(0.29).into()),
        )
        .when(active, |b| {
            b.bg(shade(BLUE).opacity(0.14))
                .font_weight(FontWeight::MEDIUM)
        })
}

pub(in crate::remote) fn grid(columns: u16) -> Div {
    div()
        .grid()
        .grid_cols(columns)
        .w_full()
        .flex_none()
        .gap_x(px(6.))
        .gap_y(px(1.))
}

pub(in crate::remote) fn divider() -> Div {
    div().flex_none().mx(px(7.)).h(px(1.)).bg(shade(LINE))
}

pub(in crate::remote) fn section_label(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .text_color(shade(MUTED))
        .text_size(px(12.))
        .line_height(px(17.))
        .font_weight(FontWeight::MEDIUM)
        .child(text.into())
}

pub(in crate::remote) fn caption(text: impl Into<SharedString>) -> Div {
    note(text).w_full().text_size(px(12.)).line_height(px(18.))
}

pub(in crate::remote) fn command(
    cx: &App,
    id: &'static str,
    glyph: &'static str,
    title: &'static str,
    active: bool,
) -> Button {
    let tint = if active { shade(BLUE) } else { shade(MUTED) };
    button(id, active, cx)
        .accessibility_label(title)
        .min_w_0()
        .w_full()
        .h(px(34.))
        .px(px(8.))
        .child(
            row()
                .gap(px(8.))
                .flex_1()
                .min_w_0()
                .child(icon(glyph, 16.).text_color(tint))
                .child(div().min_w_0().truncate().text_size(px(13.)).child(title)),
        )
}

pub(super) fn unavailable(
    cx: &App,
    id: &'static str,
    glyph: &'static str,
    name: &'static str,
    reason: &'static str,
) -> Button {
    button(id, false, cx)
        .disabled(true)
        .accessibility_label(format!("{name} · {reason}"))
        .min_w_0()
        .w_full()
        .h(px(34.))
        .px(px(8.))
        .child(
            row()
                .flex_1()
                .min_w_0()
                .gap(px(6.))
                .text_color(shade(MUTED))
                .child(icon(glyph, 16.))
                .child(div().min_w_0().truncate().text_size(px(13.)).child(name))
                .child(
                    div()
                        .flex_none()
                        .rounded(px(5.))
                        .px(px(5.))
                        .text_size(px(11.))
                        .line_height(px(18.))
                        .bg(shade(MUTED).opacity(0.10))
                        .child(reason),
                ),
        )
}

pub(in crate::remote) fn link(
    cx: &App,
    id: &'static str,
    glyph: &'static str,
    title: &'static str,
    active: bool,
) -> Button {
    command(cx, id, glyph, title, active)
        .child(icon("chevron-right", 12.).text_color(shade(MUTED).opacity(0.62)))
}

/// One focusable control for the entire row, including the state indicator.
pub(in crate::remote) fn setting(
    cx: &App,
    id: &'static str,
    title: &'static str,
    on: bool,
) -> Button {
    button(id, false, cx)
        .accessibility_label(title)
        .toggled(on)
        .h(px(34.))
        .min_w_0()
        .w_full()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .child(title),
        )
        .child(
            row()
                .flex_none()
                .w(px(26.))
                .h(px(16.))
                .p(px(2.))
                .rounded_full()
                .bg(if on {
                    accent()
                } else {
                    shade(MUTED).opacity(0.38)
                })
                .when(on, |rail| rail.justify_end())
                .child(div().size(px(12.)).rounded_full().bg(white()).shadow_xs()),
        )
}

pub(in crate::remote) fn group(panel: Div, heading: &'static str, actions: Vec<Button>) -> Div {
    let count = actions.len();
    if count == 0 {
        return panel;
    }
    panel.child(section_label(heading).px_2()).child(
        grid(2).children(
            actions
                .into_iter()
                .enumerate()
                .map(|(i, b)| b.when(i + 1 == count && count % 2 == 1, |b| b.col_span_full())),
        ),
    )
}
