//! Live quality changes never replace a device's saved defaults.
use super::*;
use crate::video_quality::{QualityEdit, Resolution};
use airhand_profile::ViewStyle;
use airhand_proto::session::{DisplayInfo, stricter_short};
use tools::toggle;

mod panel;
pub(super) use panel::Editor;

/// Temporary window limit, never part of a preset or a reconnect request.
#[derive(Default)]
pub(super) struct FitStream {
    short: u16,
    pending: Option<Task<()>>,
}

fn window_target(mode: ConnectionMode, shown: &[DisplayInfo]) -> Option<[u32; 2]> {
    match (mode, shown) {
        (ConnectionMode::Control | ConnectionMode::Watch, [display]) => {
            Some([display.width, display.height])
        }
        _ => None,
    }
}

fn view_short(display: [u32; 2], viewport: [i32; 2]) -> u16 {
    let [width, height] = display;
    let [w, h] = viewport;
    if width == 0 || height == 0 || w <= 0 || h <= 0 {
        return 0;
    }
    let scale = (w as f64 / width as f64).min(h as f64 / height as f64);
    if scale >= 1. {
        return 0;
    }
    ((width.min(height) as f64 * scale + 1e-6) as u16).max(360)
}

fn limited(mut q: QualitySettings, short: u16) -> QualitySettings {
    q.max_short = stricter_short(q.max_short, short);
    q
}

fn setting_row() -> Div {
    row().w_full().flex_none().h(px(30.)).gap(px(6.))
}

fn setting_label(title: &'static str) -> Div {
    row()
        .flex_none()
        .gap(px(2.))
        .w(px(if airhand_host::i18n::is_zh() {
            86.
        } else {
            112.
        }))
        .child(title)
}

fn change(mut q: QualitySettings, edit: QualityEdit) -> QualitySettings {
    edit.apply(&mut q);
    if let QualityEdit::Codec(codec) = edit {
        (q.codec, q.riv_video_mask) = video_quality::negotiated(codec);
    }
    q.sanitized()
}

impl Remote {
    pub(super) fn stream_settings(&self) -> QualitySettings {
        let mut q = limited(self.settings, self.fit_stream.short);
        // Avoid eleven full-rate decodes for eleven small tiles. A visible
        // tab, monitor pop-out or OBS reader always takes precedence.
        if self.thumbnail_only {
            q.fps = q.fps.min(crate::playback::THUMBNAIL_FPS);
            q.max_short = stricter_short(q.max_short, 360);
        }
        q.draw_cursor = self.cursor_in_video();
        q
    }

    pub(super) fn send_settings(&self, sid: u32) {
        let settings = self.stream_settings();
        if let Some(media) = self.media.upgrade() {
            media.set_frame_rate(settings.fps);
        }
        self.send(Command::Settings { sid, settings });
    }

    fn window_cap(&self, w: &Window) -> u16 {
        // Otherwise Auto would shrink the incoming pixels to the window
        // before the user could pan. Keep the chosen quality cap intact.
        if self.launch.device.connection.auto_resolution
            && self.launch.device.view_style != Some(ViewStyle::Native)
            && let Some(display) = window_target(self.launch.mode, &self.screens.shown)
        {
            let [_, _, width, height] = self.viewport(w).pixels(w.scale_factor());
            return view_short(display, [width, height]);
        }
        0
    }

    /// Resolve codec, quality and display changes before publishing one update.
    /// This also clears a previous single-screen limit on a switch to stitching.
    pub(super) fn sync_stream_settings(&mut self, before: QualitySettings, w: &Window) {
        self.fit_stream.pending = None;
        self.fit_stream.short = self.window_cap(w);
        if !self.settings.video_paused
            && self.stream_settings() != before
            && let Some(sid) = self.sid()
        {
            self.send_settings(sid);
        }
    }

