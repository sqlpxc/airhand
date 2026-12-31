use airhand_link::{Problem, ServerState};
use airhand_proto::handshake::ExtensionResolution;
use crate::preferences::WindowGeometry;
use gpui_kit::component::{
    Icon, TitleBar,
    button::{Button, ButtonVariants},
    input::InputState,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};

pub const BLUE: u32 = 0x3262db;
pub const TEXT: u32 = 0x19253a;
pub const MUTED: u32 = 0x465571;
pub const LINE: u32 = 0xd8dfec;
pub const GREEN: u32 = 0x0da77c;
pub const ORANGE: u32 = 0xe69833;

pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if airhand_host::i18n::is_zh() { zh } else { en }
}

pub fn relay_outage(reason: &Problem) -> bool {
    matches!(
        reason,
        Problem::ServerUnreachable { .. } | Problem::ServerLost { .. } | Problem::ServerTimeout
    )
}

/// For one relay, a background retry is not a recovery. Keep the last
/// failure visible until the link succeeds or there is a new message.
/// Network/session code still sees every raw `Connecting` transition.
pub fn keep_relay_feedback(shown: &ServerState, next: &ServerState) -> bool {
    use ServerState::*;
    match (shown, next) {
        (Disconnected { .. }, Connecting) => true,
        (Disconnected { reason: a }, Disconnected { reason: b }) => {
            a == b || (relay_outage(a) && relay_outage(b))
        }
        _ => shown == next,
    }
}

pub fn problem_message(problem: &Problem) -> String {
    use Problem::*;
    match problem {
        NotConnected => tr("尚未连上中转服务器，请检查服务器设置。", "Not connected to a relay. Check the server settings."),
        ServerUnreachable { .. } | ServerLost { .. } | ServerTimeout => {
            tr("无法连接中转服务器，请检查地址与网络。", "Cannot reach the relay. Check its address and your network.")
        }
        CertMismatch => tr("证书与已保存的指纹不一致，已停止连接。", "Connection blocked: the certificate does not match the saved fingerprint."),
        Incompatible { .. } | PeerIncompatible { .. } => {
            tr("协议版本不兼容，请更新客户端和中转服务器。", "Incompatible protocol. Update the client and relay.")
        }
        InvalidCode => tr("请输入有效的 6 位控制码。", "Enter a valid six-digit control code."),
        CodeNotFound => tr("控制码不存在，或设备不在线。", "Unknown control code or offline device."),
        HostOffline => tr("设备离线，正在等待设备上线。", "Waiting for the device to come online."),
        HostBusy => tr("对方的会话已满。", "The device has reached its session limit."),
        RateLimited => tr("尝试过于频繁，请稍后再试。", "Too many attempts. Try again later."),
        HostKeyChanged => {
            tr("设备身份已改变，连接已停止。请向设备所有者核实，确认安全后再移除旧记录重新配对。",
                "Connection blocked: the device identity changed. Verify it with the owner before removing the old record and pairing again.")
        }
        PairingRequired => tr("请查看对方设备上显示的配对码。", "Check the pairing code on the other device."),
        PairingFailed => tr("配对码不正确，请重新输入。", "Incorrect pairing code. Try again."),
        PairingUnavailable => tr("暂时无法配对，请对方更换配对码。", "Pairing is unavailable. Ask the owner to generate a new pairing code."),
        TerminalUnavailable => tr("对方未开启远程终端，或此设备不支持终端。", "Remote terminal is disabled or unsupported on this device."),
        ApplicationUnavailable => tr("对方不支持远程应用。", "This device does not support remote apps."),
        ExtensionUnavailable => tr("对方无法创建扩展屏。若对方是 Windows，请在对方电脑的「设置 → 组件」检查 VDD。", "Cannot create an extended display. On a Windows host, check VDD under Settings → Components on the remote PC."),
        HostUnresponsive => tr("对方设备没有响应。", "The device is not responding."),
        HostEnded | Kicked | CodeChanged => tr("对方结束了连接，或控制码已变更。", "The host ended the session or changed its control code."),
        SessionEnded | NoSession => tr("会话已结束。", "The session has ended."),
        NoClipboardText => tr("本机剪贴板中没有文本。", "The local clipboard contains no text."),
        Failed { detail } => return detail.clone(),
    }
    .into()
}

