//! One explicit USB grant per focused session. Changing microphone consent
//! opens a new generation so a late attach cannot re-enable the previous one.
use super::*;

#[derive(Default)]
pub(super) struct DualSense {
    available: bool,
    generation: u32,
    active: Option<Grant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Grant {
    generation: u32,
    microphone: bool,
    attached: bool,
}

impl DualSense {
    pub(super) fn active(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn microphone_enabled(&self) -> bool {
        self.active.is_some_and(|grant| grant.microphone)
    }

    pub(super) fn cleared(&self) -> Self {
        Self {
            generation: self.generation,
            ..Self::default()
        }
    }

    fn begin(&mut self, microphone: bool) -> u32 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.active = Some(Grant {
            generation: self.generation,
            microphone,
            attached: false,
        });
        self.generation
    }

    fn accepts(&self, generation: u32) -> bool {
        self.active.is_some_and(|g| g.generation == generation)
    }
}

impl Remote {
    pub(in crate::remote) fn dualsense_status(&mut self, generation: u32, error: Option<String>) {
        if generation == 0 {
            self.tools.dualsense.available = true;
        } else if self.tools.dualsense.accepts(generation) {
            if let Some(error) = error {
                self.stop_dualsense();
                self.notice = Some(format!("DualSense USB · {error}"));
            } else if let Some(grant) = &mut self.tools.dualsense.active {
                grant.attached = true;
            }
        }
    }

    pub(in crate::remote) fn stop_dualsense(&mut self) {
        if self.tools.dualsense.active.take().is_some()
            && let Some(sid) = self.sid()
        {
            self.send(Command::DualSense {
                sid,
                generation: 0,
                microphone: false,
            });
        }
    }

    pub(super) fn revoke_dualsense(&mut self) {
        self.tools.dualsense.available = false;
        if self.tools.dualsense.active() {
            self.stop_dualsense();
            self.notice = Some(
                tr(
                    "DualSense 已断开，请检查对方的 USB/IP 驱动。",
                    "DualSense disconnected. Check the remote USB/IP driver.",
                )
                .into(),
            );
        }
    }

    fn start_dualsense(&mut self, sid: u32, microphone: bool, w: &Window, cx: &mut Context<Self>) {
        if self.sid() != Some(sid)
            || !self.can_capture_input(w)
            || self.tools.gamepad_offer != Some(Offer::Ready)
            || !self.tools.dualsense.available
        {
            return;
        }
        self.tools.gamepads = None;
        let generation = self.tools.dualsense.begin(microphone);
        if let Err(error) = self.controller.service.command(Command::DualSense {
            sid,
            generation,
            microphone,
        }) {
            self.dualsense_status(generation, Some(error.to_string()));
        } else {
            // Windows uses the window activation, visibility and blur observers.
            #[cfg(target_os = "macos")]
            self.poll_gaming(w, cx);
        }
        cx.notify();
    }

    pub(super) fn dualsense_buttons(
        &self,
        sid: u32,
        stop_only: bool,
        actions: &mut Vec<Button>,
        cx: &mut Context<Self>,
    ) {
        let current = self.tools.dualsense.active;
        if !self.tools.dualsense.available || (stop_only && current.is_none()) {
            return;
        }
        let label = match current {
            None => tr("DualSense 原生透传", "DualSense USB"),
            Some(g) if !g.attached => tr("取消连接 DualSense", "Cancel DualSense"),
            Some(_) => tr("停用 DualSense", "Stop DualSense"),
        };
        actions.push(
            help(
                command(cx, "dualsense", "gamepad-2", label, current.is_some())
                    .toggled(current.is_some()),
                tr(
                    "实验性 · USB 有线直连，替代 Xbox 模式，失焦或 Esc 停用",
                    "Experimental · wired USB replaces Xbox mode. Esc or blur stops.",
                ),
                cx,
            )
            .on_click(cx.listener(move |this, _, w, cx| {
                if this.sid() != Some(sid) {
                    return;
                }
                w.focus(&this.focus, cx);
                if let Some(g) = current {
                    if this.tools.dualsense.accepts(g.generation) {
                        this.stop_dualsense();
                    }
                } else if !this.tools.dualsense.active() {
                    this.start_dualsense(sid, false, w, cx);
                }
                cx.notify();
            })),
        );
        if let Some(grant) = current
            && (!stop_only || grant.microphone)
        {
            let title = if grant.microphone {
                tr("关闭手柄麦克风", "Stop DualSense mic")
            } else {
                tr("转发手柄麦克风", "Forward DualSense mic")
            };
            actions.push(
                help(
                    command(cx, "dualsense-mic", "mic", title, grant.microphone)
                        .toggled(grant.microphone),
                    tr(
                        "重新连接手柄，仅在对方请求时录音",
                        "Reconnects the pad. Records only on remote demand.",
                    ),
                    cx,
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.sid() != Some(sid) || !this.tools.dualsense.accepts(grant.generation) {
                        return;
                    }
                    w.focus(&this.focus, cx);
                    this.stop_dualsense();
                    this.start_dualsense(sid, !grant.microphone, w, cx);
                    cx.notify();
                })),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Device, DualSense, Offer, Tools};

    #[test]
    fn native_grant_invalidates_queued_gamepad_actions() {
        let mut tools = Tools {
            gamepad_offer: Some(Offer::Ready),
            xbox_one_available: true,
            ..Tools::default()
        };
        let start = tools.action(Device::Gamepad, false, None).unwrap();
        tools.dualsense.begin(false);
        assert!(tools.action(Device::Gamepad, false, None).is_none());
        assert!(!start.current(&tools, None));
    }

    #[test]
    fn native_usb_keeps_polling_without_pinning_more() {
        for microphone in [false, true] {
            let mut tools = Tools::default();
            let generation = tools.dualsense.begin(microphone);
            for attached in [false, true] {
                tools.dualsense.active.as_mut().unwrap().attached = attached;
                assert!(tools.pad_active() && tools.capture_active());
                assert!(!tools.needs_more_panel());
                assert_eq!(
                    tools.more_action().0,
                    if microphone { "mic" } else { "gamepad-2" }
                );
                assert!(tools.dualsense.accepts(generation));
            }
            tools.clear_offers();
            assert!(!tools.pad_active() && !tools.capture_active());
            assert!(!tools.dualsense.accepts(generation));
            assert_eq!(tools.more_action().0, "wrench");
        }
    }

    #[test]
    fn fresh_consent_and_generations_after_reconnect() {
        let mut ds = DualSense::default();
        let first = ds.begin(true);
        ds = ds.cleared();
        assert!(!ds.active() && !ds.available);
        let second = ds.begin(false);
        assert!(!ds.accepts(first) && ds.accepts(second));
        assert!(!ds.active.unwrap().microphone);
        ds.generation = u32::MAX;
        assert_ne!(ds.begin(false), 0);
    }
}
