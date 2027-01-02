//! The same four choices edit controller defaults or one saved device. The
//! session toolbar only edits a resolved copy; it never writes either layer.
use super::*;
use airhand_profile::{MouseMode, SessionOverrides};
use gpui_kit::component::{
    Side,
    menu::{DropdownMenu, PopupMenuItem},
};

struct Setting<T, const N: usize> {
    title: &'static str,
    detail: &'static str,
    choices: [(T, &'static str); N],
    default: T,
    local: Option<T>,
    set: fn(&mut SessionOverrides, Option<T>),
}

impl Hub {
    pub(super) fn session_panel(&self, device: Option<&Device>, cx: &Context<Self>) -> Div {
        let defaults = self.profile(cx).session_defaults;
        let local = device.map(|d| d.session).unwrap_or_default();
        let (title, hint) = if device.is_some() {
            (
                tr("此设备的会话偏好", "Sessions on this device"),
                tr(
                    "跟随全局的选项会随「设置 → 会话」变化。单独选择后，仅对此设备生效。",
                    "Inherited choices follow Settings → Sessions. Pick a value to override it for this device.",
                ),
            )
        } else {
            (
                tr("新会话默认值", "New session defaults"),
                tr(
                    "在「我的设备 → 控制与隐私」可单独设置。会话工具栏里的调整只影响当前窗口。",
                    "Override these in My devices → Controls. Toolbar changes apply to the current window only.",
                ),
            )
        };
        let mut heading = row()
            .flex_wrap()
            .justify_between()
            .child(section_title("sliders-horizontal", title));
        if let Some(device) = device {
            let target = DeviceKey::new(device);
            let host_key = device.host_key.clone();
            heading = heading.child(
                Button::new("inherit-all")
                    .small()
                    .ghost()
                    .icon(icon("refresh-cw", 14.))
                    .label(tr("全部跟随全局", "Use all defaults"))
                    .disabled(local.is_empty())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.editing_session(&target, &host_key, cx) {
                            this.edit_device(|d| d.session = SessionOverrides::default(), cx);
                        }
                    })),
            );
        }
        let mut panel = panel_surface()
            .p_5()
            .gap_3()
            .child(heading)
            .child(note(hint));
        let switches = [(false, tr("关闭", "Off")), (true, tr("开启", "On"))];
        panel = panel.child(self.session_row(Setting {
            title: tr("连接后全屏", "Open in fullscreen"),
            detail: tr(
                "远控或仅观看时，画面出现后将前台窗口全屏。重连不重复进入。",
                "Enter fullscreen once when video starts in the active control or view-only window.",
            ),
            choices: switches,
            default: defaults.auto_fullscreen,
            local: local.auto_fullscreen,
            set: |p, v| p.auto_fullscreen = v,
        }, cx));
        if device.is_none_or(|d| ConnectionMode::Control.offered(&d.os)) {
            panel = panel.child(self.session_row(
                Setting {
                    title: tr("同步剪贴板", "Sync clipboard"),
                    detail: tr(
                        "取得控制权限并显示画面后，双向同步新复制的内容。",
                        "Sync new copies both ways after control is granted and video is visible.",
                    ),
                    choices: switches,
                    default: defaults.clipboard_sync,
                    local: local.clipboard_sync,
                    set: |p, v| p.clipboard_sync = v,
                },
                cx,
            ));
        }
        if device.is_none_or(|d| ConnectionMode::Terminal.offered(&d.os)) {
            panel = panel.child(self.session_row(Setting {
                    title: tr("系统快捷键", "System shortcuts"),
                    #[cfg(windows)]
                    detail: tr(
                        "接管时按物理键位转发，包括 Win、Esc 和 F11。长按 Ctrl+Alt+Shift 0.8 秒暂停，点击画面恢复。",
                        "Forward physical keys including Win, Esc and F11. Hold Ctrl+Alt+Shift for 0.8 s to pause; click the picture to resume.",
                    ),
                    #[cfg(target_os = "macos")]
                    detail: tr(
                        "转发 ⌘空格等系统快捷键需辅助功能权限。长按 Ctrl+Alt+Shift 0.8 秒暂停，点击画面恢复。",
                        "Requires Accessibility for shortcuts like ⌘ Space. Hold Ctrl+Alt+Shift for 0.8 s to pause; click the picture to resume.",
                    ),
                    #[cfg(target_os = "linux")]
                    detail: tr(
                        "转发 Alt+Tab、Super 等需桌面环境支持。长按 Ctrl+Alt+Shift 0.8 秒暂停，点击画面恢复。",
                        "Requires desktop support for Alt+Tab, Super and more. Hold Ctrl+Alt+Shift for 0.8 s to pause; click the picture to resume.",
                    ),
                    choices: launch::shortcut_modes(),
                    default: defaults.shortcuts,
                    local: local.shortcuts,
                    set: |p, v| p.shortcuts = v,
                }, cx));
            panel = panel.child(self.session_row(Setting {
                title: tr("鼠标模式", "Mouse mode"),
                detail: tr(
                    "自动按需锁定，桌面不锁定，游戏在点击画面后锁定。长按 Ctrl+Alt+Shift 0.8 秒释放，点击画面恢复。",
                    "Auto locks as needed, Desktop never locks, Game locks on click. Hold Ctrl+Alt+Shift for 0.8 s to release; click the picture to resume.",
                ),
                choices: [
                    (MouseMode::Auto, tr("自动", "Auto")),
                    (MouseMode::Desktop, tr("桌面", "Desktop")),
                    (MouseMode::Game, tr("游戏", "Game")),
                ],
                default: defaults.mouse,
                local: local.mouse,
                set: |p, v| p.mouse = v,
            }, cx));
        }
        panel
    }

    fn editing_session(&self, key: &DeviceKey, host_key: &Option<String>, cx: &App) -> bool {
        self.options == device::Options::Control
            && matches!(&self.page, Page::Device(current) if current == key)
            && self.selected(cx).is_some_and(|d| &d.host_key == host_key)
    }

    fn session_row<T: Copy + Eq + Send + 'static, const N: usize>(
        &self,
        setting: Setting<T, N>,
        cx: &Context<Self>,
    ) -> Div {
        let Setting {
            title,
            detail,
            choices,
            default,
            local,
            set,
        } = setting;
        let control = if let Some(device) = self.selected(cx) {
            // Display the inherited value even while the menu is closed. An
            // explicit "On" remains visibly different from "Default · On".
            let label = |value| choices.iter().find(|(v, _)| *v == value).unwrap().1;
            let inherit = format!("{} · {}", tr("跟随全局", "Default"), label(default));
            let text = local.map_or_else(|| inherit.clone(), |v| label(v).to_owned());
            let target = DeviceKey::new(device);
            let host_key = device.host_key.clone();
            let hub = cx.weak_entity();
            Button::new(title)
                .label(text.clone())
                .accessibility_label(format!("{title}: {text}"))
                .when(local.is_some(), |b| b.text_color(shade(BLUE)))
                .min_w(px(190.))
                .dropdown_caret(true)
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    let mut menu = menu
                        .accessibility_label(title)
                        .check_side(Side::Right)
                        .min_w(px(208.));
                    for (value, text) in std::iter::once((None, inherit.clone()))
                        .chain(choices.map(|(v, name)| (Some(v), name.to_owned())))
                    {
                        let hub = hub.clone();
                        let key = target.clone();
                        let host_key = host_key.clone();
                        let item = PopupMenuItem::new(text).checked(local == value);
                        menu = menu.item(item.on_click(move |_, _, cx| {
                            let _ = hub.update(cx, |this, cx| {
                                if this.editing_session(&key, &host_key, cx) {
                                    this.edit_device(move |d| set(&mut d.session, value), cx);
                                }
                            });
                        }));
                        if value.is_none() {
                            menu = menu.separator();
                        }
                    }
                    menu
                })
                .into_any_element()
        } else {
            let mut options = capsule().flex_wrap();
            for (index, (value, text)) in choices.into_iter().enumerate() {
                options = options.child(
                    segment((title, index), text, value == default)
                        .accessibility_label(format!("{title}: {text}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.page != Page::Settings(Tab::Sessions) {
                                return;
                            }
                            this.save_change(
                                tr("未保存：", "Changes not saved:"),
                                move |p| {
                                    // Resolve against the writer's latest defaults, not the
                                    // snapshot rendered before a previous click completed.
                                    let mut change = SessionOverrides::default();
                                    set(&mut change, Some(value));
                                    p.set_session_defaults(change.resolve(p.session_defaults))
                                },
                                cx,
                            );
                        })),
                );
            }
            options.into_any_element()
        };
        row()
            .w_full()
            .flex_wrap()
            .justify_between()
            .gap_3()
            .border_t_1()
            .border_color(shade(LINE))
            .pt_3()
            .child(
                column()
                    .flex_1()
                    .min_w(px(180.))
                    .gap_1()
                    .child(div().font_weight(FontWeight::MEDIUM).child(title))
                    .child(note(detail)),
            )
            .child(control)
    }
}
