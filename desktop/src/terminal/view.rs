//! Fixed-height terminal chrome, independent of the remote desktop's floating
//! video controls. Transient panels never reflow the PTY.
use super::controls::{MAX_FONT, MIN_FONT, PAGE_SIZE};
use super::*;
use crate::ui::{column, dot, icon, row};
use gpui_kit::component::{
    Disableable, Sizable,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    input::{Input, InputState},
};
use gpui_kit::{Div, ElementId, FontWeight, Role};

const BAR: u32 = 0x151923;
const LINE: u32 = 0x292f3d;
const TEXT: u32 = 0xe3e8f4;
const MUTED: u32 = 0xa5b0c6;
const ACCENT: u32 = 0x96baff;
const LIVE: u32 = 0x5eddb1;
const WARN: u32 = 0xffc577;
const RED: u32 = 0xff9da6;
const HEADER: f32 = 40.;
const FOOTER: f32 = 32.;
const INSET_X: f32 = 16.;
const INSET_Y: f32 = 12.;
const PRIMARY: &str = if cfg!(target_os = "macos") {
    "⌘"
} else {
    "Ctrl+"
};
const SHIFTED: &str = if cfg!(target_os = "macos") {
    "⌘⇧"
} else {
    "Ctrl+Shift+"
};
const CLIP: &str = if cfg!(target_os = "macos") {
    PRIMARY
} else {
    SHIFTED
};

pub(crate) struct Session<'a> {
    pub sid: u32,
    pub width: f32,
    pub fullscreen: bool,
    pub device: String,
    pub name_editor: Option<&'a gpui_kit::Entity<InputState>>,
    pub safety: &'a str,
    pub link: Option<(&'static str, Option<f32>)>,
    pub notice: Option<Div>,
}

type Dispatch = dyn Fn(&Control, &mut Window, &mut App);

struct Chrome<'a> {
    terminal: &'a Terminal,
    dispatch: Rc<Dispatch>,
    cx: &'a App,
}

fn divider() -> Div {
    div().flex_none().w(px(1.)).h(px(14.)).mx_1().bg(rgb(LINE))
}

