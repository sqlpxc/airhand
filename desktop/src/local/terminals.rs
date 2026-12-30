//! Read-only local observation: no PTY input, resize, acknowledgements or
//! resume credentials. Only one visible reader may request output at a time.
use std::{cell::RefCell, rc::Rc};

use airhand_host::runtime::terminal::TerminalChunk;
use airhand_host::status::{AppStatus, HostChoice};
use airhand_proto::terminal::{CHUNK, TermSize};
use airhand_terminal::{
    Action as ScreenAction, Screen,
    frame::{BG, CursorShape},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use gpui_kit::component::scroll::Scrollbar;

use super::*;

const LINE_HEIGHT: f32 = 18.;
const VIEW_HEIGHT: f32 = 360.;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub choice: HostChoice,
    number: u32,
}

impl Target {
    pub fn of(view: &HostView, number: u32) -> Option<Self> {
        let term = view.terminals.iter().find(|t| t.number == number)?;
        Some(Self {
            choice: view.relay(&term.relay)?.choice.clone(),
            number,
        })
    }

    pub fn current(&self, app: &AppStatus) -> bool {
        let server = self.choice.namespace();
        self.choice.current(app)
            && app
                .host
                .terminals
                .iter()
                .any(|t| t.number == self.number && t.relay == server)
    }
}

pub(super) struct Reader {
    target: Target,
    output: Entity<Output>,
    _read: Task<()>,
}

impl Reader {
    pub fn current(&self, view: &HostView) -> bool {
        Target::of(view, self.target.number).as_ref() == Some(&self.target)
    }

    fn open(target: Target, shell: Shell, cx: &mut Context<Local>) -> Self {
        let output = cx.new(|_| Output::default());
        let view = output.downgrade();
        let reading = target.clone();
        // Hold the task in Local, not in the rendered element. Concealing the
        // page drops the read even if GPUI still retains the previous frame.
        let read = cx.spawn(async move |_, cx| {
            let mut offset = 0;
            while reading.current(&shell.hub.borrow()) {
                let result = shell.read_terminal_chunk(reading.number, offset).await;
                if !reading.current(&shell.hub.borrow()) {
                    break;
                }
                let Ok(Some((next, delay))) = view.update(cx, |out, cx| out.receive(result, cx))
                else {
                    break;
                };
                offset = next;
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
            }
        });
        Self {
            target,
            output,
            _read: read,
        }
    }
}

pub(super) fn counts(view: &HostView, server: &str) -> (usize, usize) {
    let terms = view.terminals.iter().filter(|t| t.relay == server);
    let attached = terms.clone().filter(|t| t.attached).count();
    (attached, terms.count() - attached)
}

