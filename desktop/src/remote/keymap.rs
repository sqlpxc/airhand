//! Recording belongs to the open editor, never to a system keyboard hook.
use super::*;
use crate::input::mapping::{Binding, Chord};
use controls::{chord, combos, mobile_actions};
use gpui_kit::component::Disableable;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Shortcuts,
    Global,
    Device,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Source,
    Target,
}

#[derive(Default)]
pub(super) struct Editor {
    page: Page,
    draft: Option<Draft>,
}

impl Editor {
    pub(super) fn title(&self) -> &'static str {
        match &self.draft {
            Some(d) if d.original.is_some() => tr("编辑快捷键", "Edit shortcut"),
            Some(_) => tr("添加快捷键", "Add shortcut"),
            None if self.editing() => tr("快捷键与映射", "Shortcuts & mappings"),
            None => tr("快捷键", "Shortcuts"),
        }
    }

    pub(super) fn back(&mut self) {
        if self.draft.take().is_none() {
            self.page = Page::Shortcuts;
        }
    }

    pub(super) fn editing(&self) -> bool {
        self.page != Page::Shortcuts
    }

    pub(super) fn recording(&self) -> bool {
        self.draft.as_ref().is_some_and(|d| d.record.is_some())
    }

    pub(super) fn cancel_recording(&mut self) {
        if let Some(draft) = &mut self.draft {
            draft.record = None;
        }
    }
}

struct Draft {
    original: Option<(usize, Binding)>,
    name: Entity<InputState>,
    source: Entity<InputState>,
    target: Entity<InputState>,
    enabled: bool,
    pinned: bool,
    record: Option<Part>,
}