/// LAN has neither a relay status nor an online notification to wait for.
pub fn session_problem(problem: &Problem, lan: bool) -> String {
    use Problem::*;
    if !lan {
        return problem_message(problem);
    }
    match problem {
        NotConnected
        | HostUnresponsive
        | HostOffline
        | ServerUnreachable { .. }
        | ServerLost { .. }
        | ServerTimeout => tr(
            "无法连接局域网设备。请核对 IP 和端口，并确认对方已开启局域网共享。",
            "Cannot reach the LAN device. Check the IP and port, and make sure LAN sharing is on.",
        ),
        InvalidCode | CodeNotFound => tr("局域网地址无效。", "Invalid LAN address."),
        PeerIncompatible { .. } | Incompatible { .. } => tr(
            "协议版本不兼容，请更新双方的 Airhand。",
            "Incompatible protocol. Update Airhand on both devices.",
        ),
        PairingRequired => tr(
            "请输入对方设备上显示的局域网配对码。",
            "Enter the LAN pairing code shown on the remote device.",
        ),
        HostEnded | Kicked | CodeChanged => tr("对方结束了连接。", "The host ended the session."),
        _ => return problem_message(problem),
    }
    .into()
}

pub fn local_screen(w: &Window, cx: &App) -> Option<ExtensionResolution> {
    let bounds = w.display(cx)?.bounds().size;
    let scale = w.scale_factor();
    Some(ExtensionResolution {
        width: (bounds.width.as_f32() * scale).round() as u32,
        height: (bounds.height.as_f32() * scale).round() as u32,
    })
}

thread_local! {
    // GPUI runs all of the view builders on its UI thread. Keep helpers that
    // don't need a Context (headings, notes, cards) on the same palette.
    static DARK: Cell<bool> = const { Cell::new(false) };
    static LOGO: Arc<RenderImage> = render_image(
        image::load_from_memory(include_bytes!("../../assets/icons/128x128.png"))
            .expect("bundled Airhand icon").into_rgba8()
    );
}

pub fn dark() -> bool {
    DARK.get()
}

pub fn color(light: u32, dark: u32) -> Rgba {
    rgb(if DARK.get() { dark } else { light })
}

pub fn accent() -> Rgba {
    rgb(BLUE)
}

pub fn shade(value: u32) -> Rgba {
    if value == BLUE {
        // Text on a translucent selection needs more contrast than a solid button.
        return color(0x234fc2, 0xa9c9ff);
    }
    if value == LINE {
        return if dark() {
            rgba(0xe0e8ff21)
        } else {
            rgba(0x23375c1e)
        };
    }
    rgb(if DARK.get() {
        match value {
            TEXT => 0xf2f6ff,
            MUTED => 0xb8c5da,
            0xeaf0ff => 0x263558,
            0xfff4df => 0x49361e,
            _ => value,
        }
    } else {
        value
    })
}

pub fn paper() -> Rgba {
    color(0xffffff, 0x303b50).opacity(if dark() { 0.54 } else { 0.48 })
}

pub fn elevated() -> Rgba {
    color(0xffffff, 0x39465f).opacity(0.86)
}

pub fn wash() -> Rgba {
    color(0x243568, 0xc2d0ff).opacity(if dark() { 0.12 } else { 0.065 })
}

pub fn rim() -> Rgba {
    if dark() {
        rgba(0xe6efff1e)
    } else {
        rgba(0xffffffbc)
    }
}

pub fn gradient(angle: f32, from: Rgba, to: Rgba) -> Background {
    linear_gradient(
        angle,
        linear_color_stop(from, 0.),
        linear_color_stop(to, 1.),
    )
}

#[cfg(any(windows, test))]
fn windows_glass_appearance(build: u32) -> WindowBackgroundAppearance {
    // Before Windows 11 22H2, GPUI uses legacy Acrylic, which can stall
    // window moves and resizes. An unknown build (0) also takes the safe path.
    if build < 22621 {
        WindowBackgroundAppearance::Opaque
    } else {
        WindowBackgroundAppearance::Blurred
    }
}