impl Local {
    pub(super) fn terminals(&self, cx: &mut Context<Self>) -> Div {
        let host = &self.state;
        let access = match (host.view_only, host.remote_terminal) {
            (Some(true), _) => tr(
                "本机仅允许观看，无法打开远程终端。",
                "This device is view-only. Remote terminals are unavailable.",
            ),
            (_, Some(false)) => tr(
                "远程终端已关闭。可在「访问与隐私」中开启。",
                "Remote terminals are off. Enable them in Access & privacy.",
            ),
            _ => tr(
                "这里显示其他设备通过 Airhand 在本机打开的终端，包括断开后仍在运行的任务。",
                "Terminals opened on this computer by other Airhand devices appear here, even after they disconnect.",
            ),
        };
        let mut card = panel_surface()
            .p_5()
            .gap_3()
            .child(
                row()
                    .flex_wrap()
                    .justify_between()
                    .child(section_title(
                        "square-terminal",
                        tr("本机终端", "Local terminals"),
                    ))
                    .when(
                        host.remote_terminal.is_some() || host.view_only.is_some(),
                        |v| {
                            v.child(
                                Button::new("terminal-access")
                                    .small()
                                    .ghost()
                                    .icon(icon("sliders-horizontal", 15.))
                                    .label(tr("权限设置", "Permissions"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.select_area(Area::Permissions, cx)
                                    })),
                            )
                        },
                    ),
            )
            .child(note(access));
        if host.terminals.is_empty() {
            return card.child(column().gap_2().items_center().rounded_lg().px_4().py_6().bg(wash())
                .child(icon("terminal", 26.).text_color(shade(MUTED)))
                .child(div().font_weight(FontWeight::MEDIUM).child(tr(
                    "暂无运行中的终端", "No terminals running",
                )))
                .child(note(tr(
                    "要操作其他电脑，请在「我的设备」或「快速连接」中选择「终端」。",
                    "To work on another computer, choose Terminal in My devices or Quick connect.",
                )).text_center()));
        }
        let revision = self.reader_revision;
        for terminal in &host.terminals {
            let number = terminal.number;
            let id = number as usize;
            let target = Target::of(&self.state, number);
            let opened = self.reader.as_ref().filter(|reader| {
                Some(&reader.target) == target.as_ref()
                    && reader.target.current(&self.shell.hub.borrow())
            });
            let status = if terminal.attached {
                tr("已连接", "Connected")
            } else {
                tr("后台运行", "Background")
            };
            card = card
                .child(
                    row()
                        .gap_3()
                        .pt_3()
                        .border_t_1()
                        .border_color(shade(LINE))
                        .child(
                            column()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(div().truncate().font_weight(FontWeight::MEDIUM).child(
                                    format!(
                                        "#{number}  ·  {}",
                                        access::device_name(&terminal.name)
                                    ),
                                ))
                                .child(
                                    note(access::endpoint_name(&terminal.relay).to_owned())
                                        .truncate(),
                                ),
                        )
                        .child(
                            row()
                                .flex_none()
                                .gap_1()
                                .child(dot(if terminal.attached { GREEN } else { ORANGE }))
                                .child(note(status)),
                        )
                        .child(
                            Button::new(("view-terminal", id))
                                .small()
                                .disabled(target.is_none())
                                .label(if opened.is_some() {
                                    tr("关闭查看", "Close view")
                                } else {
                                    tr("只读查看", "View output")
                                })
                                .aria_expanded(opened.is_some())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let Some(target) = &target else { return };
                                    // A previous frame must not restart the read after
                                    // leaving this page or hiding the whole hub.
                                    if this.area != Area::Terminals
                                        || this.reader_revision != revision
                                        || !window.is_window_active()
                                        || !target.current(&this.shell.hub.borrow())
                                    {
                                        return;
                                    }
                                    this.reader_revision = this.reader_revision.wrapping_add(1);
                                    if this.reader.take().is_none_or(|r| r.target != *target) {
                                        this.reader = Some(Reader::open(
                                            target.clone(),
                                            this.shell.clone(),
                                            cx,
                                        ));
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            self.button(
                                ("end-terminal", id),
                                tr("结束终端", "End terminal"),
                                Action::EndTerminal { number },
                                cx,
                            )
                            .small()
                            .danger()
                            .outline(),
                        ),
                )
                .children(opened.map(|reader| reader.output.clone()));
        }
        card
    }
}

struct Stream {
    screen: Screen,
    size: TermSize,
    offset: u64,
    partial: Vec<u8>,
    gap: bool,
}

impl Default for Stream {
    fn default() -> Self {
        let size = TermSize::default();
        Self {
            screen: Screen::new(size.cols.into(), size.rows.into()),
            size,
            offset: 0,
            partial: Vec::new(),
            gap: false,
        }
    }
}

impl Stream {
    fn push(&mut self, chunk: TerminalChunk) -> anyhow::Result<bool> {
        anyhow::ensure!(
            chunk.data.len() <= CHUNK.div_ceil(3) * 4,
            "oversized output"
        );
        let data = STANDARD.decode(chunk.data)?;
        anyhow::ensure!(data.len() <= CHUNK, "oversized output");
        let next = chunk
            .offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("invalid terminal offset"))?;
        let size = chunk.size.sanitized();
        let gap = chunk.offset != self.offset;
        let changed = gap || self.size != size || !data.is_empty();
        if gap {
            self.gap = true;
            self.partial.clear();
            self.screen = Screen::new(size.cols.into(), size.rows.into());
        } else if self.size != size {
            self.screen.action(ScreenAction::Resize {
                cols: size.cols.into(),
                rows: size.rows.into(),
            });
        }
        self.offset = next;
        self.size = size;
        if data.is_empty() {
            return Ok(changed);
        }
        // The byte offset includes incomplete code points; only advance the
        // terminal parser through the last complete (or invalid) character.
        self.partial.extend_from_slice(&data);
        let mut rest = self.partial.as_slice();
        let mut text = String::with_capacity(rest.len());
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    text.push_str(s);
                    rest = &[];
                }
                Err(e) => {
                    let (valid, tail) = rest.split_at(e.valid_up_to());
                    text.push_str(std::str::from_utf8(valid)?);
                    rest = tail;
                    let Some(n) = e.error_len() else { break };
                    text.push(char::REPLACEMENT_CHARACTER);
                    rest = &rest[n..];
                }
            }
        }
        self.partial.drain(..self.partial.len() - rest.len());
        // Deliberately discard terminal replies and bell events.
        self.screen.update(&text);
        Ok(changed)
    }
}

