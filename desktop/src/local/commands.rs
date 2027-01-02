use super::*;
use airhand_host::status::HostChoice;
use airhand_link::lan::NAMESPACE;
use std::collections::BTreeSet;

// A host can reject a write. Never display a requested permission as
// effective until its own status field changes.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Field {
    Service,
    Code(String),
    Pairing(String),
    Paired(String),
    View,
    Lock,
    Terminal,
    #[cfg(any(windows, target_os = "macos"))]
    Files,
    Sleep,
    Autostart,
    #[cfg(target_os = "linux")]
    Wayland,
    #[cfg(windows)]
    Usb,
    #[cfg(windows)]
    Gpu,
    #[cfg(any(windows, target_os = "macos"))]
    Privacy,
}

impl Field {
    fn of(action: &Action) -> Option<Self> {
        Some(match action {
            Action::StartService => Self::Service,
            Action::NewCode { server } => Self::Code(server.clone()),
            Action::NewPairing { server } => Self::Pairing(server.clone()),
            Action::ForgetPaired { server } => Self::Paired(server.clone()),
            Action::SetViewOnly { .. } => Self::View,
            Action::SetLockOnEnd { .. } => Self::Lock,
            Action::SetRemoteTerminal { .. } => Self::Terminal,
            #[cfg(any(windows, target_os = "macos"))]
            Action::SetRemoteFiles { .. } => Self::Files,
            Action::SetPreventSleep { .. } => Self::Sleep,
            Action::SetAutostart { .. } => Self::Autostart,
            #[cfg(target_os = "linux")]
            Action::SetWaylandMode { .. } => Self::Wayland,
            #[cfg(windows)]
            Action::SetUsbKeyboardMouse { .. } => Self::Usb,
            #[cfg(windows)]
            Action::SetVirtualDisplayGpu { .. } => Self::Gpu,
            #[cfg(any(windows, target_os = "macos"))]
            Action::SetPrivacySettings { .. } => Self::Privacy,
            _ => return None,
        })
    }

    pub(super) fn changed(&self, before: &HostView, after: &HostView) -> bool {
        if before.runtime != after.runtime {
            return true;
        }
        match self {
            Self::Service => false,
            Self::Code(server) | Self::Pairing(server) | Self::Paired(server) => {
                let (Some(a), Some(b)) = (before.relay(server), after.relay(server)) else {
                    return true;
                };
                a.choice != b.choice
                    || a.server != b.server
                    || a.code != b.code
                    || (matches!(self, Self::Pairing(_))
                        && (a.pairing != b.pairing || a.pairing_locked != b.pairing_locked))
                    || (matches!(self, Self::Paired(_)) && a.paired != b.paired)
            }
            Self::View => before.view_only != after.view_only,
            Self::Lock => before.lock_on_end != after.lock_on_end,
            Self::Terminal => before.remote_terminal != after.remote_terminal,
            #[cfg(any(windows, target_os = "macos"))]
            Self::Files => before.remote_files != after.remote_files,
            Self::Sleep => before.prevent_sleep != after.prevent_sleep,
            Self::Autostart => before.autostart != after.autostart,
            #[cfg(target_os = "linux")]
            Self::Wayland => before.wayland_mode != after.wayland_mode,
            #[cfg(windows)]
            Self::Usb => before.usb_keyboard_mouse != after.usb_keyboard_mouse,
            #[cfg(windows)]
            Self::Gpu => before.virtual_display_gpu != after.virtual_display_gpu,
            #[cfg(any(windows, target_os = "macos"))]
            Self::Privacy => {
                before.privacy_settings.map(|v| v.revision)
                    != after.privacy_settings.map(|v| v.revision)
            }
        }
    }
}

pub(super) enum Progress {
    Waiting { _timer: Task<()> },
    TimedOut,
}

