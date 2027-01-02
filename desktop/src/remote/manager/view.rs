//! Directory lists virtualize rows independently, even when the queue updates.
use super::*;
use std::ops::Range;

#[derive(Clone)]
struct Drag {
    owner: EntityId,
    source: Side,
    generation: u64,
    index: usize,
    label: String,
}

impl Render for Drag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        row()
            .rounded(px(8.))
            .px_3()
            .py_2()
            .bg(accent())
            .text_color(white())
            .child(icon("files", 16.))
            .child(div().truncate().max_w(px(216.)).child(self.label.clone()))
    }
}

fn tool(id: &'static str, glyph: &'static str, hint: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .compact()
        .size(px(29.))
        .rounded(px(7.))
        .icon(icon(glyph, 16.))
        .tooltip(hint)
        .accessibility_label(hint)
}

impl Manager {
    fn directory_row(&self, side: Side, i: usize, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let pane = self.pane(side);
        let entry = pane.rows.get(i)?;
        let folder = entry.kind == FileKind::Dir;
        let selected = pane.selected.rows.contains(&i);
        let generation = pane.generation;
        let click =
            move |this: &mut Self, event: &ClickEvent, tick: bool, cx: &mut Context<Self>| {
                if this.edit.is_some() {
                    return;
                }
                let pane = this.pane_mut(side);
                if !pane.ready() || pane.generation != generation {
                    return;
                }
                if !tick && folder && event.click_count() == 2 {
                    let child = pane.dir.child(pane.rows[i].name());
                    this.list(child, cx);
                } else {
                    let mods = event.modifiers();
                    pane.selected
                        .click(i, tick || mods.secondary(cx), mods.shift);
                    cx.notify();
                }
            };
        let name = entry.name().to_owned();
        let drag = Drag {
            owner: cx.entity_id(),
            source: side,
            generation,
            index: i,
            label: name.clone(),
        };
        Some(
            row()
                .id(("file-row", i))
                .w_full()
                .h(px(34.))
                .gap(px(8.))
                .pl_2()
                .pr_4()
                .rounded(px(6.))
                .cursor_pointer()
                .role(Role::Button)
                .aria_label(name.clone())
                .aria_selected(selected)
                .tooltip({
                    let name = name.clone();
                    move |w, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(name.clone()).build(w, cx)
                    }
                })
                .when(selected, |r| {
                    r.bg(shade(BLUE).opacity(0.115)).text_color(shade(BLUE))
                })
                .when(!selected, |r| r.hover(|s| s.bg(wash())))
                .on_click(cx.listener(move |this, event, _, cx| click(this, event, false, cx)))
                .when(pane.dir.writable(), |r| {
                    r.on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone()))
                })
                .child(
                    row()
                        .id(("check", i))
                        .justify_center()
                        .size(px(21.))
                        .on_click(cx.listener(move |this, event, _, cx| {
                            cx.stop_propagation();
                            click(this, event, true, cx);
                        }))
                        .child(
                            icon(if selected { "square-check" } else { "square" }, 15.).text_color(
                                if selected {
                                    shade(BLUE)
                                } else {
                                    shade(MUTED).opacity(0.62)
                                },
                            ),
                        ),
                )
                .child(
                    icon(if folder { "folder" } else { "file" }, 16.).text_color(if folder {
                        color(0xb96c07, 0xffc66b)
                    } else {
                        shade(MUTED)
                    }),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(px(13.))
                        .child(name),
                )
                .when(folder, |r| {
                    r.child(icon("chevron-right", 14.).text_color(shade(MUTED)))
                })
                .when(!folder, |r| {
                    r.child(note(queue::size(entry.size)).text_size(px(12.)).flex_none())
                }),
        )
    }

    fn directory_body(&self, side: Side, cx: &Context<Self>) -> Div {
        let pane = self.pane(side);
        let body = column()
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .px_1();
        if pane.pending.is_some() || pane.rows.is_empty() {
            let (glyph, text) =
                if pane.pending.is_some() && side == Side::Remote && self.queue.busy() {
                    (
                        "list-ordered",
                        tr("正在等待前面的传输…", "Waiting for earlier transfers…"),
                    )
                } else if pane.pending.is_some() {
                    ("loader-circle", tr("正在读取…", "Loading…"))
                } else if pane.error.is_some() {
                    ("circle-alert", tr("无法显示目录", "Folder unavailable"))
                } else if !pane.dir.writable() {
                    ("folder", tr("暂无共享文件夹", "No shared folders"))
                } else {
                    ("folder-open", tr("空文件夹", "Empty folder"))
                };
            return body
                .items_center()
                .justify_center()
                .gap_1()
                .child(icon(glyph, 23.).text_color(shade(MUTED)))
                .child(note(text));
        }
        let list = uniform_list(
            "entries",
            pane.rows.len(),
            cx.processor(move |this, range: Range<usize>, _, cx| {
                range
                    .filter_map(|i| this.directory_row(side, i, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&pane.scroll)
        .size_full();
        body.child(list)
            .child(Scrollbar::vertical(&pane.scroll).id("directory-scroll"))
    }

    fn title_row(&self, side: Side, cx: &Context<Self>) -> Div {
        let pane = self.pane(side);
        let local = side == Side::Local;
        let busy = pane.pending.is_some() || self.edit.is_some();
        let writable = pane.ready() && pane.dir.writable() && !busy;
        let (glyph, title) = if local {
            ("laptop", tr("本机", "This computer"))
        } else {
            ("monitor", tr("对方电脑", "Remote computer"))
        };
        row()
            .flex_none()
            .px_3()
            .h(px(47.))
            .gap_1()
            .child(badge_icon(glyph, shade(BLUE), 29.))
            .child(
                div()
                    .ml_1()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .when(local, |r| {
                r.child(
                    tool(
                        "choose-folder",
                        "folder-open",
                        tr("选择本机文件夹…", "Choose local folder…"),
                    )
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.choose_local(cx))),
                )
            })
            .child(
                tool("new-folder", "folder-plus", tr("新建文件夹", "New folder"))
                    .disabled(!writable)
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.begin_edit(side, false, w, cx)),
                    ),
            )
            .child(
                tool("rename", "pencil", tr("重命名", "Rename"))
                    .disabled(!writable || pane.selected.single().is_none())
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.begin_edit(side, true, w, cx)),
                    ),
            )
            .child(
                tool("refresh", "refresh-cw", tr("刷新", "Refresh"))
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.list(this.pane(side).dir.clone(), cx)
                    })),
            )
    }

    fn path_row(&self, side: Side, cx: &Context<Self>) -> Div {
        let pane = self.pane(side);
        let busy = pane.pending.is_some() || self.edit.is_some();
        let label = pane.dir.display();
        row()
            .flex_none()
            .mx_3()
            .mb_2()
            .p(px(2.))
            .gap_1()
            .rounded(px(8.))
            .bg(wash())
            .child(
                tool("home", "house", tr("主目录", "Home"))
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.list(
                            match side {
                                Side::Local => Folder::Local(file_manager::home()),
                                Side::Remote => Folder::Remote(vec![]),
                            },
                            cx,
                        )
                    })),
            )
            .child(
                tool("up", "arrow-up", tr("上一级", "Up one level"))
                    .disabled(busy || pane.dir.parent().is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(parent) = this.pane(side).dir.parent() {
                            this.list(parent, cx)
                        }
                    })),
            )
            .child(div().h(px(15.)).w(px(1.)).bg(shade(LINE)))
            .child(
                div()
                    .id("directory-path")
                    .flex_1()
                    .min_w_0()
                    .px_1()
                    .truncate()
                    .text_size(px(12.))
                    .child(label.clone())
                    .tooltip(move |w, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(label.clone()).build(w, cx)
                    }),
            )
    }

    fn editing(&self, edit: &Edit, cx: &Context<Self>) -> Div {
        row()
            .px_3()
            .pb_2()
            .flex_none()
            .gap_1()
            .child(note(if edit.original.is_some() {
                tr("重命名", "Rename")
            } else {
                tr("新建文件夹", "New folder")
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&edit.input).small()),
            )
            .child(
                tool("confirm-name", "check", tr("保存", "Save"))
                    .on_click(cx.listener(|this, _, w, cx| this.save_edit(w, cx))),
            )
            .child(
                tool("cancel-name", "x", tr("取消", "Cancel")).on_click(cx.listener(
                    |this, _, w, cx| {
                        this.edit = None;
                        w.focus(&this.focus, cx);
                        this.refresh_destinations(cx);
                        cx.notify();
                    },
                )),
            )
    }

    fn list_header(&self, side: Side, cx: &Context<Self>) -> Div {
        let pane = self.pane(side);
        let count = pane.rows.len();
        let selected = pane.selected.rows.len();
        let check = if selected == 0 {
            "square"
        } else if selected == count {
            "square-check"
        } else {
            "square-minus"
        };
        row()
            .flex_none()
            .h(px(30.))
            .pl_3()
            .pr_5()
            .gap_2()
            .border_y_1()
            .border_color(shade(LINE))
            .child(
                row()
                    .id("select-all")
                    .justify_center()
                    .size(px(21.))
                    .cursor_pointer()
                    .role(Role::Button)
                    .aria_label(tr("全选或取消全选", "Select or clear all"))
                    .child(icon(check, 15.).text_color(shade(if selected == 0 {
                        MUTED
                    } else {
                        BLUE
                    })))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.edit.is_some() {
                            return;
                        }
                        let pane = this.pane_mut(side);
                        if pane.ready() {
                            pane.selected.toggle_all(pane.rows.len());
                            cx.notify();
                        }
                    })),
            )
            .child(note(tr("名称", "Name")).flex_1().text_size(px(12.)))
            .child(note(tr("大小", "Size")).text_size(px(12.)))
    }

    fn transfer_controls(&self, side: Side, cx: &Context<Self>) -> Div {
        let pane = self.pane(side);
        let n = pane.selected.rows.len();
        let (glyph, label) = match side {
            Side::Local => ("arrow-right", tr("上传", "Upload")),
            Side::Remote => ("arrow-left", tr("下载", "Download")),
        };
        let caption = if n == 0 {
            format!("{} {}", pane.rows.len(), tr("项", "items"))
        } else {
            format!("{} {n} {}", tr("已选", "Selected"), tr("项", "items"))
        };
        let active = n > 0
            && self.remote.ready()
            && self.remote.dir.writable()
            && self.local.ready()
            && self.edit.is_none();
        row()
            .flex_none()
            .h(px(48.))
            .px_3()
            .border_t_1()
            .border_color(shade(LINE))
            .child(note(caption).min_w_0().flex_1().truncate())
            .child(
                Button::new("transfer")
                    .primary()
                    .small()
                    .rounded(px(7.))
                    .min_w(px(94.))
                    .icon(icon(glyph, 15.))
                    .label(label)
                    .disabled(!active)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.enqueue(side, None, cx);
                    })),
            )
    }

    fn folder_panel(&self, side: Side, cx: &Context<Self>) -> impl IntoElement {
        let pane = self.pane(side);
        let writable = pane.ready()
            && self.remote.dir.writable()
            && self.remote.ready()
            && self.edit.is_none();
        let mut panel = panel_surface()
            .id(("directory", side as usize))
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .when(self.active == side, |p| {
                p.border_color(shade(BLUE).opacity(0.35))
            })
            .capture_any_mouse_down(cx.listener(move |this, _, w, cx| {
                if this.edit.is_none() {
                    this.active = side;
                    w.focus(&this.focus, cx);
                    cx.notify();
                }
            }))
            .child(self.title_row(side, cx))
            .child(self.path_row(side, cx));
        if let Some(edit) = &self.edit
            && edit.side == side
        {
            panel = panel.child(self.editing(edit, cx));
        }
        if let Some(message) = &pane.error {
            panel = panel.child(
                row()
                    .mx_3()
                    .mb_2()
                    .gap_1()
                    .child(icon("circle-alert", 14.).text_color(color(0xb53642, 0xff9da6)))
                    .child(note(message.clone()).flex_1().min_w_0())
                    .child(tool("dismiss-error", "x", tr("关闭", "Dismiss")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.pane_mut(side).error = None;
                            cx.notify();
                        }),
                    )),
            );
        } else if !pane.dir.writable() {
            panel = panel.child(
                note(tr(
                    "双击常用文件夹后即可传输",
                    "Open a shared folder to enable transfers.",
                ))
                .text_size(px(12.))
                .mx_3()
                .mb_2(),
            );
        }
        panel
            .child(self.list_header(side, cx))
            .child(self.directory_body(side, cx))
            .child(self.transfer_controls(side, cx))
            .when(writable, |p| {
                p.drag_over::<Drag>(move |style, drag, _, _| {
                    if drag.source != side {
                        style.border_color(accent())
                    } else {
                        style
                    }
                })
                .on_drop(cx.listener(move |this, drag: &Drag, _, cx| {
                    let source = this.pane_mut(drag.source);
                    if drag.owner != cx.entity_id()
                        || drag.source == side
                        || !source.select_dragged(drag.generation, drag.index)
                    {
                        return;
                    }
                    this.enqueue(drag.source, None, cx);
                }))
            })
            .when(writable && side == Side::Remote, |p| {
                p.drag_over::<ExternalPaths>(|s, _, _, _| {
                    s.border_color(accent()).bg(shade(BLUE).opacity(0.14))
                })
                .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                    this.enqueue(Side::Local, Some(paths.paths().to_vec()), cx);
                }))
            })
    }

    fn key(&mut self, event: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if self.edit.is_some() {
            if matches!(key, "esc" | "escape") {
                self.edit = None;
                w.focus(&self.focus, cx);
                self.refresh_destinations(cx);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        let side = self.active;
        let pane = self.pane_mut(side);
        if !pane.ready() {
            return;
        }
        let mods = event.keystroke.modifiers;
        match key {
            "a" if mods.secondary(cx) => {
                pane.selected = Selection::default();
                pane.selected.toggle_all(pane.rows.len());
            }
            "up" | "down" if !mods.alt && !mods.platform => {
                if let Some(i) = pane
                    .selected
                    .step(pane.rows.len(), key == "down", mods.shift)
                {
                    pane.scroll.scroll_to_item(i, ScrollStrategy::Nearest);
                }
            }
            "backspace" | "up" if !event.is_held => {
                if let Some(parent) = pane.dir.parent() {
                    self.list(parent, cx);
                }
            }
            "enter" if !event.is_held => {
                if let Some(i) = pane.selected.single()
                    && pane.rows[i].kind == FileKind::Dir
                {
                    let child = pane.dir.child(pane.rows[i].name());
                    self.list(child, cx);
                }
            }
            "f2" if !event.is_held => self.begin_edit(side, true, w, cx),
            "f5" if !event.is_held => {
                let dir = pane.dir.clone();
                self.list(dir, cx);
            }
            "esc" | "escape" => pane.selected = Selection::default(),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for Manager {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        column()
            .size_full()
            .min_h_0()
            .p_3()
            .gap_3()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key))
            .child(
                row()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .gap_3()
                    .child(self.folder_panel(Side::Local, cx))
                    .child(self.folder_panel(Side::Remote, cx)),
            )
            .child(self.queue.view(w, cx))
    }
}