    pub(super) fn schedule_stream_fit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fit_stream.pending = None;
        if self.connection.is_none()
            || limited(self.settings, self.window_cap(window)).max_short
                == self.stream_settings().max_short
        {
            return;
        }
        // Window moves and resizes above the cap need neither a timer nor an
        // encoder restart. Settle the rest before changing the live stream.
        self.fit_stream.pending = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = this.update_in(cx, |this, w, cx| {
                this.sync_stream_settings(this.stream_settings(), w);
                if this.dock.panel == Some(Panel::Quality) {
                    cx.notify();
                }
            });
        }));
    }

    fn local_display(&self, sid: u32, cx: &Context<Self>) -> Div {
        let current = self.launch.device.view_style.unwrap_or_default();
        let mut modes = tools::grid(2).flex_1();
        for (style, title) in video_quality::display_modes() {
            let button = toggle(cx, ("scale", style as usize), title, current == style)
                .min_w_0()
                .w_full()
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() != Some(sid) || this.dock.panel != Some(Panel::Quality) {
                        return;
                    }
                    if this.launch.device.view_style.unwrap_or_default() != style {
                        this.release();
                        let before = this.stream_settings();
                        this.launch.device.view_style = Some(style);
                        this.pan = Default::default();
                        this.sync_stream_settings(before, w);
                    }
                    w.focus(&this.focus, cx);
                    cx.notify();
                }));
            modes = modes.child(tools::help(
                button,
                match style {
                    ViewStyle::LocalFit => tr(
                        "等比缩放，始终显示完整画面。",
                        "Scale to fit the whole picture.",
                    ),
                    ViewStyle::Native => tr(
                        "按 1:1 显示。移到窗口边缘可平移画面。",
                        "Show pixels 1:1. Move to a window edge to pan.",
                    ),
                },
                cx,
            ));
        }
        let panel = column().w_full().flex_none().gap_1().child(
            setting_row()
                .child(setting_label(tr("画面缩放", "Display zoom")))
                .child(modes),
        );
        if self.launch.mode == ConnectionMode::Extend {
            return panel.child(self.extension_row(sid, cx));
        }
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Codec, ConnectionMode, DisplayInfo, QualityEdit, QualitySettings, change, limited,
        view_short, window_target,
    };
    use crate::video_quality::Preset;

    #[test]
    fn presets_and_individual_changes_do_not_rearm_a_failed_video_layer_or_resume() {
        let initial = QualitySettings {
            codec: Codec::Riv,
            riv_video_mask: 0,
            draw_cursor: true,
            video_paused: true,
            ..Default::default()
        };
        let q = change(initial, QualityEdit::Preset(Preset::Hd));
        assert_eq!((q.max_short, q.fps, q.bitrate_kbps), (1440, 60, 16000));
        assert_eq!((q.codec, q.riv_video_mask), (Codec::Riv, 0));
        assert!(q.draw_cursor && q.video_paused);
        assert_eq!(
            change(q, QualityEdit::Adaptive(false)),
            QualitySettings {
                adaptive: false,
                ..q
            }
        );
        assert_eq!(change(q, QualityEdit::Fps(240)).fps, 120);
    }

    #[test]
    fn fitting_uses_display_not_decoded_size_and_never_raises_the_quality_limit() {
        assert_eq!(view_short([3840, 2160], [1280, 720]), 720);
        assert_eq!(view_short([1080, 1920], [800, 720]), 405);
        assert_eq!(view_short([1920, 1080], [320, 180]), 360);
        assert_eq!(view_short([720, 480], [1280, 720]), 0);
        assert_eq!(view_short([1920, 1080], [0, 0]), 0);
        let mut saved = QualitySettings {
            max_short: 0,
            ..Default::default()
        };
        assert_eq!(
            limited(saved, 720),
            QualitySettings {
                max_short: 720,
                ..saved
            }
        );
        saved.max_short = 480;
        assert_eq!(limited(saved, 720), saved);
        assert_eq!(limited(saved, 0), saved);
    }

    #[test]
    fn only_one_confirmed_desktop_stream_can_follow_the_window() {
        let display = |index| DisplayInfo {
            index,
            name: format!("Display {index}"),
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
            primary: index == 0,
        };
        let screens = [display(0), display(1)];
        for mode in ConnectionMode::ALL {
            assert_eq!(window_target(mode, &[]), None);
            assert_eq!(window_target(mode, &screens), None);
            assert_eq!(
                window_target(mode, &screens[1..]),
                matches!(mode, ConnectionMode::Control | ConnectionMode::Watch)
                    .then_some([3840, 2160])
            );
        }
    }
}