fn waiting_message(since: Instant, text: &'static str) -> &'static str {
    if since.elapsed() >= Duration::from_secs(15) {
        tr(
            "对方未响应，请检查远程终端设置。",
            "No response. Check the remote terminal settings.",
        )
    } else {
        text
    }
}

impl Tab {
    fn title(&self) -> String {
        let name = match self.phase {
            Phase::Opening(_) => tr("连接中", "Opening"),
            Phase::Open => tr("终端", "Terminal"),
            Phase::Stopped if self.number.is_none() => tr("打开失败", "Failed"),
            Phase::Stopped => tr("已结束", "Ended"),
        };
        let name = if self.name.is_empty() {
            name
        } else {
            self.name.as_str()
        };
        match self.number {
            Some(n) => format!("{name} #{n}"),
            None => name.into(),
        }
    }
}

impl Chrome<'_> {
    fn button(&self, id: impl Into<ElementId>, op: Op, hint: impl Into<String>) -> Button {
        let action = self.terminal.action(op);
        let dispatch = self.dispatch.clone();
        let hint = hint.into();
        Button::new(id)
            .small()
            .compact()
            .h(px(28.))
            .rounded(px(6.))
            .cursor_pointer()
            .custom(
                ButtonCustomVariant::new(self.cx)
                    .foreground(rgb(TEXT).into())
                    .hover(rgba(0xffffff18).into())
                    .active(rgba(0xffffff26).into()),
            )
            .accessibility_label(hint.clone())
            .tooltip(hint)
            .on_click(move |event, w, cx| {
                let mut action = action;
                if let Op::Select(id) = action.op
                    && Some(id) == action.term
                    && event.click_count() == 2
                {
                    action.op = Op::Rename;
                }
                dispatch(&action, w, cx)
            })
    }

    fn tabs(&self, width: f32) -> gpui_kit::Stateful<Div> {
        let t = self.terminal;
        let tab_width = (width / t.tabs.len().max(1) as f32).clamp(46., 146.);
        let mut tabs = row()
            .id("terminal-tabs")
            .role(Role::TabList)
            .aria_label(tr("远程终端", "Remote terminals"))
            .gap_0()
            .min_w_0()
            .h_full();
        for (i, tab) in t.tabs.iter().enumerate() {
            let selected = t.active == i;
            let title = tab.title();
            let mut hint = title.clone();
            if tab.unread {
                hint.push_str(tr(" · 有新输出", " · New output"));
            }
            hint.push_str(tr(" · 双击重命名", " · Double-click to rename"));
            hint.push_str(&format!(" ({SHIFTED}R)"));
            if t.tabs.len() > 1 {
                hint.push_str(tr(" · Ctrl+Tab 切换", " · Ctrl+Tab to switch"));
            }
            let short = tab_width < 119.;
            let label = match tab.number {
                _ if !tab.name.is_empty() => tab.name.clone(),
                Some(n) if short => format!("#{n}"),
                _ => title,
            };
            let stopped = matches!(tab.phase, Phase::Stopped);
            let glyph = if stopped { "circle-stop" } else { "terminal" };
            let indicator = if tab.unread {
                dot(LIVE).into_any_element()
            } else {
                icon(glyph, 15.)
                    .text_color(rgb(if stopped {
                        WARN
                    } else if selected {
                        ACCENT
                    } else {
                        MUTED
                    }))
                    .into_any_element()
            };
            let button = self
                .button(
                    ("terminal-tab", tab.term as usize),
                    Op::Select(tab.term),
                    hint,
                )
                .role(Role::Tab)
                .aria_selected(selected)
                .tab_stop(selected)
                .rounded(px(0.))
                .size_full()
                .px_1()
                .when(selected, |b| b.bg(rgb(BG)))
                .child(
                    row()
                        .min_w_0()
                        .gap(px(6.))
                        .when(tab_width >= 65. || tab.unread, |v| v.child(indicator))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(rgb(if selected { TEXT } else { MUTED }))
                                .child(label),
                        ),
                );
            tabs = tabs.child(
                column()
                    .w(px(tab_width))
                    .h_full()
                    .flex_none()
                    .border_t_2()
                    .border_color(rgb(if selected { ACCENT } else { BAR }))
                    .child(button),
            );
        }
        tabs
    }

    fn header(&self, session: &Session) -> Div {
        let t = self.terminal;
        let compact = session.width < 800. || t.tabs.len() > 5;
        let has_choices = !t.available.is_empty() && t.can_add();
        let room =
            session.width - if compact { 258. } else { 370. } - if has_choices { 112. } else { 0. };
        let can_copy = t
            .current()
            .is_some_and(|tab| tab.viewport.screen.borrow().has_selection());
        let new = tr("新建终端", "New terminal");
        let limit = tr(
            "已达 8 个标签上限，请先关闭已结束的标签",
            "8 tabs open. Close an ended tab first.",
        );
        let paste = tr("粘贴", "Paste");
        let copy = tr("复制所选文本", "Copy selection");
        let full = if session.fullscreen {
            tr("退出全屏", "Exit fullscreen")
        } else {
            tr("全屏", "Fullscreen")
        };
        row()
            .w_full()
            .flex_none()
            .h(px(HEADER))
            .gap(px(3.))
            .pr_2()
            .bg(rgb(BAR))
            .child(self.tabs(room))
            .when(!t.tabs.is_empty(), |bar| {
                bar.when(t.can_add(), |bar| {
                    bar.child(
                        self.button("term-new", Op::New, format!("{new} ({SHIFTED}T)"))
                            .ml_1()
                            .px_2()
                            .icon(icon("plus", 16.))
                            .text_color(rgb(ACCENT))
                            .when(!compact, |b| b.label(new)),
                    )
                })
                .when(!t.can_add(), |bar| {
                    bar.child(
                        div()
                            .id("term-limit")
                            .px_2()
                            .text_color(rgb(MUTED))
                            .text_size(px(12.))
                            .child(format!("{MAX_TERMINALS} / {MAX_TERMINALS}"))
                            .tooltip(move |w, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(limit).build(w, cx)
                            }),
                    )
                })
                .when(has_choices, |bar| {
                    let resume = tr("接回", "Resume");
                    bar.child(
                        self.button("term-choose", Op::Choose, format!("{resume} ({SHIFTED}O)"))
                            .icon(icon("rotate-ccw", 14.))
                            .label(format!("{resume} {}", t.available.len())),
                    )
                })
            })
            .child(div().flex_1().min_w_0())
            .child(
                self.button("term-copy", Op::Copy, format!("{copy} ({CLIP}C)"))
                    .w(px(30.))
                    .icon(icon("copy", 15.))
                    .disabled(!can_copy)
                    .when(!can_copy, |b| b.text_color(rgb(0x69748a))),
            )
            .child(
                self.button("term-paste", Op::Paste, format!("{paste} ({CLIP}V)"))
                    .icon(icon("clipboard-paste", 15.))
                    .when(!compact, |b| b.label(paste))
                    .disabled(!t.accepts_input(session.sid))
                    .when(!t.accepts_input(session.sid), |b| {
                        b.text_color(rgb(0x69748a))
                    }),
            )
            .child(divider())
            .child(
                self.button("term-fullscreen", Op::Fullscreen, format!("{full} (F11)"))
                    .w(px(30.))
                    .icon(icon(
                        if session.fullscreen {
                            "minimize-2"
                        } else {
                            "maximize-2"
                        },
                        15.,
                    )),
            )
            .child(
                self.button(
                    "term-disconnect",
                    Op::Disconnect,
                    tr(
                        "断开连接，所有终端继续在对方电脑上运行",
                        "Disconnect and keep all remote terminals running",
                    ),
                )
                .icon(icon("unplug", 15.))
                .label(tr("断开", "Disconnect")),
            )
    }

    fn footer(&self, session: &Session) -> Div {
        let t = self.terminal;
        let (path, rtt) = session.link.unwrap_or((tr("已连接", "Connected"), None));
        let link = rtt.map_or_else(|| path.into(), |ms| format!("{path}  ·  {ms:.0} ms"));
        let safety = tr("核对安全码", "Verify safety code");
        let mut bar = row()
            .h(px(FOOTER))
            .w_full()
            .flex_none()
            .px_2()
            .gap(px(3.))
            .border_t_1()
            .border_color(rgb(LINE))
            .bg(rgb(BAR))
            .text_size(px(12.))
            .child(
                self.button("term-safety", Op::Safety, safety).child(
                    row()
                        .gap(px(6.))
                        .child(icon("shield-check", 15.).text_color(rgb(LIVE)))
                        .child(div().text_size(px(12.)).child(link)),
                ),
            );
        let Some(tab) = t.current() else { return bar };
        let size = tab.size;
        let offset = tab.viewport.screen.borrow().history_offset();
        let progress = match tab.phase {
            Phase::Opening(since) => Some(waiting_message(
                since,
                tr("正在打开终端…", "Opening terminal…"),
            )),
            Phase::Open if !tab.ready() => Some(tr("正在恢复输出…", "Restoring output…")),
            _ => None,
        };
        bar = bar
            .child(divider())
            .child(
                div()
                    .ml_1()
                    .text_color(rgb(MUTED))
                    .child(format!("{} × {}", size.cols, size.rows)),
            )
            .when(session.fullscreen, |bar| {
                bar.child(divider()).child(
                    div()
                        .min_w_0()
                        .max_w(px(210.))
                        .truncate()
                        .child(session.device.clone()),
                )
            })
            .children(progress.map(|label| {
                div()
                    .ml_2()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(ACCENT))
                    .child(label)
            }))
            .when(offset > 0, |bar| {
                let bottom = tr("回到底部", "Latest");
                bar.child(
                    self.button("term-bottom", Op::Bottom, format!("{bottom} (Shift+End)"))
                        .ml_2()
                        .text_color(rgb(ACCENT))
                        .icon(icon("arrow-down-to-line", 14.))
                        .label(bottom),
                )
            })
            .child(div().flex_1())
            .child(
                self.button(
                    "term-smaller",
                    Op::Smaller,
                    format!("{} ({PRIMARY}−)", tr("缩小字号", "Decrease font size")),
                )
                .icon(icon("minus", 14.))
                .disabled(t.font_size == MIN_FONT),
            )
            .child(
                self.button(
                    "term-reset",
                    Op::Reset,
                    format!("{} ({PRIMARY}0)", tr("重置字号", "Reset font size")),
                )
                .label(format!("{} px", t.font_size)),
            )
            .child(
                self.button(
                    "term-larger",
                    Op::Larger,
                    format!("{} ({PRIMARY}+)", tr("放大字号", "Increase font size")),
                )
                .icon(icon("plus", 14.))
                .disabled(t.font_size == MAX_FONT),
            )
            .child(divider());
        if matches!(tab.phase, Phase::Stopped) {
            let close = tr("关闭标签", "Close tab");
            bar.child(
                self.button(
                    "term-close",
                    Op::CloseStopped,
                    format!("{close} ({SHIFTED}W)"),
                )
                .icon(icon("x", 14.))
                .label(close),
            )
        } else {
            let end = tr("结束终端…", "End terminal…");
            bar.child(
                self.button("term-end", Op::RequestEnd, format!("{end} ({SHIFTED}E)"))
                    .icon(icon("circle-stop", 14.))
                    .label(end)
                    .disabled(!tab.ready())
                    .text_color(rgb(if tab.ready() { RED } else { MUTED })),
            )
        }
    }

    fn panel(&self, panel: Panel, session: &Session) -> Div {
        let t = self.terminal;
        let mut body = column()
            .w(px(432.))
            .p_5()
            .gap_3()
            .bg(rgb(0x1a1f2c))
            .border_1()
            .border_color(rgb(0x353e53))
            .rounded_xl()
            .shadow_lg();
        let title = |glyph, text: String, tint| {
            row()
                .text_size(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(icon(glyph, 19.).text_color(rgb(tint)))
                .child(text)
        };
        let info = |text| {
            div()
                .text_color(rgb(MUTED))
                .text_size(px(13.))
                .line_height(px(20.))
                .child(text)
        };
        let cancel = tr("取消", "Cancel");
        let mut actions = row().pt_2().justify_end();
        if !t.tabs.is_empty() {
            actions = actions.child(
                self.button("term-cancel", Op::Cancel, format!("{cancel} (Esc)"))
                    .h(px(32.))
                    .px_3()
                    .label(cancel),
            );
        }
        match panel {
            Panel::Rename => {
                let save = tr("保存", "Save");
                body = body
                    .child(title(
                        "pencil",
                        tr("重命名标签", "Rename tab").into(),
                        ACCENT,
                    ))
                    .children(
                        session
                            .name_editor
                            .map(|editor| Input::new(editor).h(px(36.))),
                    )
                    .child(info(tr(
                        "名称仅在当前窗口中使用。留空恢复终端编号。",
                        "Names stay in this window. Leave blank to restore the terminal number.",
                    )));
                actions = actions.child(
                    self.button("term-save", Op::SaveName, format!("{save} (Enter)"))
                        .primary()
                        .h(px(32.))
                        .px_3()
                        .label(save),
                );
            }
            Panel::End => {
                let name = t.tabs[t.active].title();
                let end = tr("确认结束", "End terminal");
                body = body.child(title("circle-stop", airhand_host::tr!("结束{name}？", "End {name}?"), RED))
                    .child(info(tr(
                        "这会停止此终端中的程序，不影响其他标签。若要保留任务，请取消后选择「断开」。",
                        "This stops programs in this tab only. To keep them running, cancel and choose Disconnect.",
                    )));
                actions = actions.child(
                    self.button(
                        "term-confirm",
                        Op::Confirm,
                        format!("{end} ({SHIFTED}Enter)"),
                    )
                    .custom(
                        ButtonCustomVariant::new(self.cx)
                            .color(rgb(0xf35467).into())
                            .foreground(rgb(0xffb3bd).into())
                            .hover(rgb(0xb22c43).into())
                            .active(rgb(0x9b2234).into()),
                    )
                    .h(px(32.))
                    .px_3()
                    .label(end),
                );
            }
            Panel::Safety => {
                body = body
                    .child(title(
                        "shield-check",
                        tr("核对安全码", "Verify safety code").into(),
                        LIVE,
                    ))
                    .child(
                        div()
                            .rounded_md()
                            .bg(rgb(BG))
                            .p_3()
                            .text_center()
                            .text_size(px(22.))
                            .text_color(rgb(ACCENT))
                            .child(session.safety.to_owned()),
                    )
                    .child(info(tr(
                        "请与对方设备上的安全码核对。不一致请立即断开。",
                        "Compare with the code on the remote device. Disconnect if they differ.",
                    )));
                actions = row().justify_end().child(
                    self.button("term-back", Op::Cancel, "Esc")
                        .label(tr("返回终端", "Back to terminal")),
                );
            }
            Panel::Resume(start) => {
                let count = t.available.len();
                let heading = if count > 0 {
                    tr("接回运行中的终端", "Resume running terminals")
                } else {
                    tr("没有可接回的终端", "No terminals to resume")
                };
                body = body.child(title("square-terminal", heading.into(), ACCENT));
                if count > 0 {
                    body = body.child(info(tr(
                        "选择要接回的终端，或按右侧数字键。其他程序会继续运行。",
                        "Choose a terminal or press the key on its right. Other programs keep running.",
                    )));
                    let mut options = row().flex_wrap().gap_2();
                    for (i, choice) in t.available.iter().skip(start).take(PAGE_SIZE).enumerate() {
                        let number = choice.number;
                        let label = format!("{} #{number}", tr("终端", "Terminal"));
                        let key = i + 1;
                        options = options.child(
                            self.button(
                                ("term-resume", number as usize),
                                Op::Resume(number),
                                format!("{label} ({key})"),
                            )
                            .w(px(189.))
                            .h(px(40.))
                            .bg(rgb(0x242c3d))
                            .child(
                                row()
                                    .w_full()
                                    .px_1()
                                    .child(icon("terminal", 15.).text_color(rgb(ACCENT)))
                                    .child(div().flex_1().truncate().child(label))
                                    .child(
                                        div()
                                            .px_1()
                                            .rounded(px(4.))
                                            .bg(rgb(BAR))
                                            .text_color(rgb(MUTED))
                                            .text_size(px(12.))
                                            .child(key.to_string()),
                                    ),
                            ),
                        );
                    }
                    body = body.child(options);
                    if count > PAGE_SIZE {
                        body = body.child(
                            row()
                                .justify_between()
                                .child(
                                    self.button(
                                        "term-prev",
                                        Op::Page(start.saturating_sub(PAGE_SIZE)),
                                        "PageUp",
                                    )
                                    .icon(icon("chevron-left", 15.))
                                    .disabled(start == 0),
                                )
                                .child(format!(
                                    "{} / {}",
                                    start / PAGE_SIZE + 1,
                                    count.div_ceil(PAGE_SIZE)
                                ))
                                .child(
                                    self.button(
                                        "term-next",
                                        Op::Page(start + PAGE_SIZE),
                                        "PageDown",
                                    )
                                    .icon(icon("chevron-right", 15.))
                                    .disabled(start + PAGE_SIZE >= count),
                                ),
                        );
                    }
                }
                let new = tr("新建终端", "New terminal");
                let all = count > 1 && count + t.tabs.len() <= MAX_TERMINALS;
                actions = actions.child(
                    self.button("term-create", Op::New, format!("{new} (N)"))
                        .h(px(32.))
                        .px_3()
                        .icon(icon("plus", 15.))
                        .label(new)
                        .when(!all, |b| b.primary()),
                );
                if all {
                    let resume = tr("全部接回", "Resume all");
                    actions = actions.child(
                        self.button("term-all", Op::ResumeAll, format!("{resume} (A)"))
                            .primary()
                            .h(px(32.))
                            .px_3()
                            .label(resume),
                    );
                }
            }
        }
        column()
            .absolute()
            .inset_0()
            .occlude()
            .items_center()
            .justify_center()
            .bg(rgba(0x04060ca8))
            .child(body.child(actions))
    }
}