pub fn glass_appearance() -> WindowBackgroundAppearance {
    #[cfg(windows)]
    {
        windows_glass_appearance(airhand_host::sysinfo::windows_build())
    }
    #[cfg(not(windows))]
    {
        WindowBackgroundAppearance::Blurred
    }
}

pub fn open_glass<V: Render>(
    mut options: WindowOptions,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) -> Task<anyhow::Result<(AnyWindowHandle, Entity<V>)>> {
    let appearance = glass_appearance();
    options.window_background = appearance;
    let open = cx.open_window(options, move |w, cx| {
        let view = build(w, cx);
        cx.new(|cx| {
            let root = base::Root::new(view, w, cx);
            // Only the window root should reveal the compositor's blur,
            // not the component theme used by menus, inputs and dialogs.
            if appearance == WindowBackgroundAppearance::Blurred {
                root.bg(transparent_black())
            } else {
                root
            }
        })
    });
    cx.spawn(async move |cx| {
        let window = open.await?;
        let view = window
            .read_with(cx, |root, _| root.view().clone().downcast::<V>())?
            .map_err(|_| anyhow::anyhow!("unexpected window content"))?;
        Ok((window.into(), view))
    })
}

fn system_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

fn backdrop_colors(
    appearance: WindowBackgroundAppearance,
    system: WindowAppearance,
) -> (Rgba, Rgba) {
    let from = color(0xdce9fc, 0x142239);
    let to = color(0xf2f5fb, 0x111725);
    if appearance == WindowBackgroundAppearance::Opaque {
        return (from, to);
    }
    // Some compositors provide transparency without blur; a manually chosen
    // theme may also be the opposite of the system's acrylic tint.
    let tint = if cfg!(target_os = "linux") {
        0.88
    } else if dark() != system_dark(system) {
        0.74
    } else if dark() {
        0.58
    } else {
        0.48
    };
    (from.opacity(tint), to.opacity(tint + 0.08))
}

pub fn backdrop(w: &Window) -> Div {
    let (from, to) = backdrop_colors(glass_appearance(), w.appearance());
    column()
        .relative()
        .size_full()
        .overflow_hidden()
        .text_color(shade(TEXT))
        .text_size(px(14.))
        .bg(gradient(135., from, to))
}

pub fn panel_surface() -> Div {
    column()
        .flex_none()
        .w_full()
        .rounded(px(14.))
        .bg(paper())
        .border_1()
        .border_color(rim())
        .shadow(vec![
            BoxShadow::new(px(0.), px(1.), rgba(0x17294b12).into()).blur_radius(px(2.)),
            BoxShadow::new(px(0.), px(4.), rgba(0x17294b08).into()).blur_radius(px(12.)),
        ])
}

pub fn capsule() -> Div {
    row()
        .flex_none()
        .gap(px(2.))
        .p(px(3.))
        .rounded(px(10.))
        .bg(color(0x263858, 0x080f20).opacity(if dark() { 0.35 } else { 0.07 }))
}

pub fn segment(id: impl Into<ElementId>, text: impl Into<SharedString>, selected: bool) -> Button {
    Button::new(id)
        .label(text)
        .ghost()
        .rounded(px(8.))
        .h(px(30.))
        .cursor_pointer()
        .aria_selected(selected)
        .when(selected, |b| {
            b.bg(elevated())
                .text_color(shade(BLUE))
                .shadow_xs()
                .toggled(true)
        })
}

fn badge_frame(tint: Rgba, size: f32) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px(size * 0.31))
        .bg(tint.opacity(if dark() { 0.2 } else { 0.105 }))
}

pub fn badge_icon(glyph: &'static str, tint: Rgba, size: f32) -> Div {
    badge_frame(tint, size).child(icon(glyph, size * 0.51).text_color(tint))
}

pub fn device_badge(os: &str, tint: Rgba, size: f32) -> Div {
    use airhand_proto::session::Platform;
    // The same monochrome silhouettes as the web client, tinted by GPUI.
    let mark: &[u8] = match crate::launch::device_platform(os) {
        Some(Platform::Windows) => include_bytes!("../../assets/icons/windows.svg"),
        Some(Platform::Mac | Platform::Ios) => include_bytes!("../../assets/icons/apple.svg"),
        Some(Platform::Linux) => include_bytes!("../../assets/icons/linux.svg"),
        Some(Platform::Android) => include_bytes!("../../assets/icons/android.svg"),
        _ => return badge_icon("monitor", tint, size),
    };
    badge_frame(tint, size).child(svg().data(mark).size(px(size * 0.56)).text_color(tint))
}

