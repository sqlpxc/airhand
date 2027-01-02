//! What the host can receive is independent of what the user chose to send.
//! In particular a new capability report must never start a capture.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Device {
    Gamepad,
    Mic,
    #[cfg(windows)]
    Camera,
}

impl Device {
    pub(super) const ALL: &'static [Self] = &[
        Self::Gamepad,
        Self::Mic,
        #[cfg(windows)]
        Self::Camera,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    Driver,
    Permission,
    Busy,
    Preparing,
    Failed,
}

impl Reason {
    fn label(self) -> &'static str {
        match self {
            Self::Driver => tr("缺驱动", "No driver"),
            Self::Permission => tr("无权限", "No access"),
            Self::Busy => tr("占用中", "In use"),
            Self::Preparing => tr("准备中", "Preparing"),
            Self::Failed => tr("不可用", "Unavailable"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Offer {
    Ready,
    // Wait for a new capability report, e.g. after driver installation.
    Blocked(Reason),
    // Some hosts only try to attach the device on an explicit request.
    Retry(Reason),
}

impl Offer {
    pub(super) fn can_start(self) -> bool {
        !matches!(self, Self::Blocked(_))
    }

    pub(super) fn mic(state: MicState) -> Option<Self> {
        use MicState::*;
        Some(match state {
            Ready => Self::Ready,
            Preparing => Self::Blocked(Reason::Preparing),
            NoDriver => Self::Blocked(Reason::Driver),
            Busy => Self::Blocked(Reason::Busy),
            Failed => Self::Blocked(Reason::Failed),
            Unsupported | Unknown(_) => return None,
        })
    }

    pub(super) fn mic_title(self, on: bool) -> &'static str {
        if on {
            return tr("关闭麦克风", "Stop mic");
        }
        match self {
            Self::Blocked(Reason::Driver) => tr("麦克风缺驱动", "Mic driver missing"),
            Self::Blocked(Reason::Busy) => tr("麦克风被占用", "Mic in use"),
            Self::Blocked(Reason::Preparing) => tr("麦克风准备中", "Mic preparing"),
            Self::Blocked(_) => tr("麦克风不可用", "Mic unavailable"),
            _ => tr("麦克风转发设置", "Microphone forwarding settings"),
        }
    }

    pub(super) fn gamepad(state: GamepadSupport) -> Option<Self> {
        use GamepadSupport::*;
        Some(match state {
            Ready => Self::Ready,
            NoDriver => Self::Blocked(Reason::Driver),
            NoPermission => Self::Blocked(Reason::Permission),
            Failed => Self::Retry(Reason::Failed),
            Unsupported | Unknown(_) => return None,
        })
    }

    #[cfg(windows)]
    pub(super) fn camera(state: CameraState, generation: u32) -> Option<Self> {
        use CameraState::*;
        // Only generation zero advertises a capability. An error on a
        // current, explicitly armed generation ends it but allows a retry.
        let reason = match state {
            Available if generation == 0 => return Some(Self::Ready),
            NoDriver => Reason::Driver,
            NoPermission => Reason::Permission,
            Busy => Reason::Busy,
            Failed => Reason::Failed,
            _ => return None,
        };
        Some(if generation == 0 {
            Self::Blocked(reason)
        } else {
            Self::Retry(reason)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Action {
    device: Device,
    offer: Offer,
    on: bool,
    generation: u32,
}

impl Tools {
    pub(super) fn action(
        &self,
        device: Device,
        stop_only: bool,
        _host: Option<Platform>,
    ) -> Option<Action> {
        let (offer, on, generation) = match device {
            Device::Gamepad => (self.gamepad_offer?, self.gamepad_enabled, 0),
            Device::Mic => (self.mic_offer?, self.mic_enabled(), self.mic_generation),
            #[cfg(windows)]
            Device::Camera => (
                self.camera_offer?,
                self.camera_enabled,
                self.camera_generation,
            ),
        };
        // Windows advertises camera support before trying to attach a USB
        // device. Only veto an idle start if BOTH independent driver probes
        // report the same missing usbip-win2. Neither grants camera support.
        #[cfg(windows)]
        let offer = if device == Device::Camera
            && !on
            && _host == Some(Platform::Windows)
            && offer == Offer::Ready
            && self.mic_offer == Some(Offer::Blocked(Reason::Driver))
            && self.gamepad_offer == Some(Offer::Blocked(Reason::Driver))
        {
            Offer::Blocked(Reason::Driver)
        } else {
            offer
        };
        (on || !stop_only).then_some(Action {
            device,
            offer,
            on,
            generation,
        })
    }
}

impl Action {
    // The remote mic can transition from Preparing to Ready while the user
    // clicks Stop. That must still stop the same capture, never a new one.
    fn current(self, tools: &Tools, platform: Option<Platform>) -> bool {
        tools
            .action(self.device, false, platform)
            .is_some_and(|now| {
                if self.on {
                    now.on && now.generation == self.generation
                } else {
                    self.offer.can_start() && now == self
                }
            })
    }

    pub(super) fn hint(self, platform: Option<Platform>) -> Option<&'static str> {
        let (Offer::Blocked(reason) | Offer::Retry(reason)) = self.offer else {
            return None;
        };
        Some(match (reason, self.device, platform) {
            (Reason::Driver, _, Some(Platform::Windows)) => tr(
                "请在对方「设置 → 组件」安装 usbip-win2。",
                "On the remote PC, install usbip-win2 in Airhand → Settings → Components.",
            ),
            (Reason::Driver | Reason::Permission, Device::Gamepad, Some(Platform::Linux)) => tr(
                "请在对方电脑检查 /dev/uinput 读写权限或启用 vhci-hcd。",
                "On the host, check read/write access to /dev/uinput or enable vhci-hcd.",
            ),
            #[cfg(windows)]
            (Reason::Driver | Reason::Permission, Device::Camera, Some(Platform::Linux)) => tr(
                "请在对方电脑检查 vhci-hcd、uvcvideo 和 USB/IP 挂载权限。",
                "On the host, check vhci-hcd, uvcvideo and USB/IP attach permissions.",
            ),
            (Reason::Driver | Reason::Permission, ..) => tr(
                "请检查对方电脑的虚拟设备驱动和使用权限。",
                "Check the virtual device driver and permissions on the host.",
            ),
            #[cfg(windows)]
            (Reason::Busy, Device::Camera, _) => tr(
                "请先在其他连接中停止摄像头转发。",
                "Stop camera forwarding in the other session first.",
            ),
            (Reason::Busy, ..) => tr(
                "请先在其他连接中停止麦克风转发。",
                "Stop mic forwarding in the other session first.",
            ),
            (Reason::Failed, Device::Mic, _) => tr(
                "对方无法打开虚拟麦克风，正在重试。",
                "The host couldn't open its virtual mic and is retrying.",
            ),
            (Reason::Failed, ..) => tr(
                "请检查对方的虚拟设备驱动后重试。",
                "The host couldn't attach the device. Check its driver and try again.",
            ),
            (Reason::Preparing, ..) => return None,
        })
    }

    pub(super) fn button(self, sid: u32, cx: &Context<Remote>) -> Button {
        let Self {
            device, offer, on, ..
        } = self;
        let (id, glyph, name, title, hint) = match device {
            Device::Gamepad => (
                "gamepad",
                "gamepad-2",
                tr("手柄", "Gamepad"),
                tr("转发手柄", "Forward gamepad"),
                tr(
                    "手柄和振动仅在前台生效，切回后恢复",
                    "Input and rumble pause while unfocused.",
                ),
            ),
            Device::Mic => (
                "mic",
                "mic",
                tr("麦克风", "Mic"),
                tr("转发麦克风", "Forward mic"),
                tr(
                    "默认麦克风在后台仍会转发，断开后停止",
                    "Default mic stays on in the background until disconnect.",
                ),
            ),
            #[cfg(windows)]
            Device::Camera => (
                "camera",
                "video",
                tr("摄像头", "Camera"),
                tr("转发摄像头", "Forward camera"),
                tr(
                    "对方按需使用首个摄像头，后台仍可用",
                    "First camera on demand, even in the background.",
                ),
            ),
        };
        // Preparing the remote microphone must not disable its Stop action.
        if !on && let Offer::Blocked(reason) = offer {
            return menu::unavailable(cx, id, glyph, name, reason.label());
        }
        self.bind(sid, help(setting(cx, id, title, on), hint, cx), cx)
    }

    pub(super) fn bind(self, sid: u32, button: Button, cx: &Context<Remote>) -> Button {
        button.on_click(cx.listener(move |this, _, w, cx| {
            // Never turn a queued Stop click into a new grant, or use an
            // old button after the host retracts its offer.
            if this.sid() != Some(sid)
                || !w.is_window_active()
                || !this.in_control_mode()
                || !self.current(&this.tools, this.platform)
            {
                return;
            }
            w.focus(&this.focus, cx);
            if !self.on && !this.can_capture_input(w) {
                return;
            }
            match (self.device, self.on) {
                (Device::Gamepad, false) => this.start_input(w, GameInput::Pads, cx),
                (Device::Gamepad, true) => {
                    this.tools.stop_gamepads();
                }
                (Device::Mic, false) => this.start_mic(sid),
                (Device::Mic, true) => this.stop_mic(),
                #[cfg(windows)]
                (Device::Camera, false) => this.start_camera(sid),
                #[cfg(windows)]
                (Device::Camera, true) => this.stop_camera(),
            }
            cx.notify();
        }))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::CameraState;
    use super::{Device, GamepadSupport, MicState, Offer, Platform, Reason, Tools};

    #[test]
    fn missing_or_unsupported_offers_never_create_controls() {
        let mut tools = Tools::default();
        for &device in Device::ALL {
            assert!(
                tools
                    .action(device, false, Some(Platform::Windows))
                    .is_none()
            );
        }
        for state in [MicState::Unsupported, MicState::Unknown(99)] {
            assert_eq!(Offer::mic(state), None);
        }
        for state in [GamepadSupport::Unsupported, GamepadSupport::Unknown(99)] {
            assert_eq!(Offer::gamepad(state), None);
        }
        tools.gamepad_offer = Offer::gamepad(GamepadSupport::Ready);
        tools.mic_offer = Offer::mic(MicState::Ready);
        #[cfg(windows)]
        {
            tools.camera_offer = Offer::camera(CameraState::Available, 0);
        }
        for &device in Device::ALL {
            assert!(tools.action(device, false, None).unwrap().offer.can_start());
            assert!(tools.action(device, true, None).is_none());
        }
        tools.clear_offers();
        for &device in Device::ALL {
            assert!(tools.action(device, false, None).is_none());
        }
    }

    #[test]
    fn releasing_foreground_input_keeps_session_switches_but_revocation_clears_them() {
        let mut tools = Tools {
            mic_offer: Some(Offer::Ready),
            mic_generation: 3,
            gamepad_offer: Some(Offer::Ready),
            gamepad_enabled: true,
            #[cfg(windows)]
            camera_offer: Some(Offer::Ready),
            #[cfg(windows)]
            camera_generation: 7,
            #[cfg(windows)]
            camera_enabled: true,
            ..Default::default()
        };
        let mic = tools.action(Device::Mic, false, None).unwrap();
        let stop_pads = tools.action(Device::Gamepad, true, None).unwrap();
        #[cfg(windows)]
        let stop_camera = tools.action(Device::Camera, true, None).unwrap();

        tools.release_input();
        tools.release_input(); // blur and visibility can arrive together
        assert!(tools.forwarding_enabled());
        assert!(mic.current(&tools, None));
        assert!(stop_pads.current(&tools, None));
        assert!(tools.stop_gamepads());
        assert!(!stop_pads.current(&tools, None));
        #[cfg(windows)]
        assert!(stop_camera.current(&tools, None));

        tools.clear_offers();
        assert!(!tools.forwarding_enabled());
        tools.mic_offer = Some(Offer::Ready);
        assert!(!mic.current(&tools, None));
        #[cfg(windows)]
        assert!(!stop_camera.current(&tools, None));
    }

    #[test]
    fn temporary_reports_are_visible_but_cannot_enable_capture() {
        for (state, reason) in [
            (MicState::Preparing, Reason::Preparing),
            (MicState::NoDriver, Reason::Driver),
            (MicState::Busy, Reason::Busy),
            (MicState::Failed, Reason::Failed),
        ] {
            let offer = Offer::mic(state).unwrap();
            assert_eq!(offer, Offer::Blocked(reason));
            assert!(!offer.can_start());
        }
        let linux = Some(Platform::Linux);
        let mut tools = Tools {
            gamepad_offer: Offer::gamepad(GamepadSupport::Ready),
            ..Default::default()
        };
        let start = tools.action(Device::Gamepad, false, linux).unwrap();
        for state in [GamepadSupport::NoDriver, GamepadSupport::NoPermission] {
            tools.gamepad_offer = Offer::gamepad(state);
            let blocked = tools.action(Device::Gamepad, false, linux).unwrap();
            assert!(!blocked.current(&tools, linux));
            assert!(!start.current(&tools, linux));
            assert!(blocked.hint(linux).unwrap().contains("/dev/uinput"));
        }
        tools.gamepad_offer = Offer::gamepad(GamepadSupport::Failed);
        let retry = tools.action(Device::Gamepad, false, linux).unwrap();
        assert_eq!(retry.offer, Offer::Retry(Reason::Failed));
        assert!(retry.current(&tools, linux));
        assert!(!tools.forwarding_enabled());
    }

    #[cfg(windows)]
    #[test]
    fn only_a_failed_camera_request_allows_manual_retry() {
        use CameraState::*;
        for state in [Ready, Streaming, Unknown(99), Unsupported] {
            assert_eq!(Offer::camera(state, 0), None);
        }
        for state in [NoDriver, NoPermission, Busy, Failed] {
            let offer = Offer::camera(state, 0).unwrap();
            assert!(!offer.can_start());
            assert!(Offer::camera(state, 7).unwrap().can_start());
        }
        let mut tools = Tools {
            camera_offer: Some(Offer::Ready),
            camera_generation: 7,
            camera_enabled: true,
            ..Default::default()
        };
        let stop = tools.action(Device::Camera, true, None).unwrap();
        tools.camera_enabled = false;
        assert!(!stop.current(&tools, None));
        tools.camera_generation += 1;
        tools.camera_enabled = true;
        assert!(!stop.current(&tools, None));
    }

    #[cfg(windows)]
    #[test]
    fn shared_driver_hint_is_windows_only_and_cannot_grant_camera_access() {
        let win = Some(Platform::Windows);
        let mut tools = Tools {
            mic_offer: Offer::mic(MicState::NoDriver),
            gamepad_offer: Offer::gamepad(GamepadSupport::NoDriver),
            ..Default::default()
        };
        assert!(tools.action(Device::Camera, false, win).is_none());
        tools.camera_offer = Offer::camera(CameraState::Available, 0);
        let mic = tools.action(Device::Mic, false, win).unwrap();
        assert!(mic.hint(win).unwrap().contains("usbip-win2"));
        for &device in Device::ALL {
            let action = tools.action(device, false, win).unwrap();
            assert_eq!(action.hint(win), mic.hint(win));
            assert!(!action.offer.can_start());
        }
        let linux = Some(Platform::Linux);
        assert!(
            tools
                .action(Device::Camera, false, linux)
                .unwrap()
                .offer
                .can_start()
        );
        tools.mic_offer = Offer::mic(MicState::Ready);
        assert!(
            tools
                .action(Device::Camera, false, win)
                .unwrap()
                .offer
                .can_start()
        );
        assert!(
            !tools
                .action(Device::Gamepad, false, win)
                .unwrap()
                .offer
                .can_start()
        );
        assert!(!tools.forwarding_enabled());
    }
}
