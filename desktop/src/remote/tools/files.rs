//! One manual transfer per clipboard lease. Hiding this panel must not cancel
//! a send: the user usually closes it to paste into the remote file manager.
use super::*;
use airhand_clipboard::clipfiles::receive;
use airhand_link::files::{FileSend, SendState};
use airhand_proto::files::FileError;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Transfers {
    // A picker or directory scan may outlive a connection. Dropping the token
    // invalidates both its result and the permission to publish a selection.
    pending: Option<Arc<()>>,
    job: Option<Job>,
    error: Option<String>,
    refresh: Option<Task<()>>,
}

enum Operation {
    Send(FileSend),
    Receive(receive::Job),
}

struct Job {
    id: Arc<()>,
    title: String,
    operation: Operation,
    meter: Meter,
}

impl Transfers {
    fn busy(&self, host: Option<Platform>) -> bool {
        self.pending.is_some()
            || self
                .job
                .as_ref()
                .is_some_and(|job| !job.status(host).finished)
    }
}

#[derive(Default)]
struct Meter {
    last: Option<(Instant, u64)>,
    speed: u64,
}

impl Meter {
    fn sample(&mut self, now: Instant, bytes: u64) -> u64 {
        let (start, previous) = *self.last.get_or_insert((now, bytes));
        let elapsed = now.duration_since(start);
        if elapsed >= Duration::from_millis(500) {
            self.speed = (bytes.saturating_sub(previous) as f64 / elapsed.as_secs_f64()) as u64;
            self.last = Some((now, bytes));
        }
        self.speed
    }
}

fn size_label(bytes: u64) -> String {
    let (scale, unit) = match bytes {
        0..1024 => return format!("{bytes} B"),
        1024..1_048_576 => (1024., "KiB"),
        1_048_576..1_073_741_824 => (1_048_576., "MiB"),
        _ => (1_073_741_824., "GiB"),
    };
    format!("{:.1} {unit}", bytes as f64 / scale)
}

fn selection(name: &str, count: usize) -> String {
    if count == 1 {
        name.to_owned()
    } else {
        format!("{count} {} · {name}", tr("项", "items"))
    }
}

fn send_error(error: FileError) -> &'static str {
    match error {
        FileError::TooLarge => tr(
            "超出中转服务器的大小限制。",
            "The selection exceeds the relay limit.",
        ),
        FileError::TooMany => tr(
            "项目过多，请分批发送。",
            "Too many items. Send smaller batches.",
        ),
        FileError::Denied => tr("没有文件访问权限。", "File access was denied."),
        FileError::NotFound | FileError::Changed => tr(
            "源文件已移动或更改，请重新选择。",
            "Source moved or changed. Select it again.",
        ),
        FileError::Expired | FileError::Closed => tr(
            "文件清单已失效，请重新选择。",
            "Selection expired. Select the files again.",
        ),
        FileError::Busy => tr("传输繁忙，请稍后再试。", "Transfer busy. Try again later."),
        _ => tr(
            "无法发送所选项目，请检查文件名和读取权限。",
            "Could not send the selection. Check names and read access.",
        ),
    }
}

fn paste_hint(host: Option<Platform>) -> &'static str {
    if host == Some(Platform::Mac) {
        tr(
            "在对方 Mac 的 Airhand 菜单栏点「接收文件到…」。",
            "On the remote Mac, choose Receive files to… in the Airhand menu bar.",
        )
    } else {
        tr(
            "在对方的目标文件夹按 Ctrl+V 开始传输。",
            "Press Ctrl+V in the remote destination folder to start.",
        )
    }
}

struct Status {
    done: u64,
    total: Option<u64>,
    text: String,
    running: bool,
    finished: bool,
}

impl Status {
    fn remaining(&self, speed: u64) -> Option<String> {
        let remaining = self.total?.checked_sub(self.done)?;
        if !self.running || speed == 0 || remaining == 0 {
            return None;
        }
        let seconds = remaining.div_ceil(speed);
        Some(format!(
            "{} {}:{:02}",
            tr("剩余", "Left"),
            seconds / 60,
            seconds % 60
        ))
    }
}