/// A prompt is asynchronous. Bind it to the registration (including pin)
/// and the credentials or sessions the user actually saw, not a list index.
#[derive(Clone, PartialEq, Eq)]
enum Target {
    Device,
    #[cfg(any(windows, target_os = "macos"))]
    FileAccess,
    Credentials(RelayView),
    Connections {
        choice: HostChoice,
        controllers: BTreeSet<u64>,
        terminals: BTreeSet<u32>,
    },
    Terminal(terminals::Target),
}

impl Target {
    fn of(action: &Action, view: &HostView) -> Option<Self> {
        Some(match action {
            #[cfg(any(windows, target_os = "macos"))]
            Action::SetRemoteFiles { on } => {
                if view.view_only != Some(false) || view.remote_files != Some(!*on) {
                    return None;
                }
                Self::FileAccess
            }
            Action::NewCode { server }
            | Action::NewPairing { server }
            | Action::ForgetPaired { server } => {
                let relay = view.relay(server)?;
                if !relay.ready()
                    || (matches!(action, Action::NewCode { .. }) && relay.code.is_none())
                    || (matches!(action, Action::ForgetPaired { .. }) && relay.paired == 0)
                {
                    return None;
                }
                Self::Credentials(relay.clone())
            }
            Action::KickRelay { server } => {
                let choice = view.relay(server)?.choice.clone();
                let controllers: BTreeSet<_> = view
                    .controllers
                    .iter()
                    .filter(|c| c.relay == *server)
                    .map(|c| c.id)
                    .collect();
                let terminals: BTreeSet<_> = view
                    .terminals
                    .iter()
                    .filter(|t| t.relay == *server)
                    .map(|t| t.number)
                    .collect();
                if controllers.is_empty() && terminals.is_empty() {
                    return None;
                }
                Self::Connections {
                    choice,
                    controllers,
                    terminals,
                }
            }
            Action::EndTerminal { number } => Self::Terminal(terminals::Target::of(view, *number)?),
            _ => Self::Device,
        })
    }

    fn server(&self) -> Option<&str> {
        match self {
            Self::Device => None,
            #[cfg(any(windows, target_os = "macos"))]
            Self::FileAccess => None,
            Self::Credentials(relay) => Some(relay.choice.namespace()),
            Self::Connections { choice, .. } => Some(choice.namespace()),
            Self::Terminal(target) => Some(target.choice.namespace()),
        }
    }

    fn current(&self, action: &Action, local: &Local) -> bool {
        if matches!(self, Self::Device) {
            return true;
        }
        if Self::of(action, &local.state).as_ref() != Some(self) {
            return false;
        }
        let latest = local.shell.hub.borrow();
        match self {
            Self::Credentials(relay) => {
                !local.rotating(relay.choice.namespace())
                    && latest.relay_view(relay.choice.namespace()).as_ref() == Some(relay)
            }
            Self::Terminal(target) => local.area == Area::Terminals && target.current(&latest),
            #[cfg(any(windows, target_os = "macos"))]
            Self::FileAccess => Self::of(action, &HostView::of(&latest)).as_ref() == Some(self),
            Self::Connections { .. } => {
                Self::of(action, &HostView::of(&latest)).as_ref() == Some(self)
            }
            Self::Device => true,
        }
    }
}

/// Drop the response task on the first invalidating status update. A relay
/// disappearing and later returning with identical values can't revive it.
pub(super) struct Confirmation {
    action: Action,
    target: Target,
    _answer: Task<()>,
}

impl Confirmation {
    pub fn valid(&self, next: &HostView) -> bool {
        Target::of(&self.action, next).as_ref() == Some(&self.target)
    }
}

impl Local {
    pub(super) fn pending(&self, field: Field) -> bool {
        matches!(self.progress.get(&field), Some(Progress::Waiting { .. }))
    }

    pub(super) fn feedback(&self, field: Field, cx: &App) -> Option<Div> {
        Some(match self.progress.get(&field)? {
            Progress::Waiting { .. } => note(tr("正在等待本机确认…", "Waiting for the host…")),
            Progress::TimedOut => note(tr(
                "本机未确认更改，请重试。",
                "The host hasn’t confirmed the change. Try again.",
            ))
            .text_color(cx.theme().danger),
        })
    }

