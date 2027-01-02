use airhand_host::management::PermissionPane;

use super::*;

#[cfg(target_os = "linux")]
fn wayland_status(d: airhand_host::runtime::wayland::Diagnostic) -> String {
    use airhand_host::runtime::wayland::Approval::*;
    let reason = match d.phase {
        WlrFallback => tr(
            "没有原生 wlr 采集协议，已改为每次询问。可尝试「记住授权」。",
            "Native wlr is unavailable. Asking each time; try Remember approval.",
        ),
        VirtualUnavailable => tr(
            "系统门户没有提供虚拟屏。可使用独立的 airhand-headless 桌面。",
            "The portal did not provide a virtual monitor. Try an airhand-headless desktop.",
        ),
        Unsupported => tr(
            "授权恢复需要 RemoteDesktop v2 或 ScreenCast v4 及支持的桌面门户。",
            "Remembering requires RemoteDesktop v2 or ScreenCast v4 and a supporting backend.",
        ),
        Unsaved => tr(
            "未保存授权。请检查配对记录和配置目录写入权限。",
            "Approval not saved. Check the pairing and config directory permissions.",
        ),
        Requesting if d.restoring => tr(
            "正在使用已有授权申请共享，系统仍可能要求确认。",
            "Requesting a restore. The desktop may still ask for permission.",
        ),
        Requesting => tr(
            "首次共享或授权已失效。请在系统弹窗中勾选记住选择。",
            "No saved approval. Select Remember in the system prompt if available.",
        ),
        Saved if d.restoring => tr(
            "已提交上次授权并保存新授权。是否需要确认由桌面决定。",
            "Submitted previous approval and saved the new one. The desktop decides whether to prompt.",
        ),
        Saved => tr(
            "已保存授权。请从控制端正常断开，再以同一设备和访问模式连接。",
            "Approval saved. Disconnect on the controller and reconnect with the same device and access mode.",
        ),
        NoToken => tr(
            "系统没有返回可恢复的授权。请检查系统弹窗中的「记住该选择」和门户后端。",
            "No restore token returned. Check Remember in the system prompt and the portal backend.",
        ),
        Cancelled => tr("本机取消了共享。", "Sharing was cancelled locally."),
        Revoked => tr(
            "系统已停止共享，下次连接需要重新批准。",
            "The desktop stopped sharing. Reconnect to approve again.",
        ),
        Failed => tr(
            "共享中断，请检查桌面门户、PipeWire 和 GStreamer 采集插件。",
            "Sharing interrupted. Check the desktop portal, PipeWire and GStreamer capture plugin.",
        ),
    };
    if d.version == 0 {
        return reason.into();
    }
    let api = if d.desktop {
        "RemoteDesktop"
    } else {
        "ScreenCast"
    };
    format!("{api} v{} · {reason}", d.version)
}

impl Local {
    pub(super) fn permissions(&self, cx: &mut Context<Self>) -> Option<Div> {
        let missing = self.state.permissions?;
        let input = missing.input && self.state.view_only != Some(true);
        if !missing.screen && !input {
            return None;
        }
        let mut card = section(
            "shield-alert",
            tr("需要 macOS 授权", "macOS permissions needed"),
        );
        for (needed, pane, id, title, detail) in [
            (
                missing.screen,
                PermissionPane::Screen,
                "open-screen-settings",
                tr("屏幕与系统录音", "Screen & System Audio Recording"),
                tr(
                    "允许对方看到屏幕、听到声音。授权后请重新打开 Airhand。",
                    "Share your screen and system audio. Reopen Airhand after granting access.",
                ),
            ),
            (
                input,
                PermissionPane::Input,
                "open-input-settings",
                tr("辅助功能", "Accessibility"),
                tr(
                    "允许对方使用键盘和鼠标。",
                    "Allow remote keyboard and mouse input.",
                ),
            ),
        ] {
            if needed {
                card = card.child(
                    row().gap_4().child(description(title, detail)).child(
                        self.button(
                            id,
                            tr("打开设置", "Open Settings"),
                            Action::OpenPermission { pane },
                            cx,
                        )
                        .small(),
                    ),
                );
            }
        }
        Some(card)
    }