pub fn appear(content: Div, id: impl Into<ElementId>) -> AnyElement {
    // Keep nested panels stationary when the page itself is entering.
    content
        .with_animation(
            id,
            Animation::new(Duration::from_millis(120)).with_easing(ease_in_out),
            |el, t| el.opacity(0.64 + t * 0.36),
        )
        .into_any_element()
}

pub fn page_arrival(content: Div, page: usize) -> impl IntoElement {
    content.with_animation(
        ("page-arrival", page),
        Animation::new(Duration::from_millis(165)).with_easing(|t| 1. - (1. - t).powi(3)),
        |el, t| {
            el.relative()
                .top(px(4. * (1. - t)))
                .opacity(0.54 + 0.46 * t)
        },
    )
}

pub fn sidebar_motion(rail: Div, width: f32) -> AnyElement {
    rail.with_spring(
        "sidebar-width",
        SpringAnimation::new(SpringConfig::new(1024., 64., 1.))
            .to(width)
            .with_epsilon(0.5),
        |rail, w| rail.w(px(w.round())),
    )
    .into_any_element()
}

pub fn apply_theme(theme: airhand_host::theme::Theme, cx: &mut App) {
    use airhand_host::theme::Theme as Preference;
    use component::{Theme, ThemeMode};
    let dark = match theme {
        Preference::Dark => true,
        Preference::Light => false,
        Preference::System => system_dark(cx.window_appearance()),
    };
    DARK.set(dark);
    Theme::change(
        if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        None,
        cx,
    );
    Theme::update(cx, |theme| {
        theme.primary = accent().into();
        theme.primary_hover = theme.primary;
        theme.primary_hover.l = (theme.primary.l - 0.055).max(0.);
        theme.primary_active = theme.primary;
        theme.primary_active.l = (theme.primary.l - 0.105).max(0.);
        theme.primary_foreground = rgb(0xffffff).into();
        theme.button_primary = theme.primary;
        theme.button_primary_hover = theme.primary_hover;
        theme.button_primary_active = theme.primary_active;
        theme.button_primary_foreground = theme.primary_foreground;
        theme.ring = shade(BLUE).into();
        theme.foreground = shade(TEXT).into();
        theme.muted_foreground = shade(MUTED).into();
        theme.popover = color(0xf4f7fc, 0x253147).into();
        theme.popover_foreground = theme.foreground;
        theme.button_foreground = theme.foreground;
        theme.button = color(0xffffff, 0x3e4c66).opacity(0.68).into();
        theme.button_hover = elevated().into();
        theme.button_active = wash().into();
        theme.slider_bar = shade(BLUE).into();
        theme.slider_thumb = white();
        theme.switch_thumb = white();
        theme.border = shade(LINE).into();
        theme.input = color(0x516284, 0xc1d4ff).opacity(0.24).into();
        theme.secondary_hover = wash().into();
        theme.secondary_active = shade(BLUE).opacity(0.10).into();
        theme.accent = wash().into();
        theme.accent_foreground = theme.foreground;
        theme.radius = px(9.);
        theme.radius_lg = px(14.);
        theme.shadow = false;
    });
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) struct SavedSize {
    width: u32,
    height: u32,
}

impl SavedSize {
    pub(crate) fn valid(self) -> bool {
        (850..=16384).contains(&self.width) && (540..=16384).contains(&self.height)
    }
}

pub fn main_window(cx: &mut App) -> WindowOptions {
    let saved = crate::preferences::saved_size(cx)
        .filter(|size| size.valid())
        .unwrap_or(SavedSize {
            width: 1080,
            height: 760,
        });
    let (mut width, mut height) = (saved.width as f32, saved.height as f32);
    if let Some(display) = cx.primary_display() {
        let area = display.bounds().size;
        width = width.min(f32::from(area.width)).max(850.);
        height = height.min(f32::from(area.height) - 64.).max(540.);
    }
    window("Airhand", width, height, cx)
}