impl Terminal {
    // The first Open (including Resume all) can precede the first paint.
    // Start at the actual window dimensions, not a provisional 80 × 24.
    pub(crate) fn measure_window(&mut self, w: &Window, cx: &App) {
        let mut area = w.viewport_size();
        area.width -= px(2. * INSET_X);
        area.height -= px(crate::ui::caption_height(w) + HEADER + FOOTER + 2. * INSET_Y);
        let mono = font(Theme::global(cx).tokens.typography.mono);
        let width = Viewport::cell_width(&mono, px(f32::from(self.font_size)), cx);
        if let Some(size) = Viewport::grid_size(area, width, line_height(self.font_size)) {
            self.initial_size = size;
        }
    }

    pub(crate) fn view(
        &self,
        mut session: Session,
        send: impl Fn(Command) + 'static,
        control: impl Fn(&Control, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> AnyElement {
        let chrome = Chrome {
            terminal: self,
            dispatch: Rc::new(control),
            cx,
        };
        let sid = session.sid;
        let mut body = column()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .children(session.notice.take());
        if let Some(tab) = self.current() {
            let viewport = tab.viewport.clone();
            let font_size = self.font_size;
            let open = tab.ready() && self.panel.is_none();
            let readable = self.panel.is_none() && !matches!(tab.phase, Phase::Opening(_));
            body = body
                .children(tab.notice.clone().map(|msg| {
                    row()
                        .w_full()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .bg(rgb(0x202536))
                        .text_color(rgb(MUTED))
                        .text_size(px(13.))
                        .child(div().flex_1().min_w_0().child(msg))
                        .when(matches!(tab.phase, Phase::Stopped) && self.can_add(), |v| {
                            let new = tr("新建终端", "New terminal");
                            v.child(
                                chrome
                                    .button("term-reopen", Op::New, format!("{new} ({SHIFTED}T)"))
                                    .icon(icon("plus", 14.))
                                    .label(new),
                            )
                        })
                        .child(
                            chrome
                                .button(
                                    "term-dismiss",
                                    Op::DismissNotice,
                                    tr("关闭提示", "Dismiss"),
                                )
                                .icon(icon("x", 14.)),
                        )
                }))
                .child(
                    canvas(
                        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                        move |bounds, hitbox, window, cx| {
                            let grid = viewport.paint(bounds, open, font_size, window, cx);
                            if readable {
                                pointer::listen(viewport, grid, hitbox, sid, send, window);
                            }
                        },
                    )
                    .mx(px(INSET_X))
                    .my(px(INSET_Y))
                    .min_h_0()
                    .flex_1(),
                );
        } else if let Some(since) = self.waiting {
            body = body
                .items_center()
                .justify_center()
                .text_color(rgb(MUTED))
                .child(waiting_message(
                    since,
                    tr("正在获取可用终端…", "Looking for available terminals…"),
                ));
        }
        let modal = self.panel.is_some() && !self.tabs.is_empty();
        if let Some(panel) = self.panel.filter(|_| !modal) {
            body = body.child(chrome.panel(panel, &session));
        }
        column()
            .relative()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(BG))
            .text_size(px(14.))
            .text_color(rgb(TEXT))
            .child(chrome.header(&session))
            .child(body)
            .child(chrome.footer(&session))
            .children(
                self.panel
                    .filter(|_| modal)
                    .map(|p| chrome.panel(p, &session)),
            )
            .into_any_element()
    }
}