    pub(super) fn button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        action: Action,
        cx: &mut Context<Self>,
    ) -> Button {
        let busy = Field::of(&action).is_some_and(|key| self.pending(key));
        let target = Target::of(&action, &self.state);
        Button::new(id)
            .label(label)
            .disabled(busy || target.is_none())
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(target) = &target {
                    this.request_for(action.clone(), target.clone(), window, cx);
                }
            }))
    }

    pub(super) fn choice(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        active: bool,
        action: Action,
        cx: &mut Context<Self>,
    ) -> Button {
        // Don't resubmit the current value (and then wait for a change that
        // can never arrive), but keep the selection at full contrast.
        let button = if active {
            Button::new(id).label(label).primary()
        } else {
            self.button(id, label, action, cx)
        };
        button.small().toggled(active)
    }

    pub(super) fn toggle(
        &self,
        title: &'static str,
        hint: &'static str,
        checked: bool,
        enabled: bool,
        action: Action,
        cx: &mut Context<Self>,
    ) -> Div {
        let field = Field::of(&action);
        let busy = field.clone().is_some_and(|key| self.pending(key));
        // The privacy card has a single status for the entire group.
        #[cfg(any(windows, target_os = "macos"))]
        let field = field.filter(|key| *key != Field::Privacy);
        row()
            .w_full()
            .gap_4()
            .py_1()
            .child(description(title, hint).children(field.and_then(|key| self.feedback(key, cx))))
            .child(
                Switch::new(title)
                    .accessibility_label(title)
                    .checked(checked)
                    .disabled(!enabled || busy)
                    .on_change(cx.listener(move |this, _, window, cx| {
                        this.request(action.clone(), window, cx)
                    })),
            )
    }

    pub(super) fn request(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = Target::of(&action, &self.state) {
            self.request_for(action, target, window, cx);
        }
    }

    fn request_for(
        &mut self,
        action: Action,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !target.current(&action, self) {
            return;
        }
        if let Some((title, detail, confirm)) = confirmation(&action) {
            if self.confirmation.is_some() {
                return;
            }
            let title = match target.server() {
                Some(server) => format!("{}  ·  {title}", access::endpoint_name(server)),
                None => title,
            };
            let answer = window.prompt(
                PromptLevel::Warning,
                &title,
                Some(detail),
                &[
                    PromptButton::cancel(tr("取消", "Cancel")),
                    PromptButton::new(confirm),
                ],
                cx,
            );
            let response = cx.spawn(async move |this, cx| {
                let approved = matches!(answer.await, Ok(1));
                let _ = this.update(cx, |this, cx| {
                    if let Some(prompt) = this.confirmation.take()
                        && approved
                        && prompt.target.current(&prompt.action, this)
                    {
                        this.send(prompt.action, cx);
                    }
                });
            });
            self.confirmation = Some(Confirmation {
                action,
                target,
                _answer: response,
            });
        } else {
            self.send(action, cx);
        }
    }

    fn send(&mut self, action: Action, cx: &mut Context<Self>) {
        if (self.state.runtime != HostRuntime::Running
            || self.shell.hub.borrow().runtime() != HostRuntime::Running)
            && !matches!(action, Action::StartService | Action::Uninstall)
        {
            return;
        }
        if let Some(field) = Field::of(&action) {
            if self.pending(field.clone()) {
                return;
            }
            if let Field::Code(server) | Field::Pairing(server) = &field {
                if self
                    .reveal
                    .as_ref()
                    .is_some_and(|(address, _)| address == server)
                {
                    self.reveal = None;
                }
                if self
                    .copied
                    .as_ref()
                    .is_some_and(|(address, _, _)| address == server)
                {
                    self.copied = None;
                }
            }
            let waiting = field.clone();
            let timer = cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(15))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.progress.insert(waiting, Progress::TimedOut);
                    cx.notify();
                });
            });
            self.progress
                .insert(field, Progress::Waiting { _timer: timer });
            cx.notify();
        }
        self.shell.action(action);
    }
}