pub fn track_size(w: &mut Window, cx: &mut Context<crate::hub::Hub>) {
    let pending = Rc::new(Cell::new(None));
    let next = pending.clone();
    cx.observe_window_bounds(w, move |_, w, cx| {
        if let WindowBounds::Windowed(bounds) = w.window_bounds() {
            let size = SavedSize {
                width: f32::from(bounds.size.width).round() as u32,
                height: f32::from(bounds.size.height).round() as u32,
            };
            if size.valid() {
                next.set(Some((size, crate::preferences::generation(cx))));
            }
        }
    })
    .detach();
    cx.on_release(move |_, cx| {
        if let Some((size, generation)) = pending.get() {
            crate::preferences::save_size(size, generation, cx);
        }
    })
    .detach();
}

pub fn window(title: &str, width: f32, height: f32, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(width), px(height)),
            cx,
        ))),
        window_min_size: Some(size(px(850.), px(540.))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            traffic_light_position: Some(point(px(14.), px((CAPTION - 14.) / 2.))),
            ..TitleBar::title_bar_options()
        }),
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some(airhand_host::config::BUNDLE_ID.into()),
        ..TitleBar::window_options()
    }
}

/// 会话窗口选项：优先恢复该设备上次关闭时记住的几何。
pub fn session_window(title: &str, geometry: Option<WindowGeometry>, cx: &App) -> WindowOptions {
    let mut options = window(title, 1120., 720., cx);
    // 越屏位置（显示器被拔）或无记录时回退默认的 1120x720 居中。
    if let Some(geometry) = geometry.filter(|g| g.on_screen(cx)) {
        let bounds = Bounds::new(
            point(px(geometry.x), px(geometry.y)),
            size(px(geometry.width), px(geometry.height)),
        );
        // Maximized 变体以最大化打开，其 bounds 即普通态几何。
        options.window_bounds = Some(if geometry.maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        });
    }
    options
}

/// Logical height shared by the title bar, video viewport and input mapping.
pub const CAPTION: f32 = 34.;

pub fn caption_height(w: &Window) -> f32 {
    if w.is_fullscreen() { 0. } else { CAPTION }
}

/// Keep a wide hit area without stretching the glyphs or the hover background.
#[cfg(windows)]
fn window_controls(w: &Window) -> Div {
    use component::IconName;
    let (zoom, zoom_label) = if w.is_maximized() {
        (IconName::WindowRestore, tr("还原", "Restore"))
    } else {
        (IconName::WindowMaximize, tr("最大化", "Maximize"))
    };
    let mut controls = row().flex_none().gap(px(2.));
    for (id, label, glyph, area) in [
        (
            "minimize",
            tr("最小化", "Minimize"),
            IconName::WindowMinimize,
            WindowControlArea::Min,
        ),
        ("zoom", zoom_label, zoom, WindowControlArea::Max),
        (
            "close",
            tr("关闭", "Close"),
            IconName::WindowClose,
            WindowControlArea::Close,
        ),
    ] {
        let close = matches!(area, WindowControlArea::Close);
        controls = controls.child(
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                // Exclude the enclosing drag hitbox. Windows still handles
                // snapping, maximize/restore and the normal close guard.
                .occlude()
                .window_control_area(area)
                .flex()
                .items_center()
                .justify_center()
                .w(px(38.))
                .h(px(CAPTION - 8.))
                .rounded(px(6.))
                .hover(move |s| {
                    if close {
                        s.bg(rgb(0xd52c3f)).text_color(white())
                    } else {
                        s.bg(wash())
                    }
                })
                .active(move |s| {
                    if close {
                        s.bg(rgb(0xb52334)).text_color(white())
                    } else {
                        s.bg(shade(LINE))
                    }
                })
                .child(Icon::new(glyph).size(px(16.))),
        );
    }
    controls
}