#[derive(Default)]
struct Output {
    stream: Rc<RefCell<Stream>>,
    scroll: ScrollHandle,
    failed: bool,
    ended: bool,
}

impl Output {
    fn receive(
        &mut self,
        result: anyhow::Result<Option<TerminalChunk>>,
        cx: &mut Context<Self>,
    ) -> Option<(u64, u64)> {
        let mut stream = self.stream.borrow_mut();
        let more = matches!(&result, Ok(Some(chunk)) if chunk.more && !chunk.data.is_empty());
        let changed = match result {
            Ok(None) => {
                self.ended = true;
                cx.notify();
                return None;
            }
            Ok(Some(chunk)) => stream.push(chunk),
            Err(e) => Err(e),
        };
        let failed = changed.is_err();
        let changed = changed.unwrap_or(false);
        if changed {
            let frame = stream.screen.display(false);
            if frame.offset == 0 && !frame.alternate_or_mouse && frame.cursor != CursorShape::Hidden
            {
                let mut offset = self.scroll.offset();
                let top = px(LINE_HEIGHT) * frame.cursor_y;
                offset.y = offset.y.clamp(-top, px(VIEW_HEIGHT - LINE_HEIGHT) - top);
                self.scroll.set_offset(offset);
            }
        }
        if failed != self.failed || changed {
            self.failed = failed;
            cx.notify();
        }
        // Leave time for input and painting even on a busy terminal.
        let delay = if failed {
            1000
        } else if more {
            8
        } else if changed {
            100
        } else {
            250
        };
        Some((stream.offset, delay))
    }

    fn page(&self, action: ScreenAction, cx: &mut Context<Self>) {
        self.stream.borrow_mut().screen.action(action);
        self.scroll.scroll_to_bottom();
        cx.notify();
    }
}