fn confirmation(action: &Action) -> Option<(String, &'static str, &'static str)> {
    let (title, detail, confirm) = match action {
        Action::NewCode { .. } => (
            tr("更换控制码？", "Change the control code?"),
            tr(
                "此服务器上的旧码立即失效，当前连接和终端会结束。设备下次通过此服务器连接时要重新配对。",
                "On this relay, the old code stops working immediately, connections and terminals end, and devices will need to pair again.",
            ),
            tr("更换控制码", "Change code"),
        ),
        Action::NewPairing { .. } => (
            tr("更换配对码？", "Change the pairing code?"),
            tr(
                "此共享方式的旧配对码将失效，暂停的配对会恢复。已配对的设备不受影响。",
                "The old pairing code for this connection method will stop working. This resumes paused pairing without forgetting paired devices.",
            ),
            tr("更换配对码", "Change pairing code"),
        ),
        Action::ForgetPaired { server } if server == NAMESPACE => (
            tr(
                "忘掉所有局域网配对设备？",
                "Forget all devices paired over LAN?",
            ),
            tr(
                "下次通过局域网连接时，所有设备都要重新输入配对码。其他共享方式不受影响。",
                "All devices will need the LAN pairing code next time they connect directly. Relay pairings are unchanged.",
            ),
            tr("全部忘掉", "Forget all"),
        ),
        Action::ForgetPaired { .. } => (
            tr("忘掉所有已配对设备？", "Forget all paired devices?"),
            tr(
                "下次通过此服务器连接时，所有设备都要重新输入配对码。",
                "Every device will need the pairing code next time it connects through this relay.",
            ),
            tr("全部忘掉", "Forget all"),
        ),
        Action::KickRelay { server } if server == NAMESPACE => (
            tr("断开所有局域网连接？", "Disconnect all LAN devices?"),
            tr(
                "仅结束局域网直连的远程连接和终端。",
                "This ends remote connections and running terminals on LAN only.",
            ),
            tr("全部断开", "Disconnect all"),
        ),
        Action::KickRelay { .. } => (
            tr(
                "断开此服务器上的所有连接？",
                "Disconnect all devices on this relay?",
            ),
            tr(
                "仅结束此服务器上的所有远程连接和仍在运行的远程终端。",
                "This ends all remote connections and running remote terminals on this relay only.",
            ),
            tr("全部断开", "Disconnect all"),
        ),
        Action::EndTerminal { number } => {
            return Some((
                format!("{} #{number}", tr("结束终端", "End terminal")),
                tr(
                    "终端里的程序也会结束。若要保留任务，请取消并仅关闭查看。",
                    "Programs in this terminal will stop. To keep them running, cancel and close only the viewer.",
                ),
                tr("结束终端", "End terminal"),
            ));
        }
        Action::SetViewOnly { on: true } => (
            tr("仅允许观看？", "Allow viewing only?"),
            tr(
                "立即禁用远程操作和剪贴板同步，并结束所有文件管理、远程终端、应用和扩展屏会话。",
                "This blocks remote input and clipboard sync and ends all file manager, terminal, remote app and wireless display sessions.",
            ),
            tr("仅允许观看", "Allow viewing only"),
        ),
        Action::SetViewOnly { on: false } => (
            tr("恢复远程控制？", "Allow remote control?"),
            tr(
                "已配对的设备可以操作本机，文件管理器和远程终端将沿用原有设置。",
                "Paired devices will be able to control this computer. The previous file manager and terminal settings will apply.",
            ),
            tr("允许控制", "Allow control"),
        ),
        #[cfg(any(windows, target_os = "macos"))]
        Action::SetRemoteFiles { on: true } => (
            tr("允许文件管理器？", "Allow the file manager?"),
            tr(
                "已配对的设备无需打开远程桌面，就能浏览本机共享文件夹、收发文件、新建文件夹和重命名。",
                "Paired devices can browse shared folders, transfer files, create folders and rename items without opening a remote desktop.",
            ),
            tr("允许", "Allow"),
        ),
        #[cfg(any(windows, target_os = "macos"))]
        Action::SetRemoteFiles { on: false } => (
            tr("停用文件管理器？", "Disable the file manager?"),
            tr(
                "将立即断开所有文件管理器会话，停止其中的传输。远程桌面的剪贴板同步不受影响。",
                "All file manager sessions and their transfers will end immediately. Desktop clipboard sync will stay unchanged.",
            ),
            tr("停用", "Disable"),
        ),
        Action::SetRemoteTerminal { on: true } => (
            tr("允许远程终端？", "Allow remote terminals?"),
            tr(
                "已配对的设备可以用当前登录用户的身份执行命令。",
                "Paired devices will be able to run commands as the signed-in user.",
            ),
            tr("允许", "Allow"),
        ),
        Action::SetRemoteTerminal { on: false } => (
            tr("停用远程终端？", "Disable remote terminals?"),
            tr(
                "这会结束所有终端及其中仍在运行的程序。",
                "All terminals and the programs running in them will end.",
            ),
            tr("停用", "Disable"),
        ),
        #[cfg(target_os = "linux")]
        Action::SetWaylandMode {
            mode: airhand_host::config::wayland::Mode::Wlr,
        } => (
            tr("启用原生 wlr？", "Enable native wlr?"),
            tr(
                "这会清除已保存的授权。系统支持时，已认证的控制端无需本机确认即可查看所有屏幕和操作键鼠。",
                "This clears saved approvals. On supported systems, authenticated controllers can view all screens and use the keyboard and mouse without a local prompt.",
            ),
            tr("启用 wlr", "Enable wlr"),
        ),
        #[cfg(target_os = "linux")]
        Action::SetWaylandMode { .. } => (
            tr("更改共享方式？", "Change sharing mode?"),
            tr(
                "这会清除保存的 Wayland 共享授权，下次连接时生效。",
                "This clears saved Wayland approvals. The new mode applies on the next connection.",
            ),
            tr("更改", "Change"),
        ),
        #[cfg(any(windows, target_os = "macos"))]
        Action::SetPrivacySettings {
            change: privacy::Change::Policy(airhand_host::config::PrivacyPolicy::Disabled),
        } => (
            tr("禁止使用防窥模式？", "Disallow privacy mode?"),
            tr(
                "正在使用的防窥模式会立即退出，本机屏幕会恢复显示。",
                "If privacy mode is active, the local screen will become visible immediately.",
            ),
            tr("禁止使用", "Disallow"),
        ),
        #[cfg(windows)]
        Action::SetPrivacySettings {
            change: privacy::Change::Image(None),
        } => (
            tr("移除防窥图片？", "Remove privacy image?"),
            tr(
                "这台电脑的所有用户将改用纯黑背景。",
                "The privacy screen will use a black background for everyone on this computer.",
            ),
            tr("移除", "Remove"),
        ),
        #[cfg(windows)]
        Action::SetPrivacySettings {
            change: privacy::Change::Image(Some(_)),
        } => (
            tr("使用这张防窥图片？", "Use this privacy image?"),
            tr(
                "这张图片会替换原有背景，所有使用此安装的用户都会在本机屏幕上看到它。",
                "This replaces the existing background. Everyone using this installation will see the image on the local screen.",
            ),
            tr("使用图片", "Use image"),
        ),
        // Uninstall has its own macOS confirmation describing exactly what will be removed.
        _ => return None,
    };
    Some((title.to_owned(), detail, confirm))
}