impl Job {
    fn status(&self, host: Option<Platform>) -> Status {
        match &self.operation {
            Operation::Send(send) => {
                let p = send.progress();
                let mut text = match p.state {
                    SendState::Waiting => paste_hint(host),
                    SendState::Sending => tr("发送中", "Sending"),
                    SendState::Sent => tr(
                        "已发出，请在对方设备确认保存结果。",
                        "Sent. Check the destination on the remote computer.",
                    ),
                    SendState::Cancelled => tr("已取消发送", "Send cancelled"),
                    SendState::Failed(error) => send_error(error),
                }
                .to_owned();
                if p.state == SendState::Waiting && p.total == Some(0) {
                    text.push_str(tr(
                        " 仅含空项目，保存后请停止共享。",
                        " Empty items only. Stop sharing after saving.",
                    ));
                }
                Status {
                    done: p.bytes,
                    total: p.total,
                    text,
                    running: matches!(p.state, SendState::Sending),
                    finished: !matches!(p.state, SendState::Waiting | SendState::Sending),
                }
            }
            Operation::Receive(job) => {
                use receive::State;
                let p = job.progress();
                let finished = !matches!(p.state, State::Running);
                let text = match p.state {
                    State::Running if p.total.is_none() && p.done == 0 => {
                        tr("正在读取目录…", "Reading folders…").into()
                    }
                    State::Running => tr("接收中", "Receiving").into(),
                    State::Complete { saved, skipped } => {
                        let mut text =
                            format!("{} {saved} {}", tr("已保存", "Saved"), tr("项", "item(s)"));
                        if skipped > 0 {
                            text.push_str(&format!(
                                " · {} {skipped} {}",
                                tr("跳过", "Skipped"),
                                tr("项", "item(s)")
                            ));
                        }
                        text
                    }
                    State::Cancelled => tr("已取消接收", "Receive cancelled").into(),
                    State::Failed(error) => error,
                };
                Status {
                    done: p.done,
                    total: p.total,
                    text,
                    running: !finished && (p.done > 0 || p.total.is_some()),
                    finished,
                }
            }
        }
    }

    fn card(&mut self, status: Status, cx: &Context<Remote>) -> Div {
        let speed = self.meter.sample(Instant::now(), status.done);
        let glyph = match self.operation {
            Operation::Send(_) => "upload",
            Operation::Receive(_) => "download",
        };
        let mut detail = size_label(status.done);
        if let Some(total) = status.total {
            detail.push_str(&format!(" / {}", size_label(total)));
        }
        if status.running {
            detail.push_str(&format!("  ·  {}/s", size_label(speed)));
        }
        let remaining = status.remaining(speed);
        let mut card = column()
            .gap_1()
            .rounded(px(9.))
            .p_2()
            .bg(shade(BLUE).opacity(0.07))
            .child(
                row().child(icon(glyph, 16.).text_color(shade(BLUE))).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .child(self.title.clone()),
                ),
            )
            .child(
                row()
                    .child(caption(status.text).flex_1())
                    .when_some(remaining, |r, label| {
                        r.child(note(label).flex_none().text_size(px(12.)))
                    }),
            );
        if let Some(total) = status.total.filter(|&total| total > 0) {
            let ratio = status.done.min(total) as f64 / total as f64;
            let percent = (ratio * 100.).floor() as u32;
            card = card
                .child(
                    div()
                        .h(px(4.))
                        .w_full()
                        .rounded_full()
                        .bg(shade(BLUE).opacity(0.14))
                        .child(
                            div()
                                .h_full()
                                .rounded_full()
                                .w(relative(ratio as f32))
                                .bg(accent()),
                        ),
                )
                .child(
                    row()
                        .justify_between()
                        .child(caption(detail).flex_1())
                        .child(div().text_size(px(12.)).child(format!("{percent}%"))),
                );
        } else if status.done > 0 {
            card = card.child(caption(detail));
        }
        let (glyph, label) = if status.finished {
            ("x", tr("关闭记录", "Dismiss"))
        } else if status.total == Some(0) && matches!(self.operation, Operation::Send(_)) {
            ("square-stop", tr("停止共享", "Stop sharing"))
        } else {
            ("square-stop", tr("取消传输", "Cancel transfer"))
        };
        let id = self.id.clone();
        card.child(
            command(cx, "cancel-transfer", glyph, label, false).on_click(cx.listener(
                move |this, _, _, cx| {
                    let files = &mut this.tools.files;
                    // The job's Drop revokes just its own offer or cancels the download.
                    if files
                        .job
                        .as_ref()
                        .is_some_and(|job| Arc::ptr_eq(&job.id, &id))
                    {
                        files.job = None;
                        cx.notify();
                    }
                },
            )),
        )
    }
}

impl Remote {
    pub(in crate::remote) fn files_available(&self) -> bool {
        matches!(self.platform, Some(Platform::Windows | Platform::Mac)) && self.clipboard_ready()
    }

    fn transfer_allowed(&self, sid: u32) -> bool {
        self.sid() == Some(sid) && self.files_available() && self.syncing()
    }