    pub(super) fn access(&self, cx: &mut Context<Self>) -> Option<Div> {
        let h = &self.state;
        let mut card = section("sliders-horizontal", tr("访问权限", "Access"));
        let mut shown = false;
        if let Some(view) = h.view_only {
            shown = true;
            card = card.child(self.toggle(
                tr("仅允许观看", "Allow viewing only"),
                tr(
                    "对方只能看画面、听声音，不能操作本机或同步剪贴板。开启后立即结束文件管理、远程终端、应用和扩展屏会话。",
                    "Allow video and audio, but block remote input and clipboard sync. This ends all file manager, terminal, remote app and wireless display sessions.",
                ),
                view, true, Action::SetViewOnly { on: !view }, cx,
            ));
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(allowed) = h.remote_files {
            shown = true;
            let restricted = h.view_only != Some(false);
            let hint = if restricted {
                tr(
                    "仅观看模式下不能使用文件管理器。解除限制后恢复原设置。",
                    "The file manager is unavailable in view-only mode. Your previous setting will apply when you allow control.",
                )
            } else {
                tr(
                    "已配对设备可访问本机常用文件夹、双向传输文件、新建文件夹和重命名。关闭后立即结束文件管理器会话，不影响远程桌面复制粘贴。",
                    "Paired devices can browse shared folders, transfer files, create folders and rename items. Turning this off ends file manager sessions and leaves desktop copy and paste unchanged.",
                )
            };
            card = card.child(self.toggle(
                tr("允许文件管理器", "Allow file manager"),
                hint,
                !restricted && allowed,
                !restricted && !self.pending(Field::View),
                Action::SetRemoteFiles { on: !allowed },
                cx,
            ));
        }
        if let Some(allowed) = h.remote_terminal {
            shown = true;
            let restricted = h.view_only == Some(true);
            let hint = if restricted {
                tr(
                    "仅观看模式下不能使用终端。解除限制后恢复原设置。",
                    "Unavailable in view-only mode. Your previous preference will be restored when you allow control.",
                )
            } else {
                tr(
                    "已配对设备可以用当前登录用户的身份运行命令。断开连接后程序仍会运行，关闭此项将结束所有终端。",
                    "Paired devices can run commands as the signed-in user. Programs keep running after disconnection. Turning this off ends all terminals.",
                )
            };
            card = card.child(self.toggle(
                tr("允许远程终端", "Allow remote terminals"),
                hint,
                !restricted && allowed,
                !restricted && !self.pending(Field::View),
                Action::SetRemoteTerminal { on: !allowed },
                cx,
            ));
            #[cfg(windows)]
            if allowed
                && !restricted
                && crate::components::missing(crate::components::Kind::Conpty, cx)
            {
                card = card.child(crate::components::guide("terminal-component", tr(
                    "正在使用系统终端。颜色或鼠标异常时，可选装 ConPTY 增强包。",
                    "Using Windows ConPTY. For color or mouse issues, try the optional package.",
                )));
            }
        }
        if let Some(on) = h.lock_on_end {
            shown = true;
            card = card.child(self.toggle(
                tr("远程控制结束后锁屏", "Lock when remote control ends"),
                tr(
                    "控制端断开后锁定本机并退出防窥模式。意外断线时等待 30 秒，让对方重连。",
                    "Lock this device and exit privacy mode on disconnect. If the connection drops, allow 30 seconds to reconnect.",
                ),
                on, true, Action::SetLockOnEnd { on: !on }, cx,
            ));
        }
        #[cfg(windows)]
        if let Some(on) = h.usb_keyboard_mouse {
            shown = true;
            card = card.child(self.toggle(
                tr("优先使用 USB HID 键鼠", "Prefer USB HID keyboard and mouse"),
                tr(
                    "需要 usbip-win2。若断开连接后游戏手柄失灵，可关闭此项改用兼容输入。所有控制端断开后，下次连接生效。",
                    "Requires usbip-win2. If your gamepad stops responding after disconnecting, turn this off to use software input. Applies on the next connection after all controllers disconnect.",
                ),
                on, true, Action::SetUsbKeyboardMouse { on: !on }, cx,
            ));
            if on && crate::components::missing(crate::components::Kind::Usbip, cx) {
                card = card.child(crate::components::guide(
                    "usb-component",
                    tr(
                        "未安装 usbip-win2，当前使用兼容输入。",
                        "Using software input until usbip-win2 is installed.",
                    ),
                ));
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(current) = h.wayland_mode {
            use airhand_host::config::wayland::Mode;
            shown = true;
            let mut choices = row().flex_wrap();
            for (mode, id, label) in [
                (
                    Mode::Portal,
                    "wayland-portal",
                    tr("每次询问", "Ask every time"),
                ),
                (
                    Mode::Remember,
                    "wayland-remember",
                    tr("记住授权", "Remember approval"),
                ),
                (Mode::Wlr, "wayland-wlr", tr("原生 wlr", "Native wlr")),
                (
                    Mode::Virtual,
                    "wayland-virtual",
                    tr("虚拟屏 · 每次询问", "Virtual · Ask"),
                ),
                (
                    Mode::VirtualRemember,
                    "wayland-virtual-remember",
                    tr("虚拟屏 · 记住授权", "Virtual · Remember"),
                ),
            ] {
                choices = choices.child(self.choice(
                    id,
                    label,
                    current == mode,
                    Action::SetWaylandMode { mode },
                    cx,
                ));
            }
            card = card.child(column().gap_2()
                .child(tr("Wayland 桌面共享", "Wayland desktop sharing"))
                .child(choices)
                .child(note(tr(
                    "下次连接生效。系统支持时可按配对设备记住授权，切换方式会清除授权。原生 wlr 允许已认证设备无需本机确认即可查看所有屏幕、使用支持的键鼠，仅应对信任的设备启用。缺少原生采集协议时仍会询问。",
                    "Applies to new connections. Supported desktops can remember approval per paired device. Switching modes clears saved approvals. Native wlr lets authenticated devices view all screens and use supported input without a local prompt. Only use it with trusted devices. Without native capture support, the desktop still prompts.",
                )))
                .when(current.virtual_monitor(), |card| card.child(note(tr(
                    "仅申请桌面门户提供的虚拟屏（扩展当前桌面）。不支持时不会改用实体屏。",
                    "Request a virtual monitor extending this desktop. No physical monitor fallback.",
                ))))
                .when_some(h.wayland_diagnostic.filter(|d| d.mode == current), |card, d| {
                    card.child(note(wayland_status(d)))
                })
                .children(self.feedback(Field::Wayland, cx)));
        }
        shown.then_some(card)
    }

    fn awdl(&self, cx: &mut Context<Self>) -> Option<Div> {
        let awdl = self.state.pause_awdl.as_ref()?;
        let mut control = column().gap_1().child(self.toggle(
            tr("远程控制时暂停隔空投送", "Pause AirDrop during remote control"),
            tr(
                "减少隔空投送和隔空播放占用 Wi-Fi 导致的卡顿。控制本机或其他电脑时暂停，结束后恢复。首次打开会安装辅助组件。",
                "Reduce Wi-Fi stutter by pausing AirDrop and AirPlay during incoming and outgoing remote control. They resume afterwards. First use installs a helper.",
            ),
            awdl.on, !awdl.busy, Action::SetPauseAwdl { on: !awdl.on }, cx,
        ));
        if awdl.busy {
            control = control.child(note(tr(
                "正在安装辅助组件，请在系统对话框中授权…",
                "Installing the helper. Approve the request in the system dialog…",
            )));
        } else if let Some(problem) = awdl.problem {
            let detail = match problem {
                "missing" => tr(
                    "找不到暂停隔空投送的组件。",
                    "The AirDrop helper is missing.",
                ),
                "outdated" => tr(
                    "暂停隔空投送的组件需要更新。",
                    "The AirDrop helper needs an update.",
                ),
                _ => tr("无法暂停隔空投送。", "Couldn’t pause AirDrop."),
            };
            control = control.child(
                row()
                    .justify_between()
                    .child(note(detail).text_color(cx.theme().danger))
                    .child(
                        self.button(
                            "repair-awdl",
                            tr("重新安装", "Reinstall"),
                            Action::RepairAwdl,
                            cx,
                        )
                        .small(),
                    ),
            );
        } else if awdl.paused {
            control = control.child(row().child(dot(GREEN)).child(note(tr(
                "隔空投送已暂停，远程控制结束后恢复。",
                "AirDrop is paused until remote control ends.",
            ))));
        }
        Some(control)
    }

    pub(crate) fn general_settings(&self, cx: &mut Context<Self>) -> Option<Div> {
        let h = &self.state;
        let mut rows = Vec::new();
        if let Some(start) = h.autostart {
            let service = cfg!(windows) && !h.user_install;
            let title = if service {
                tr("开机自动启动", "Start with Windows")
            } else {
                tr("登录时自动启动", "Start at login")
            };
            let hint = match start.note {
                Some("notInstalled") => tr(
                    "请先将 Airhand 拖进“应用程序”文件夹。",
                    "Move Airhand to the Applications folder first.",
                ),
                Some("needsApproval") => tr(
                    "需要系统批准。点开关打开系统设置。",
                    "Approval required. Click the switch to open System Settings.",
                ),
                Some("unavailable") => tr(
                    "无法安全管理登录项，请检查配置目录下的 autostart/airhand.desktop 是否已被手动修改。",
                    "Cannot manage this login item. Check for a custom autostart/airhand.desktop in your config directory.",
                ),
                Some("systemLoginItem") => tr(
                    "系统也提供了 Airhand 登录项，请在桌面的启动应用设置中管理。",
                    "A system-wide Airhand login item exists. Manage it in your desktop's startup settings.",
                ),
                Some("writeFailed") => tr(
                    "无法更改登录项，请检查配置目录权限。",
                    "Could not change the login item. Check your configuration directory permissions.",
                ),
                _ if cfg!(target_os = "linux") => tr(
                    "登录桌面后在托盘运行，沿用本机共享设置。没有托盘时显示主窗口。",
                    "Run in the tray at sign-in with your current sharing settings. Without a tray, the main window opens.",
                ),
                _ if !start.enabled => tr(
                    "连接被控服务后可更改此项。",
                    "Connect to the host service to change this setting.",
                ),
                _ if service => tr(
                    "开机后、登录之前就能远程控制本机。登录后 Airhand 在托盘里运行。",
                    "Allow remote access before anyone signs in. Airhand runs in the tray after sign-in.",
                ),
                _ if cfg!(target_os = "macos") => tr(
                    "登录后 Airhand 在菜单栏运行，本机可以被远程控制。",
                    "Run Airhand in the menu bar at login so this Mac can be controlled remotely.",
                ),
                _ => tr(
                    "登录后 Airhand 在托盘运行，本机可以被远程控制。",
                    "Run Airhand in the tray at sign-in so this computer can be controlled remotely.",
                ),
            };
            rows.push(self.toggle(
                title,
                hint,
                start.on,
                start.enabled,
                Action::SetAutostart { on: !start.on },
                cx,
            ));
        }
        if let Some(on) = h.prevent_sleep {
            rows.push(self.toggle(
                tr("不自动睡眠", "Prevent automatic sleep"),
                tr(
                    "接通电源时不因空闲而睡眠，显示器照常熄灭。",
                    "Keep this Mac reachable on AC power. The display can still turn off.",
                ),
                on,
                true,
                Action::SetPreventSleep { on: !on },
                cx,
            ));
        }
        rows.extend(self.awdl(cx));
        if h.can_uninstall {
            rows.push(
                row()
                    .gap_4()
                    .child(description(
                        tr("卸载 Airhand", "Uninstall Airhand"),
                        tr(
                            "从这台 Mac 移除 Airhand 及其设置和数据。",
                            "Remove Airhand, its settings and its data from this Mac.",
                        ),
                    ))
                    .child(
                        self.button(
                            "uninstall",
                            tr("卸载…", "Uninstall…"),
                            Action::Uninstall,
                            cx,
                        )
                        .small()
                        .danger()
                        .outline(),
                    ),
            );
        }
        (!rows.is_empty())
            .then(|| section("power", tr("启动与运行", "Startup & behavior")).children(rows))
    }
}