#[cfg(test)]
mod tests {
    use super::{Action, Field, HostView, NAMESPACE, ServerState, Target, access};
    use airhand_host::{
        config::{HostRelay, ServerChoice},
        status::{AppStatus, RelayStatus},
    };
    use airhand_link::host::terminal::LocalTerm;

    const A: &str = "a.example:443";
    const B: &str = "b.example:443";

    fn state() -> AppStatus {
        let mut app = AppStatus::default();
        for server in [A, B] {
            let mut relay = RelayStatus::new(HostRelay {
                choice: ServerChoice::new(server, "").unwrap(),
                enabled: true,
            });
            relay.server = ServerState::Connected;
            relay.code = Some(123456);
            relay.pairing = Some("001122".to_owned());
            relay.paired = 1;
            app.host.relays.push(relay);
        }
        app
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn file_manager_confirmation_expires_on_view_only_or_permission_change() {
        let mut app = state();
        app.host.view_only = Some(false);
        app.host.remote_files = Some(false);
        let action = Action::SetRemoteFiles { on: true };
        let field = Field::of(&action).unwrap();
        let before = HostView::of(&app);
        assert!(Target::of(&action, &before).is_some());
        app.host.remote_terminal = Some(true);
        assert!(!field.changed(&before, &HostView::of(&app)));
        app.host.view_only = Some(true);
        assert!(Target::of(&action, &HostView::of(&app)).is_none());
        app.host.view_only = Some(false);
        app.host.remote_files = Some(true);
        assert!(field.changed(&before, &HostView::of(&app)));
        assert!(Target::of(&action, &HostView::of(&app)).is_none());
    }

    #[test]
    fn lan_can_manage_pairing_but_never_request_a_control_code() {
        let mut app = AppStatus::default();
        app.host.lan.settings.enabled = true;
        app.host.lan.server = ServerState::Connected;
        app.host.lan.pairing_locked = true;
        app.host.lan.paired = 1;
        let view = HostView::of(&app);
        let new_pairing = Action::NewPairing {
            server: NAMESPACE.into(),
        };
        let target = Target::of(&new_pairing, &view).unwrap();
        let forget = Action::ForgetPaired {
            server: NAMESPACE.into(),
        };
        let new_code = Action::NewCode {
            server: NAMESPACE.into(),
        };
        assert!(Target::of(&forget, &view).is_some());
        assert!(Target::of(&new_code, &view).is_none());
        app.host.lan.settings.port += 1;
        assert!(Target::of(&new_pairing, &HostView::of(&app)).as_ref() != Some(&target));
        app.host.lan.settings.enabled = false;
        assert!(Target::of(&new_pairing, &HostView::of(&app)).is_none());
    }

    #[test]
    fn lan_disconnect_and_terminal_view_are_scoped_to_the_listener() {
        let mut app = state();
        app.host.lan.settings.enabled = true;
        app.host.lan.server = ServerState::Connected;
        app.host.terminals.push(LocalTerm {
            relay: NAMESPACE.into(),
            number: 7,
            name: "phone".into(),
            attached: false,
        });
        let kick = Action::KickRelay {
            server: NAMESPACE.into(),
        };
        let view = HostView::of(&app);
        let group = Target::of(&kick, &view).unwrap();
        let terminal = super::terminals::Target::of(&view, 7).unwrap();
        app.host.relays.clear();
        assert!(terminal.current(&app));
        assert!(Target::of(&kick, &HostView::of(&app)).as_ref() == Some(&group));
        app.host.lan.settings.port += 1;
        assert!(!terminal.current(&app));
        assert!(Target::of(&kick, &HostView::of(&app)).as_ref() != Some(&group));
        app.host.lan.settings.enabled = false;
        assert!(Target::of(&kick, &HostView::of(&app)).is_none());
    }

    #[test]
    fn rotation_and_forget_feedback_are_scoped_to_one_relay_and_field() {
        let mut app = state();
        let before = HostView::of(&app);
        let pairing = Field::of(&Action::NewPairing { server: B.into() }).unwrap();
        let code = Field::of(&Action::NewCode { server: B.into() }).unwrap();
        let paired = Field::of(&Action::ForgetPaired { server: B.into() }).unwrap();
        assert!(pairing != Field::Pairing(A.into()));
        app.host.relays[0].pairing_locked = true;
        app.host.relays[0].paired = 0;
        app.host.relays[0].code = Some(654321);
        app.host.relays.reverse();
        let reordered = HostView::of(&app);
        assert!(!pairing.changed(&before, &reordered));
        assert!(!code.changed(&before, &reordered));
        assert!(!paired.changed(&before, &reordered));
        assert!(access::same_codes(before.relay(B), reordered.relay(B)));
        assert!(!access::same_codes(before.relay(B), reordered.relay(A)));

        app.host.relays[0].pairing_locked = true;
        let locked = HostView::of(&app);
        assert!(pairing.changed(&before, &locked));
        assert!(!code.changed(&before, &locked));
        assert!(!paired.changed(&before, &locked));
        assert!(!access::same_codes(before.relay(B), locked.relay(B)));
        app.host.relays[0].paired = 0;
        assert!(paired.changed(&before, &HostView::of(&app)));
        app.host.relays[0].relay.enabled = false;
        assert!(code.changed(&before, &HostView::of(&app)));
    }

    #[test]
    fn prompts_and_visible_codes_do_not_follow_a_replacement_registration() {
        let mut app = state();
        let before = HostView::of(&app);
        let action = Action::NewCode { server: B.into() };
        let target = Target::of(&action, &before).unwrap();
        assert_eq!(target.server(), Some(B));
        app.host.relays.reverse();
        assert!(Target::of(&action, &HostView::of(&app)).as_ref() == Some(&target));
        app.host.relays[0].relay.choice.fingerprint = "ab".repeat(32);
        let repinned = HostView::of(&app);
        assert!(Target::of(&action, &repinned).as_ref() != Some(&target));
        assert!(!access::same_codes(before.relay(B), repinned.relay(B)));
        app.host.relays[0].relay.choice.fingerprint.clear();
        app.host.relays[0].code = Some(654321);
        let rotated = HostView::of(&app);
        assert!(Target::of(&action, &rotated).as_ref() != Some(&target));
        assert!(!access::same_codes(before.relay(B), rotated.relay(B)));
        app.host.relays[0].server = ServerState::Connecting;
        let offline = HostView::of(&app);
        assert!(Target::of(&action, &offline).is_none());
        assert!(!access::same_codes(before.relay(B), offline.relay(B)));
    }

    #[test]
    fn terminal_summary_counts_attached_and_background_per_source() {
        let mut app = state();
        for (number, relay, attached) in [
            (1, A, true),
            (2, A, false),
            (3, B, false),
            (4, NAMESPACE, true),
        ] {
            app.host.terminals.push(LocalTerm {
                number,
                relay: relay.into(),
                name: "guest".into(),
                attached,
            });
        }
        let view = HostView::of(&app);
        assert_eq!(super::terminals::counts(&view, A), (1, 1));
        assert_eq!(super::terminals::counts(&view, B), (0, 1));
        assert_eq!(super::terminals::counts(&view, NAMESPACE), (1, 0));
        assert_eq!(super::terminals::counts(&view, "unknown"), (0, 0));
    }

    #[test]
    fn disconnect_and_terminal_prompts_cannot_target_new_sessions() {
        let mut app = state();
        let term = |server: &str, number| LocalTerm {
            relay: server.to_owned(),
            number,
            name: "guest".to_owned(),
            attached: false,
        };
        app.host.terminals = vec![term(A, 1), term(B, 2)];
        let before = HostView::of(&app);
        let kick = Action::KickRelay { server: B.into() };
        let end = Action::EndTerminal { number: 2 };
        let group = Target::of(&kick, &before).unwrap();
        let terminal = Target::of(&end, &before).unwrap();
        assert_eq!(group.server(), Some(B));
        assert_eq!(terminal.server(), Some(B));
        app.host.terminals.push(term(A, 3));
        assert!(Target::of(&kick, &HostView::of(&app)).as_ref() == Some(&group));
        app.host.terminals[1] = term(A, 2);
        app.host.terminals.push(term(B, 4));
        let after = HostView::of(&app);
        assert!(Target::of(&kick, &after).as_ref() != Some(&group));
        assert!(Target::of(&end, &after).as_ref() != Some(&terminal));
    }
}