impl Draft {
    fn new(original: Option<(usize, Binding)>, w: &mut Window, cx: &mut Context<Remote>) -> Self {
        let binding = original.as_ref().map(|(_, b)| b);
        let mut input = |hint, value: String| {
            let field = field(hint, value, w, cx);
            cx.subscribe_in(&field, w, |_, _, event: &FieldEvent, _, cx| {
                if matches!(event, FieldEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
            field
        };
        Self {
            name: input(
                tr("可选，最多 24 个字符", "Optional · up to 24 characters"),
                binding.map(|b| b.name.clone()).unwrap_or_default(),
            ),
            source: input(
                tr("可选，如 Ctrl+Shift+K", "Optional · Ctrl+Shift+K"),
                binding
                    .and_then(|b| b.source.as_ref())
                    .map(Chord::label)
                    .unwrap_or_default(),
            ),
            target: input(
                tr("如 Alt+Tab", "e.g. Alt+Tab"),
                binding.map(|b| b.target.label()).unwrap_or_default(),
            ),
            enabled: binding.is_none_or(|b| b.enabled),
            pinned: binding.is_some_and(|b| b.pinned),
            record: None,
            original,
        }
    }

    fn binding(&self, rules: &[Binding], cx: &App) -> Result<Binding, &'static str> {
        let name = self.name.read(cx).value().trim().to_owned();
        let text = self.source.read(cx).value();
        let source = if text.trim().is_empty() {
            None
        } else {
            Some(Chord::parse(text.trim()).ok_or(tr(
                "触发键无效或已保留，请换一个组合键。",
                "Invalid or reserved trigger. Try another shortcut.",
            ))?)
        };
        let target = Chord::parse(self.target.read(cx).value().trim()).ok_or(tr(
            "请输入或录制有效的目标键。",
            "Enter or record a valid target shortcut.",
        ))?;
        let binding = Binding {
            name,
            source,
            target,
            enabled: self.enabled,
            pinned: self.pinned,
        };
        binding.validate(rules, self.original.as_ref().map(|(i, _)| *i))?;
        Ok(binding)
    }
}

#[derive(Clone, Copy)]
enum Edit {
    Page(Page),
    Open(Option<usize>),
    Move(usize, usize),
    Reset,
    Swap,
    Record(Part),
    Enable,
    Pin,
    Cancel,
    Delete,
    Save,
}

fn preset_name(keys: &'static str) -> &'static str {
    match keys {
        "Ctrl+Alt+Del" => tr("安全选项", "Security"),
        "Win" => tr("开始菜单", "Start"),
        "Super" => tr("活动概览", "Overview"),
        "Alt+Tab" | "⌘ Tab" => tr("切换应用", "Switch apps"),
        "Win+D" | "Super+D" => tr("显示桌面", "Show desktop"),
        "Win+E" => tr("文件资源管理器", "File Explorer"),
        "Win+R" | "Alt+F2" => tr("运行", "Run"),
        "Ctrl+Shift+Esc" => tr("任务管理器", "Task Manager"),
        "Alt+F4" => tr("关闭窗口", "Close window"),
        "PrtSc" | "⌘ ⇧ 5" => tr("截屏", "Screenshot"),
        "⌘ Space" => tr("聚焦搜索", "Spotlight"),
        "Ctrl+↑" => tr("调度中心", "Mission Control"),
        "⌘ ⌥ Esc" => tr("强制退出", "Force quit"),
        "⌘ Q" => tr("退出应用", "Quit app"),
        "Ctrl+⌘ Q" | "Super+L" => tr("锁屏", "Lock screen"),
        "Ctrl+Alt+T" => tr("终端", "Terminal"),
        _ => "",
    }
}

fn keycap(id: impl Into<ElementId>, name: &str, keys: String, cx: &App) -> Button {
    let named = !name.is_empty();
    let title = if named { name.to_owned() } else { keys.clone() };
    tools::button(id, false, cx)
        .w_full()
        .min_w_0()
        .h(px(44.))
        .px(px(4.))
        .bg(wash())
        .accessibility_label(if named {
            format!("{name} · {keys}")
        } else {
            keys.clone()
        })
        .child(
            column()
                .min_w_0()
                .w_full()
                .items_center()
                .child(
                    div()
                        .max_w_full()
                        .truncate()
                        .text_size(px(12.5))
                        .line_height(px(17.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(title),
                )
                .when(named, |c| {
                    c.child(
                        note(keys)
                            .max_w_full()
                            .truncate()
                            .text_size(px(11.5))
                            .line_height(px(15.)),
                    )
                }),
        )
}

impl Remote {
    pub(super) fn bindings(&self) -> &[Binding] {
        self.keymaps
            .effective(self.launch.device.host_key.as_deref())
    }

    fn device_bindings(&self) -> Option<&[Binding]> {
        self.keymaps
            .devices
            .get(self.launch.device.host_key.as_deref()?)
            .map(Vec::as_slice)
    }

    fn set_bindings(
        &mut self,
        device: bool,
        next: Option<Vec<Binding>>,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut maps = (*self.keymaps).clone();
        if device {
            let Some(key) = &self.launch.device.host_key else {
                return false;
            };
            if let Some(list) = next {
                maps.devices.insert(key.clone(), list);
            } else {
                maps.devices.remove(key);
            }
        } else {
            maps.global = next.unwrap_or_default();
        }
        if let Err(reason) = maps.validate() {
            self.notice = Some(reason.into());
            return false;
        }
        if *self.keymaps == maps {
            return true;
        }
        let save = crate::preferences::save_keymaps(self.keymaps.clone(), maps, cx);
        cx.spawn(async move |this, cx| {
            if save.await.is_err() {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(
                        tr(
                            "未保存快捷键，请检查本地设置文件或重新打开客户端。",
                            "Shortcuts not saved. Check local settings or reopen the client.",
                        )
                        .into(),
                    );
                    cx.notify();
                });
            }
        })
        .detach();
        true
    }

    fn keys_live(&self, sid: u32) -> bool {
        self.sid() == Some(sid)
            && self.access.control_ready(self.launch.mode)
            && self.keyboard_ready()
            && !self.settings.video_paused
    }

    fn desktop_keys(&self) -> bool {
        self.actions.is_empty() && !combos(self.platform).is_empty()
    }

    pub(super) fn mapping_allowed(&self) -> bool {
        self.desktop_keys()
            && self.access.control_ready(self.launch.mode)
            && self.keyboard_ready()
            && !self.settings.video_paused
    }

    fn send_keys(&mut self, events: Vec<InputEvent>, w: &mut Window, cx: &mut Context<Self>) {
        self.release();
        self.input(events);
        self.switch_panel(w);
        w.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn send_binding(
        &mut self,
        sid: u32,
        binding: &Binding,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if w.is_window_active()
            && self.keys_live(sid)
            && self.desktop_keys()
            && !self.key_editor.editing()
            && binding.enabled
            && self.bindings().contains(binding)
        {
            self.send_keys(binding.target.events(), w, cx);
        }
    }

    pub(super) fn record_key(
        &mut self,
        key: &Keystroke,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !w.is_window_active() || !self.key_editor.recording() {
            return false;
        }
        let live = self.sid().is_some_and(|sid| self.keys_live(sid)) && self.desktop_keys();
        let Some(draft) = &mut self.key_editor.draft else {
            return false;
        };
        let Some(part) = draft.record.take() else {
            return false;
        };
        if live && !(matches!(key.key.as_str(), "escape" | "esc") && !key.modifiers.modified()) {
            if let Some(chord) = Chord::capture(key) {
                let field = match part {
                    Part::Source => &draft.source,
                    Part::Target => &draft.target,
                };
                field.update(cx, |input, cx| input.set_value(chord.label(), w, cx));
            } else {
                draft.record = Some(part);
            }
        }
        cx.notify();
        true
    }

    pub(super) fn keyboard_panel(&self, sid: u32, _w: &Window, cx: &mut Context<Self>) -> Div {
        let mut panel = column().w_full().flex_none().gap(px(6.));
        if !self.keys_live(sid) {
            return panel.child(tools::caption(tr(
                "快捷键仅在实时控制桌面时可用。",
                "Shortcuts require a live control session.",
            )));
        }
        if !self.desktop_keys() {
            let mut grid = tools::grid(3).gap(px(5.));
            for (action, title) in mobile_actions()
                .into_iter()
                .filter(|(a, _)| self.actions.contains(a))
            {
                grid = grid.child(
                    tools::button(title, false, cx)
                        .label(title)
                        .w_full()
                        .min_w_0()
                        .h(px(36.))
                        .px(px(3.))
                        .bg(wash())
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if w.is_window_active()
                                && this.keys_live(sid)
                                && this.actions.contains(&action)
                            {
                                this.send_keys(vec![InputEvent::System { action }], w, cx);
                            }
                        })),
                );
            }
            return panel.child(grid);
        }
        if self.key_editor.editing() {
            return self.mapping_panel(sid, cx);
        }
        if self.access.desktop_control(self.launch.mode, self.platform) {
            panel = panel
                .child(self.shortcut_policy(sid, _w, cx))
                .child(tools::divider())
                .child(tools::section_label(tr("直接发送", "Send to remote")));
        }
        let mut grid = tools::grid(3).gap(px(5.));
        for &(label, codes) in combos(self.platform) {
            grid = grid.child(
                keycap(label, preset_name(label), label.into(), cx)
                    .when(label == "Ctrl+Alt+Del", |b| {
                        tools::help(
                            b,
                            tr(
                                "Windows 可能会拦截安全注意序列。",
                                "Windows may block the secure attention sequence.",
                            ),
                            cx,
                        )
                    })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if w.is_window_active()
                            && this.keys_live(sid)
                            && this.desktop_keys()
                            && combos(this.platform).contains(&(label, codes))
                        {
                            this.send_keys(chord(codes), w, cx);
                        }
                    })),
            );
        }
        panel = panel.child(grid).child(tools::divider()).child(
            tools::link(
                cx,
                "key-mappings",
                "sliders-horizontal",
                tr("自定义快捷键与映射", "Custom shortcuts & mappings"),
                false,
            )
            .on_click(cx.listener(move |this, _, w, cx| {
                let page = if this.launch.device.host_key.is_some() {
                    Page::Device
                } else {
                    Page::Global
                };
                this.edit_keys(sid, Edit::Page(page), w, cx);
            })),
        );
        let mut custom = tools::grid(3).gap(px(5.));
        for (i, binding) in self
            .bindings()
            .iter()
            .enumerate()
            .filter(|(_, b)| b.enabled)
        {
            let binding = binding.clone();
            custom = custom.child(
                keycap(("custom-key", i), &binding.name, binding.target.label(), cx).on_click(
                    cx.listener(move |this, _, w, cx| this.send_binding(sid, &binding, w, cx)),
                ),
            );
        }
        if self.bindings().iter().any(|b| b.enabled) {
            panel = panel.child(custom);
        }
        panel
    }

    fn shortcut_policy(&self, sid: u32, w: &Window, cx: &mut Context<Self>) -> Div {
        use airhand_profile::ShortcutMode;
        let selected = self.launch.session.shortcuts;
        let mut modes = tools::grid(3);
        for (mode, name) in launch::shortcut_modes() {
            modes = modes.child(
                tools::toggle(
                    cx,
                    ("shortcut-policy", mode as usize),
                    name,
                    selected == mode,
                )
                .w_full()
                .min_w_0()
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.dock.panel == Some(Panel::Keyboard)
                        && this.keys_live(sid)
                        && this.access.desktop_control(this.launch.mode, this.platform)
                        && w.is_window_active()
                    {
                        this.launch.session.shortcuts = mode;
                        // Applying (or reselecting) a policy is a deliberate
                        // retry. Do not reacquire while the flyout is open.
                        this.keyboard.stop_lock();
                        #[cfg(target_os = "macos")]
                        if mode != ShortcutMode::Off && !input::macos::trusted() {
                            cx.notify();
                            return;
                        }
                        this.dismiss_panel(w, cx);
                    }
                })),
            );
        }
        let controls = column()
            .gap_2()
            .child(tools::section_label(tr(
                "系统快捷键 · 仅本次会话",
                "System shortcuts · This session",
            )))
            .child(modes);
        #[cfg(target_os = "macos")]
        if !input::macos::trusted() {
            return controls.child(tools::caption(tr(
                "转发 ⌘空格等系统快捷键需要辅助功能权限。授权后重新选择模式。下方按钮无需此权限。",
                "Forwarding ⌘ Space and similar shortcuts requires Accessibility. Reselect a mode after granting access. Buttons below work without it.",
            ))).child(
                tools::link(cx, "shortcut-accessibility", "external-link", tr("打开辅助功能设置", "Open Accessibility settings"), false)
                    .on_click(cx.listener(move |this, _, w, _| {
                        if w.is_window_active() && this.keys_live(sid) {
                            use airhand_host::runtime::macos::{open_privacy_settings, PrivacyPane};
                            open_privacy_settings(PrivacyPane::Accessibility);
                        }
                    })),
            );
        }
        let hint = if selected == ShortcutMode::Off {
            tr(
                "系统快捷键留在本机，仍可用下方按钮发送。",
                "Shortcuts stay local. The buttons below still work.",
            )
        } else if cfg!(target_os = "linux") && self.keyboard.shortcuts_unavailable() {
            tr(
                "桌面环境未允许接管。可重选模式重试，或直接使用下方按钮。",
                "Desktop did not grant capture. Reselect a mode to retry or use the buttons below.",
            )
        } else if self.keyboard.shortcuts_unavailable() {
            tr(
                "未能接管，请重新选择模式以重试。",
                "Capture unavailable. Select a mode to retry.",
            )
        } else if self.keyboard.shortcuts_paused() {
            tr(
                "已暂停。重新选择模式或关闭面板后点击画面恢复。",
                "Paused. Reselect a mode or close this panel and click the picture.",
            )
        } else if !selected.allows(w.is_fullscreen()) {
            tr(
                "按 F11 全屏后接管。独立窗口按各自的全屏状态判断。",
                "Press F11 to start. Each display uses its own fullscreen state.",
            )
        } else if cfg!(windows) {
            tr(
                "关闭面板后转发 Alt+Tab、Win+方向键等。Esc 暂停，点击画面恢复。",
                "Close this panel to forward Alt+Tab, Win+Arrow and more. Esc pauses; click the picture to resume.",
            )
        } else if cfg!(target_os = "linux") {
            tr(
                "关闭面板后向桌面环境申请转发 Alt+Tab 等。Esc 暂停，点击画面恢复。",
                "Close to request shortcuts such as Alt+Tab from your desktop. Esc pauses; click to resume.",
            )
        } else {
            tr(
                "关闭面板后接管 ⌘空格等系统快捷键，辅助功能快捷键仍在本机。Esc 暂停，点击画面恢复。",
                "Close to forward symbolic shortcuts such as ⌘ Space. Accessibility shortcuts stay local. Esc pauses; click to resume.",
            )
        };
        controls.child(tools::caption(hint))
    }

    fn edit_rules(&self) -> &[Binding] {
        if self.key_editor.page == Page::Device {
            self.bindings()
        } else {
            &self.keymaps.global
        }
    }

    fn edit_keys(&mut self, sid: u32, edit: Edit, w: &mut Window, cx: &mut Context<Self>) {
        if !w.is_window_active()
            || !self.keys_live(sid)
            || !self.desktop_keys()
            || self.dock.panel != Some(Panel::Keyboard)
        {
            return;
        }
        let device = self.key_editor.page == Page::Device;
        if (device || matches!(edit, Edit::Page(Page::Device)))
            && self.launch.device.host_key.is_none()
        {
            return;
        }
        cx.notify();
        w.focus(&self.focus, cx);
        match edit {
            Edit::Page(page) => {
                self.release();
                self.key_editor = Editor { page, draft: None };
            }
            Edit::Swap => {
                self.release();
                self.launch.device.swap_ctrl_command = !self.launch.device.swap_ctrl_command;
            }
            Edit::Reset if device => {
                self.set_bindings(true, None, cx);
            }
            Edit::Open(index) => {
                let original = match index {
                    Some(i) => {
                        let Some(b) = self.edit_rules().get(i) else {
                            return;
                        };
                        Some((i, b.clone()))
                    }
                    None => None,
                };
                let draft = Draft::new(original, w, cx);
                cx.focus_view(&draft.target, w);
                self.key_editor.draft = Some(draft);
            }
            Edit::Move(i, j) => {
                let mut next = self.edit_rules().to_vec();
                if i < next.len() && j < next.len() {
                    next.swap(i, j);
                    self.set_bindings(device, Some(next), cx);
                }
            }
            Edit::Save | Edit::Delete => {
                let Some(draft) = &self.key_editor.draft else {
                    return;
                };
                let mut next = self.edit_rules().to_vec();
                if let Some((i, old)) = &draft.original
                    && next.get(*i) != Some(old)
                {
                    self.notice = Some(
                        tr(
                            "快捷键已更改，请重新编辑。",
                            "Shortcut changed elsewhere. Reopen it to edit.",
                        )
                        .into(),
                    );
                    return;
                }
                if matches!(edit, Edit::Delete) {
                    let Some((i, _)) = &draft.original else {
                        return;
                    };
                    next.remove(*i);
                } else {
                    let Ok(binding) = draft.binding(&next, cx) else {
                        return;
                    };
                    if let Some((i, _)) = &draft.original {
                        next[*i] = binding;
                    } else {
                        next.push(binding);
                    }
                }
                if self.set_bindings(device, Some(next), cx) {
                    self.key_editor.draft = None;
                }
            }
            Edit::Cancel => self.key_editor.draft = None,
            _ => {
                let Some(draft) = &mut self.key_editor.draft else {
                    return;
                };
                match edit {
                    Edit::Record(part) => {
                        draft.record = (draft.record != Some(part)).then_some(part)
                    }
                    Edit::Enable => draft.enabled = !draft.enabled,
                    Edit::Pin => draft.pinned = !draft.pinned,
                    _ => {}
                }
            }
        }
    }

    fn mapping_panel(&self, sid: u32, cx: &Context<Self>) -> Div {
        let act = |button: Button, edit: Edit| {
            button.on_click(cx.listener(move |this, _, w, cx| this.edit_keys(sid, edit, w, cx)))
        };
        let button = |id: &'static str, label: &'static str, active| {
            tools::button(id, active, cx)
                .label(label)
                .h(px(29.))
                .px(px(7.))
        };
        let mut panel = column().w_full().flex_none().gap(px(6.));
        let device = self.key_editor.page == Page::Device;
        let rules = self.edit_rules();
        let scope = if device {
            tr("此设备", "This device")
        } else {
            tr("全局", "Global")
        };
        if let Some(d) = &self.key_editor.draft {
            let recording = d.record.is_some();
            let result = d.binding(rules, cx);
            let mut footer = row().w_full().justify_end();
            if d.original.is_some() {
                footer = footer.child(act(
                    button("key-delete", tr("删除", "Delete"), false)
                        .icon(icon("trash", 13.))
                        .text_color(color(0xb72a40, 0xffadba))
                        .disabled(recording),
                    Edit::Delete,
                ));
            }
            footer = footer
                .child(div().flex_1())
                .child(act(
                    button("key-cancel", tr("取消", "Cancel"), false),
                    Edit::Cancel,
                ))
                .child(act(
                    Button::new("key-save")
                        .primary()
                        .label(tr("保存", "Save"))
                        .h(px(30.))
                        .disabled(recording || result.is_err()),
                    Edit::Save,
                ));
            let input = |field: &Entity<InputState>, label: &'static str| {
                row()
                    .w_full()
                    .flex_none()
                    .child(tools::section_label(label).w(px(53.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(field).aria_label(label).disabled(recording)),
                    )
            };
            panel = panel
                .child(tools::section_label(scope))
                .child(input(&d.name, tr("名称", "Name")));
            for (id, part, label, field) in [
                (
                    "key-source",
                    Part::Source,
                    tr("触发键", "Trigger"),
                    &d.source,
                ),
                (
                    "key-target",
                    Part::Target,
                    tr("目标键", "Target"),
                    &d.target,
                ),
            ] {
                let active = d.record == Some(part);
                let title = if active {
                    tr("停止", "Stop")
                } else {
                    tr("录制", "Record")
                };
                panel = panel.child(
                    input(field, label).child(act(
                        button(id, title, active)
                            .icon(icon("keyboard", 13.))
                            .w(px(83.))
                            .accessibility_label(format!("{title} · {label}")),
                        Edit::Record(part),
                    )),
                );
            }
            let hint = if recording {
                tools::caption(tr(
                    "请按组合键，Esc 取消录制。",
                    "Press a shortcut. Esc cancels recording.",
                ))
                .text_color(shade(BLUE))
            } else if let Err(message) = result
                && !d.target.read(cx).value().trim().is_empty()
            {
                tools::caption(message).text_color(color(0xb72a40, 0xffadba))
            } else {
                tools::caption(tr(
                    "触发键留空时仅通过按钮发送。",
                    "Leave Trigger blank for a button-only shortcut.",
                ))
            };
            return panel
                .child(hint)
                .child(
                    tools::grid(2)
                        .child(act(
                            tools::setting(cx, "key-enabled", tr("启用", "Enabled"), d.enabled),
                            Edit::Enable,
                        ))
                        .child(act(
                            tools::setting(
                                cx,
                                "key-pinned",
                                tr("固定到工具栏", "Pin to toolbar"),
                                d.pinned,
                            ),
                            Edit::Pin,
                        )),
                )
                .child(footer);
        }

        let mut header = row().w_full().gap(px(4.)).child(act(
            button("key-global", tr("全局", "Global"), !device),
            Edit::Page(Page::Global),
        ));
        if self.launch.device.host_key.is_some() {
            header = header.child(act(
                button("key-device", tr("此设备", "This device"), device),
                Edit::Page(Page::Device),
            ));
        }
        panel = panel.child(
            header.child(div().flex_1()).child(act(
                button("key-add", tr("添加", "Add"), false)
                    .icon(icon("plus", 13.))
                    .text_color(shade(BLUE))
                    .disabled(rules.len() >= Binding::LIMIT),
                Edit::Open(None),
            )),
        );
        if device && self.device_bindings().is_none() {
            panel = panel.child(tools::caption(tr(
                "正在使用全局配置，修改后仅对此设备生效。",
                "Using global shortcuts. Edits create a device override.",
            )));
        } else if device {
            panel = panel.child(act(
                tools::command(
                    cx,
                    "key-inherit",
                    "rotate-ccw",
                    tr("恢复使用全局配置", "Restore global shortcuts"),
                    false,
                ),
                Edit::Reset,
            ));
        } else if self.device_bindings().is_some() {
            panel = panel.child(tools::caption(tr(
                "此设备当前使用独立配置。",
                "This device currently overrides global shortcuts.",
            )));
        }
        panel = panel
            .child(act(
                tools::setting(
                    cx,
                    "swap-ctrl",
                    if cfg!(target_os = "macos") || self.platform == Some(Platform::Mac) {
                        tr("本次互换 Ctrl / ⌘", "Swap Ctrl / ⌘ this session")
                    } else if self.platform == Some(Platform::Linux) {
                        tr("本次互换 Ctrl / Super", "Swap Ctrl / Super this session")
                    } else {
                        tr("本次互换 Ctrl / Win", "Swap Ctrl / Win this session")
                    },
                    self.swap_modifiers(),
                ),
                Edit::Swap,
            ))
            .child(tools::divider());
        if rules.is_empty() {
            panel = panel.child(tools::caption(tr(
                "添加快捷键，或将本机组合键映射到远程按键。",
                "Add a shortcut or map a local trigger to remote keys.",
            )));
        }
        for (i, b) in rules.iter().enumerate() {
            let target = b.target.label();
            let keys = match &b.source {
                Some(source) => format!("{} → {target}", source.label()),
                None => target,
            };
            let title = if b.name.is_empty() {
                keys
            } else {
                format!("{} · {keys}", b.name)
            };
            let edit = tools::button(("key-edit", i), false, cx)
                .flex_1()
                .min_w_0()
                .h(px(32.))
                .px(px(6.))
                .accessibility_label(format!("{} · {title}", tr("编辑", "Edit")))
                .child(icon("pencil", 13.).text_color(shade(MUTED)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .child(title),
                )
                .when(b.pinned, |b| {
                    b.child(icon("pin", 12.).text_color(shade(BLUE)))
                })
                .when(!b.enabled, |b| {
                    b.child(tools::section_label(tr("停用", "Off")))
                });
            let mut line = row()
                .w_full()
                .flex_none()
                .gap(px(3.))
                .child(act(edit, Edit::Open(Some(i))));
            for (id, glyph, label, j) in [
                (
                    "key-up",
                    "chevron-up",
                    tr("上移", "Move up"),
                    i.saturating_sub(1),
                ),
                ("key-down", "chevron-down", tr("下移", "Move down"), i + 1),
            ] {
                line = line.child(act(
                    tools::button((id, i), false, cx)
                        .size(px(27.))
                        .px_0()
                        .icon(icon(glyph, 14.))
                        .accessibility_label(label)
                        .disabled(j == i || j >= rules.len()),
                    Edit::Move(i, j),
                ));
            }
            panel = panel.child(line);
        }
        panel
    }
}