impl Render for Output {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut view = column().gap_2();
        if self.ended {
            return view.child(note(tr("终端已结束。", "Terminal ended.")));
        }
        let mut stream = self.stream.borrow_mut();
        if stream.gap {
            view = view.child(note(tr(
                "部分较早的输出已被丢弃。",
                "Some earlier output is no longer available.",
            )));
        }
        if self.failed {
            view = view.child(
                note(tr(
                    "暂时无法读取终端输出，正在重试…",
                    "Can’t read terminal output. Retrying…",
                ))
                .text_color(cx.theme().danger),
            );
        }
        let frame = stream.screen.display(true);
        let lines = frame.rows as i32;
        let mut tools = row().flex_wrap().child(note(format!(
            "{}  ·  {} × {}",
            tr("只读", "Read only"),
            frame.cols,
            frame.rows
        )));
        if frame.history > 0 && !frame.alternate_or_mouse {
            for (id, title, delta, disabled) in [
                (
                    "term-earlier",
                    tr("上一页", "Earlier"),
                    lines,
                    frame.offset == frame.history,
                ),
                (
                    "term-later",
                    tr("下一页", "Later"),
                    -lines,
                    frame.offset == 0,
                ),
                ("term-live", tr("最新", "Latest"), 0, frame.offset == 0),
            ] {
                tools = tools.child(
                    Button::new(id)
                        .small()
                        .label(title)
                        .disabled(disabled)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let action = if delta == 0 {
                                ScreenAction::Bottom
                            } else {
                                ScreenAction::Scroll {
                                    lines: delta,
                                    x: 0,
                                    y: 0,
                                }
                            };
                            this.page(action, cx);
                        })),
                );
            }
        }
        let mono = font(cx.theme().mono_font_family.clone());
        let text = cx.text_system();
        let w = text
            .ch_advance(text.resolve_font(&mono), px(13.))
            .unwrap_or(px(8.))
            .max(px(1.));
        let h = px(LINE_HEIGHT);
        let grid_size = size(w * frame.cols, h * frame.rows);
        let screen = self.stream.clone();
        let grid = canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                let mut stream = screen.borrow_mut();
                let frame = stream.screen.display(true);
                if frame.syncing {
                    window.request_animation_frame();
                }
                let clip = window.content_mask().bounds;
                for &y in &frame.lines {
                    let top = bounds.origin.y + h * y;
                    if top + h < clip.top() || top > clip.bottom() {
                        continue;
                    }
                    frame.runs(y, |run| {
                        let origin = point(bounds.origin.x + w * run.column, top);
                        if run.bg != BG {
                            window.paint_quad(fill(
                                Bounds::new(origin, size(w * run.width, h)),
                                rgb(run.bg),
                            ));
                        }
                        if run.text.is_empty() {
                            return;
                        }
                        let mut face = mono.clone();
                        if run.bold {
                            face = face.bold();
                        }
                        if run.italic {
                            face = face.italic();
                        }
                        let style = TextRun {
                            len: run.text.len(),
                            font: face,
                            color: rgb(run.fg).into(),
                            underline: run.underline.then_some(UnderlineStyle {
                                thickness: px(1.),
                                ..Default::default()
                            }),
                            strikethrough: run.strikeout.then_some(StrikethroughStyle {
                                thickness: px(1.),
                                ..Default::default()
                            }),
                            ..Default::default()
                        };
                        let line = window.text_system().shape_line(
                            run.text.to_owned().into(),
                            px(13.),
                            &[style],
                            Some(w),
                        );
                        let _ = line.paint(origin, h, TextAlign::Left, None, window, cx);
                    });
                }
                if frame.cursor != CursorShape::Hidden {
                    let at = bounds.origin
                        + point(w * frame.cursor_x, h * (frame.cursor_y + 1) - px(2.));
                    window.paint_quad(fill(Bounds::new(at, size(w, px(2.))), rgb(0xaab8ff)));
                }
            },
        )
        .w(grid_size.width)
        .h(grid_size.height)
        .flex_none();
        let viewport = div()
            .id("local-output")
            .w_full()
            .h(grid_size.height.min(px(VIEW_HEIGHT)))
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .child(grid);
        // Clip the grid before the tracks. Add the same gutter to the reported
        // content and viewport so dragging still reaches the last row and column.
        let gutter = Scrollbar::width();
        let bars = Scrollbar::new(&self.scroll)
            .viewport_from_layout()
            .scroll_size(size(grid_size.width + gutter, grid_size.height + gutter));
        view.child(tools).child(
            column().rounded_lg().bg(rgb(BG)).pl_2().pt_2().child(
                column()
                    .relative()
                    .pr(gutter)
                    .pb(gutter)
                    .child(viewport)
                    .child(div().absolute().inset_0().child(bars)),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{CHUNK, Engine, STANDARD, ScreenAction, Stream, TerminalChunk};

    fn chunk(offset: u64, data: &[u8]) -> TerminalChunk {
        TerminalChunk {
            size: Default::default(),
            offset,
            data: STANDARD.encode(data),
            more: false,
        }
    }

    #[test]
    fn local_reader_tracks_wire_offsets_and_keeps_utf8_and_ansi_state() {
        let mut stream = Stream::default();
        stream.push(chunk(0, b"\x1b[3")).unwrap();
        stream.push(chunk(3, b"2m\xe4\xb8")).unwrap();
        stream.push(chunk(7, b"\xad\xff")).unwrap();
        assert_eq!(stream.offset, 9);
        assert_eq!(stream.screen.action(ScreenAction::Copy), "中\u{fffd}");
        assert!(!stream.gap);
        stream.push(chunk(9, b"\xe4")).unwrap();
        stream.push(chunk(100, b"new")).unwrap();
        assert_eq!(stream.screen.action(ScreenAction::Copy), "new");
        assert!(stream.gap);
        assert_eq!(stream.offset, 103);
    }

    #[test]
    fn bad_output_does_not_move_the_read_offset() {
        let mut stream = Stream::default();
        assert!(stream.push(chunk(0, &vec![0; CHUNK + 1])).is_err());
        assert!(stream.push(chunk(u64::MAX, b"a")).is_err());
        assert_eq!(stream.offset, 0);
    }
}
