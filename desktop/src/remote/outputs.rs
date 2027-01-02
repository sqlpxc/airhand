//! A window is one viewer, not the owner of the video subscription. Secondary
//! viewers and explicit local outputs keep the stream live while minimized.
use super::*;
use crate::playback::Demand;
use airhand_proto::session::CameraState;

impl Remote {
    pub(super) fn refresh_visibility(&mut self, joined: Option<u8>) {
        let Some(sid) = self.sid() else { return };
        if self.terminal.is_some() {
            return;
        }
        let demand = if self.visible {
            Demand::Full
        } else {
            self.media.upgrade().map(|m| m.demand()).unwrap_or_default()
        };
        let pause = demand == Demand::None;
        let thumbnail = demand == Demand::Thumbnail;
        let changed = self.settings.video_paused != pause || self.thumbnail_only != thumbnail;
        if changed {
            self.settings.video_paused = pause;
            self.thumbnail_only = thumbnail;
            self.send_settings(sid);
        }
        if !pause && (changed || joined.is_some()) {
            for stream in 0..MAX_STREAMS {
                if (changed || joined == Some(stream)) && self.surfaces[stream as usize].is_some() {
                    self.send(Command::Keyframe { sid, stream });
                }
            }
        }
    }

    pub(super) fn sound(&mut self, sid: u32, enabled: bool) {
        // The session owns this snapshot; reconnects reuse it without editing the saved device.
        self.launch.device.connection.sound = enabled;
        if let Some(media) = self.media.upgrade() {
            media.set_audio(enabled);
        }
        self.send(Command::Audio { sid, enabled });
    }

    pub(super) fn stop_screen(&self) {
        if let Some(media) = self.media.upgrade()
            && media.screen_state().is_some()
        {
            let _ = media.screen(None);
        }
    }

    pub(super) fn screen_state(&self) -> Option<CameraState> {
        self.media.upgrade()?.screen_state()
    }

    pub(super) fn check_screen(&mut self) {
        let Some(state) = self.screen_state() else {
            return;
        };
        let error = match state {
            CameraState::Available | CameraState::Ready | CameraState::Streaming => return,
            #[cfg(windows)]
            CameraState::NoDriver => tr(
                "请在本机「设置 → 组件」安装 usbip-win2，再启动 OBS 输出。",
                "Install usbip-win2 under Settings → Components on this PC, then retry OBS output.",
            ),
            CameraState::NoPermission => tr(
                "Airhand Screen 不可用，请检查本机 USB/IP 驱动和权限。",
                "Airhand Screen unavailable. Check local USB/IP drivers and permissions.",
            ),
            #[cfg(not(windows))]
            CameraState::NoDriver => tr(
                "Airhand Screen 不可用，请检查本机 USB/IP 驱动。",
                "Airhand Screen unavailable. Check local USB/IP drivers.",
            ),
            _ => tr(
                "Airhand Screen 输出失败，已停止。",
                "Airhand Screen output failed and was stopped.",
            ),
        };
        self.stop_screen();
        self.notice = Some(error.into());
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn confirm_output(&self, sid: u32, w: &mut Window, cx: &mut Context<Self>) {
        #[cfg(windows)]
        if crate::components::missing(crate::components::Kind::Usbip, cx) {
            let answer = w.prompt(
                PromptLevel::Info,
                tr("需要虚拟 USB 驱动", "Virtual USB driver required"),
                Some(tr(
                    "要在本机向 OBS 输出画面，请先安装 usbip-win2。安装后重新开启输出。",
                    "Install usbip-win2 on this PC, then start OBS output again.",
                )),
                &[
                    PromptButton::cancel(tr("取消", "Cancel")),
                    PromptButton::ok(tr("管理组件", "Manage components")),
                ],
                cx,
            );
            cx.spawn(async move |_, cx| {
                if matches!(answer.await, Ok(1)) {
                    cx.update(|cx| crate::components::open(cx));
                }
            })
            .detach();
            return;
        }
        let Some(display) = self.screens.shown.first().cloned() else {
            return;
        };
        let Some(slot) = self.surfaces[0].as_ref().map(Surface::assignment) else {
            return;
        };
        let mode = self.launch.mode;
        let answer = w.prompt(
            PromptLevel::Warning,
            tr("将第 1 路画面输出到 Airhand Screen？", "Send the first stream to Airhand Screen?"),
            Some(tr(
                "OBS 和其他有摄像头权限的本机程序可读取画面。切到其他程序时仍会输出，断开后自动停止。",
                "OBS and other local apps with camera access can read this video, even in the background. Disconnecting stops output.",
            )),
            &[PromptButton::cancel(tr("取消", "Cancel")), PromptButton::ok(tr("开始输出", "Start output"))],
            cx,
        );
        cx.spawn_in(w, async move |this, cx| {
            if !matches!(answer.await, Ok(1)) {
                return;
            }
            let _ = this.update_in(cx, |this, _, cx| {
                if this.sid() != Some(sid)
                    || this.launch.mode != mode
                    || this.screens.shown.first() != Some(&display)
                    || this.screen_state().is_some()
                {
                    return;
                }
                let Some(p) = this.surfaces[0]
                    .as_ref()
                    .filter(|s| s.owns(&slot))
                    .and_then(|s| s.picture.as_ref())
                else {
                    return;
                };
                if let Some(media) = this.media.upgrade()
                    && let Err(e) = media.screen(Some((p.width, p.height)))
                {
                    tracing::warn!("Airhand Screen: {e:#}");
                    this.notice = Some(tr(
                        "无法开启 Airhand Screen，请检查是否已在其他会话开启。",
                        "Cannot start Airhand Screen. Check whether another session is using it.",
                    ).into());
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn can_output_screen(&self) -> bool {
        cfg!(any(windows, target_os = "linux"))
            && matches!(
                self.launch.mode,
                ConnectionMode::Control | ConnectionMode::Watch
            )
            && self.surfaces[0]
                .as_ref()
                .is_some_and(|s| s.picture.is_some())
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn screen_button(&self, sid: u32, cx: &mut Context<Self>) -> Option<Button> {
        if self.can_output_screen() {
            let state = self.screen_state();
            let title = match state {
                None => tr("输出到 OBS", "Output to OBS"),
                Some(CameraState::Streaming) => tr("停止输出 · 读取中", "Stop · streaming"),
                Some(CameraState::Ready) => tr("停止输出 · 已就绪", "Stop · ready"),
                _ => tr("停止输出", "Stop output"),
            };
            return Some(
                tools::help(
                    tools::command(cx, "screen-output", "monitor-up", title, state.is_some()),
                    tr(
                        "用本机 Airhand Screen 输出第 1 路画面",
                        "Output stream 1 locally via Airhand Screen",
                    ),
                    cx,
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() != Some(sid) || !w.is_window_active() {
                        return;
                    }
                    if state.is_some() {
                        this.stop_screen();
                    } else if this.screen_state().is_none() {
                        this.confirm_output(sid, w, cx);
                    }
                    cx.notify();
                })),
            );
        }
        None
    }
}