    fn open_manager(&self, sid: u32, cx: &mut Context<Self>) {
        if self.sid() != Some(sid)
            || self.dock.panel != Some(Panel::Files)
            || !self.files_available()
            || self.tools.files.busy(self.platform)
        {
            return;
        }
        let device = self.launch.device.clone();
        let mode = ConnectionMode::Files;
        let launch = SessionLaunch {
            session: mode
                .session_defaults(&device, self.workspace.read(cx).profile.session_defaults),
            view: Vec::new(),
            route: self.launch.route,
            extension_override: None,
            device,
            mode,
        };
        let task =
            crate::sessions::launch(launch, self.controller.clone(), self.workspace.clone(), cx);
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |this, cx| {
                    if this.sid() == Some(sid) {
                        this.notice = Some(format!(
                            "{} {error:#}",
                            tr("无法打开文件管理器。", "Could not open the file manager.")
                        ));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(in crate::remote) fn files_panel(&mut self, sid: u32, cx: &mut Context<Self>) -> Div {
        let mut panel = column().w_full().flex_none().gap_2();
        // Opening another Airhand window ends clipboard sharing. Do not
        // interrupt an in-progress quick transfer to show the file manager.
        if !self.tools.files.busy(self.platform) {
            panel = panel
                .child(
                    command(
                        cx,
                        "open-file-manager",
                        "folder-open",
                        tr("打开文件管理器", "Open file manager"),
                        true,
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if w.is_window_active() {
                            this.open_manager(sid, cx);
                        }
                    })),
                )
                .child(divider());
        }
        if !self.syncing() {
            return panel.child(caption(tr(
                "文件管理器可直接收发。若要在此窗口复制粘贴，请开启同步，双方新复制的文字和图片也会同步。",
                "The file manager works without clipboard sync. Enable sync for quick transfers, including newly copied text and images.",
            ))).child(self.clipboard_switch(sid, cx));
        }
        // A still desktop may not deliver a frame while the transfer runs.
        // Poll only the open flyout, including changes to remote offers.
        let files = &mut self.tools.files;
        if files.refresh.as_ref().is_none_or(Task::is_ready) {
            files.refresh = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    if !this
                        .update(cx, |this, cx| {
                            if this.dock.panel != Some(Panel::Files) {
                                return false;
                            }
                            cx.notify();
                            true
                        })
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            }));
        }
        if let Some(pending) = &files.pending {
            let token = Arc::downgrade(pending);
            return panel
                .child(caption(tr("正在准备传输…", "Preparing transfer…")))
                .child(
                    command(
                        cx,
                        "cancel-picker",
                        "square-stop",
                        tr("取消", "Cancel"),
                        false,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if token.strong_count() != 0 {
                            this.tools.files.pending = None;
                            cx.notify();
                        }
                    })),
                );
        }
        if let Some(job) = &mut files.job {
            let status = job.status(self.platform);
            let finished = status.finished;
            panel = panel.child(job.card(status, cx));
            if !finished {
                return panel;
            }
        }
        if let Some(error) = &files.error {
            panel = panel.child(caption(error.clone()));
        }
        let mut send = grid(2);
        for (folder, id, glyph, label) in [
            (
                false,
                "send-files",
                "file-up",
                tr("选择文件…", "Choose files…"),
            ),
            (
                true,
                "send-folder",
                "folder-up",
                tr("选择文件夹…", "Choose folders…"),
            ),
        ] {
            send = send.child(command(cx, id, glyph, label, false).on_click(cx.listener(
                move |this, _, w, cx| {
                    if w.is_window_active() {
                        this.pick_transfer(sid, folder, None, cx);
                    }
                },
            )));
        }
        panel = panel
            .child(section_label(tr(
                "发送到对方电脑",
                "Send to remote computer",
            )))
            .child(send)
            .child(caption(paste_hint(self.platform)))
            .child(divider())
            .child(section_label(tr("接收到本机", "Receive on this computer")));
        if let Some(offer) = self.controller.service.incoming_files(sid) {
            let items = offer.items();
            let title = selection(items[0].name(), items.len());
            panel.child(caption(title).truncate()).child(
                command(
                    cx,
                    "save-files",
                    "folder-down",
                    tr("接收文件到…", "Save files to…"),
                    true,
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    if w.is_window_active() {
                        this.pick_transfer(sid, true, Some(offer.clone()), cx);
                    }
                })),
            )
        } else {
            panel.child(caption(tr(
                "在对方电脑上复制文件或文件夹，再回到这里选择保存位置。",
                "Copy files or folders on the remote computer, then choose a save location here.",
            )))
        }
    }

    fn pick_transfer(
        &mut self,
        sid: u32,
        folder: bool,
        incoming: Option<RemoteOffer>,
        cx: &mut Context<Self>,
    ) {
        if self.dock.panel != Some(Panel::Files)
            || !self.transfer_allowed(sid)
            || self.tools.files.busy(self.platform)
        {
            return;
        }
        let service = &self.controller.service;
        let (permit, prompt) = if let Some(offer) = &incoming {
            if service.incoming_files(sid).as_ref() != Some(offer) {
                self.tools.files.error = Some(send_error(FileError::Expired).into());
                cx.notify();
                return;
            }
            (None, tr("选择本机保存位置", "Choose destination folder"))
        } else {
            let Some(permit) = service.begin_file_send(sid) else {
                return;
            };
            (
                Some(permit),
                if folder {
                    tr("选择要发送的文件夹", "Choose folders to send")
                } else {
                    tr("选择要发送的文件", "Choose files to send")
                },
            )
        };
        let token = Arc::new(());
        let active = Arc::downgrade(&token);
        let files = &mut self.tools.files;
        files.pending = Some(token);
        files.error = None;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: incoming.is_none(),
            prompt: Some(prompt.into()),
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let paths = picker.await.ok().and_then(Result::ok);
            if active.strong_count() == 0 {
                return;
            }
            let result = match (paths, permit, incoming) {
                (Some(None), ..) => None,
                (Some(Some(paths)), Some(permit), _) if !paths.is_empty() => {
                    let title = selection(
                        &paths[0].file_name().unwrap_or_default().to_string_lossy(),
                        paths.len(),
                    );
                    let valid = active.clone();
                    let result = cx
                        .background_spawn(async move {
                            permit.send_while(&paths, || valid.strong_count() != 0)
                        })
                        .await;
                    Some(
                        result
                            .map(|send| (title, Operation::Send(send)))
                            .map_err(|e| send_error(e).to_owned()),
                    )
                }
                (Some(Some(paths)), None, Some(offer)) if paths.len() == 1 => {
                    let items = offer.items();
                    let title = selection(items[0].name(), items.len());
                    let current = this
                        .update(cx, |this, _| {
                            this.transfer_allowed(sid)
                                && this.controller.service.incoming_files(sid).as_ref()
                                    == Some(&offer)
                        })
                        .unwrap_or(false);
                    Some(if current {
                        receive::start(offer, paths[0].clone(), airhand_host::i18n::is_zh())
                            .map(|job| (title, Operation::Receive(job)))
                            .map_err(|e| e.to_string())
                    } else {
                        Err(send_error(FileError::Expired).into())
                    })
                }
                _ => Some(Err(tr(
                    "无法打开文件选择器。",
                    "Could not open the file picker.",
                )
                .into())),
            };
            let _ = this.update(cx, |this, cx| {
                if active.strong_count() == 0 {
                    return;
                }
                this.tools.files.pending = None;
                if this.sid() != Some(sid) || !this.syncing() {
                    return;
                }
                match result {
                    Some(Ok((title, operation))) => {
                        this.tools.files.job = Some(Job {
                            id: Arc::new(()),
                            title,
                            operation,
                            meter: Meter::default(),
                        });
                    }
                    Some(Err(error)) => this.tools.files.error = Some(error),
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::{Meter, Status, selection, size_label};
    use std::time::{Duration, Instant};

    #[test]
    fn transfer_speed_uses_elapsed_time_and_returns_to_idle() {
        let mut meter = Meter::default();
        let start = Instant::now();
        assert_eq!(meter.sample(start, 0), 0);
        assert_eq!(meter.sample(start + Duration::from_millis(250), 512), 0);
        assert_eq!(meter.sample(start + Duration::from_millis(500), 1024), 2048);
        assert_eq!(meter.sample(start + Duration::from_secs(1), 1024), 0);
    }

    #[test]
    fn sizes_and_file_names_are_unambiguous() {
        assert_eq!(size_label(0), "0 B");
        assert_eq!(size_label(1024), "1.0 KiB");
        assert_eq!(size_label(3 << 30), "3.0 GiB");
        assert_eq!(selection("资料.zip", 1), "资料.zip");
    }

    #[test]
    fn estimates_require_a_known_total_and_a_nonzero_rate() {
        let mut s = Status {
            done: 1,
            total: None,
            text: String::new(),
            running: true,
            finished: false,
        };
        assert_eq!(s.remaining(2), None);
        s.total = Some(122);
        assert_eq!(s.remaining(0), None);
        assert!(s.remaining(2).unwrap().ends_with("1:01"));
        s.done = 122;
        assert_eq!(s.remaining(2), None);
    }
}