pub fn caption(_w: &Window, content: Div) -> TitleBar {
    let brand = row()
        .flex_none()
        .gap(px(7.))
        .child(img(logo()).size(px(20.)))
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Airhand"),
        );
    let bar = TitleBar::new()
        .h(px(CAPTION))
        .when(!cfg!(target_os = "macos"), |b| b.pl(px(14.)))
        .when(!cfg!(target_os = "linux"), |b| b.pr(px(6.)))
        .bg(transparent_black())
        .border_b_1()
        .border_color(shade(LINE))
        .text_color(shade(TEXT))
        .child(brand)
        .child(content.flex_1().min_w_0().ml(px(10.)));
    #[cfg(windows)]
    let bar = bar.window_controls(false).child(window_controls(_w));
    bar
}

pub fn session_caption(w: &Window, title: impl Into<SharedString>) -> Option<TitleBar> {
    (!w.is_fullscreen()).then(|| {
        caption(
            w,
            row()
                .gap(px(10.))
                .pr_3()
                .child(div().flex_none().h(px(14.)).w(px(1.)).bg(shade(LINE)))
                .child(
                    div()
                        .truncate()
                        .min_w_0()
                        .text_size(px(13.))
                        .child(title.into()),
                ),
        )
        .bg(session_material())
    })
}

pub fn session_material() -> Background {
    gradient(120., color(0xe6edf8, 0x1c283d), color(0xf4f7fc, 0x171f30))
}

pub fn field(
    placeholder: &'static str,
    value: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .default_value(value)
    })
}

pub fn icon(name: &'static str, size: f32) -> Icon {
    Icon::default()
        .path(format!("icons/{name}.svg"))
        .size(px(size))
}

pub fn row() -> Div {
    div().flex().items_center().gap_2()
}

pub fn column() -> Div {
    div().flex().flex_col()
}

pub fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(23.))
        .child(text.into())
}

pub fn note(text: impl Into<SharedString>) -> Div {
    div()
        .text_color(shade(MUTED))
        .text_size(px(13.))
        .child(text.into())
}

pub fn section(icon_name: &'static str, title: &'static str) -> Div {
    panel_surface()
        .p_5()
        .gap_3()
        .child(section_title(icon_name, title))
}

pub fn section_title(icon_name: &'static str, title: &'static str) -> Div {
    row()
        .gap(px(10.))
        .child(badge_icon(icon_name, shade(BLUE), 32.))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(16.))
                .child(title),
        )
}

pub fn dot(color: u32) -> Div {
    div().size(px(8.)).flex_none().rounded_full().bg(rgb(color))
}

pub fn code_label(code: &str) -> String {
    match code.get(..3) {
        Some(first) if code.len() == 6 => format!("{first} {}", &code[3..]),
        _ => code.to_owned(),
    }
}

pub fn logo() -> Arc<RenderImage> {
    LOGO.with(Arc::clone)
}

pub fn render_image(mut image: image::RgbaImage) -> Arc<RenderImage> {
    // GPUI's sprite atlas consumes BGRA, not the RGBA of image::Frame.
    for pixel in image.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Arc::new(RenderImage::new([image::Frame::new(image)]))
}

#[cfg(test)]
mod tests {
    use super::{
        DARK, WindowAppearance, WindowBackgroundAppearance, backdrop_colors,
        windows_glass_appearance,
    };

    #[test]
    fn windows_glass_requires_system_backdrop_support() {
        for build in [0, 17763, 19045, 22000, 22620] {
            assert_eq!(
                windows_glass_appearance(build),
                WindowBackgroundAppearance::Opaque
            );
        }
        for build in [22621, 26100] {
            let appearance = windows_glass_appearance(build);
            assert_eq!(appearance, WindowBackgroundAppearance::Blurred);
            let (from, to) = backdrop_colors(appearance, WindowAppearance::Light);
            assert!(from.a < 1. && to.a < 1.);
        }
    }

    #[test]
    fn legacy_windows_gradient_is_opaque_in_both_app_themes() {
        let appearance = windows_glass_appearance(19045);
        let previous = DARK.replace(false);
        let light = backdrop_colors(appearance, WindowAppearance::Dark);
        DARK.set(true);
        let dark = backdrop_colors(appearance, WindowAppearance::Dark);
        DARK.set(previous);

        assert_ne!(light, dark);
        for (from, to) in [light, dark] {
            assert_ne!(from, to);
            assert_eq!((from.a, to.a), (1., 1.));
        }
    }
}
