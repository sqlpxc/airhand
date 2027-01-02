//! Keep the exact destination with each submission. Navigating elsewhere
//! must never retarget a pending download or refresh the wrong folder.
use super::*;
use airhand_link::files::TransferPolicy;

const MAX_RECONNECTS: u8 = 3;

fn route(policy: TransferPolicy) -> String {
    if policy.direct {
        return tr("直连", "Direct").into();
    }
    let mut text = match policy.relay_limit {
        Some(0) => {
            return tr(
                "中转禁止传文件，请使用直连",
                "Relay transfers disabled. Use a direct connection.",
            )
            .into();
        }
        Some(n) => format!("{} {}", tr("中转每批上限", "Relay batch limit"), size(n)),
        None if policy.segment.is_some() => tr("中转", "Relay").into(),
        None => tr("中转不限大小", "Relay · no size limit").into(),
    };
    if let Some(n) = policy.segment {
        text.push_str(&format!(
            " · {} {}",
            tr("自动分片", "Auto segment"),
            size(n)
        ));
    }
    text
}

#[derive(Default)]
pub(super) struct Queue {
    rows: Vec<Transfer>,
    scroll: UniformListScrollHandle,
    policy: Option<TransferPolicy>,
}

#[derive(PartialEq, Eq)]
enum State {
    Queued,
    Running,
    Checking,
    Retrying(u8),
    Interrupted,
    Awaiting,
    Cancelling,
    Saved(u32),
    Cancelled,
    Failed(String),
}

impl State {
    fn pending(&self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Running
                | Self::Checking
                | Self::Retrying(_)
                | Self::Awaiting
                | Self::Cancelling
        )
    }
}

pub(super) struct Transfer {
    id: u64,
    name: String,
    count: usize,
    dest: Folder,
    // A new submission gets a new UI id, but preserves the original token,
    // sources and destination even after either pane has navigated elsewhere.
    action: Option<Action>,
    // A machine key can survive an agent restart or a Windows user switch.
    // Lock even failed jobs against manual retry until this scope is confirmed.
    awaiting_scope: Option<[u8; 16]>,
    reconnects: u8,
    verified: bool,
    limit: Option<u64>,
    resuming: bool,
    started: bool,
    state: State,
    done: u64,
    total: Option<u64>,
    sample: Option<(Instant, u64)>,
    rate: u64,
}

pub(super) fn size(bytes: u64) -> String {
    let (unit, label) = match bytes {
        0..1024 => return format!("{bytes} B"),
        1024..1_048_576 => (1024., "KiB"),
        1_048_576..1_073_741_824 => (1_048_576., "MiB"),
        _ => (1_073_741_824., "GiB"),
    };
    format!("{:.1} {label}", bytes as f64 / unit)
}

impl Transfer {
    pub(super) fn new(id: u64, action: &Action) -> Option<Self> {
        let (name, count, dest) = match action {
            Action::Upload { dir, paths, .. } => (
                paths.first()?.file_name()?.to_string_lossy().into_owned(),
                paths.len(),
                Folder::Remote(dir.clone()),
            ),
            Action::Download { dest, names, .. } => (
                names.first()?.clone(),
                names.len(),
                Folder::Local(dest.clone()),
            ),
            _ => return None,
        };
        Some(Self {
            id,
            name,
            count,
            dest,
            action: Some(action.clone()),
            awaiting_scope: None,
            reconnects: 0,
            verified: false,
            limit: None,
            resuming: false,
            started: false,
            state: State::Queued,
            done: 0,
            total: None,
            sample: None,
            rate: 0,
        })
    }

    fn reset_rate(&mut self) {
        self.sample = None;
        self.rate = 0;
        self.limit = None;
    }

    fn cancel(&mut self) -> Option<Action> {
        if self.state == State::Awaiting {
            // No worker owns this job in the new connection yet.
            self.state = State::Cancelled;
            self.awaiting_scope = None;
            return self.action.take();
        }
        self.state = State::Cancelling;
        None
    }

    fn stop_resume(&mut self) {
        self.awaiting_scope = None;
        self.action = None;
        self.state = State::Failed(
            tr(
                "无法确认原用户或续传记录，请核对两侧目录后重新选择。",
                "Could not confirm the original account or transfer state. Check both folders and select the files again.",
            )
            .into(),
        );
    }

    fn retry(&mut self, next: &mut u64, verified: bool, submit: impl FnOnce(u64, Action) -> bool) {
        if self.awaiting_scope.is_some() {
            return;
        }
        let Some(action @ (Action::Upload { .. } | Action::Download { .. })) = &self.action else {
            return;
        };
        let automatic = self.state == State::Awaiting;
        if !automatic && !matches!(self.state, State::Failed(_) | State::Interrupted) {
            return;
        }
        *next += 1;
        if !submit(*next, action.clone()) {
            self.state = State::Failed(busy());
            return;
        }
        self.id = *next;
        self.reconnects = if automatic { self.reconnects + 1 } else { 0 };
        self.resuming = verified && self.started;
        self.started = false;
        self.reset_rate();
        self.state = State::Queued;
    }

    fn progress(&mut self, done: u64, total: Option<u64>, now: Instant) {
        // The first report may already include gigabytes from a checkpoint.
        if done < self.done {
            self.sample = None;
            self.rate = 0;
        }
        let (at, bytes) = *self.sample.get_or_insert((now, done));
        let elapsed = now.duration_since(at).as_secs_f64();
        if elapsed >= 0.5 {
            self.rate = (done.saturating_sub(bytes) as f64 / elapsed) as u64;
            self.sample = Some((now, done));
        }
        self.done = done;
        self.total = total;
    }

    fn status(&self) -> (String, Rgba) {
        match &self.state {
            State::Queued => (tr("排队中", "Queued").into(), shade(MUTED)),
            State::Checking => (
                tr("正在校验 SHA-256…", "Checking SHA-256…").into(),
                shade(BLUE),
            ),
            State::Interrupted => (
                tr("连接中断，等待重连", "Interrupted · waiting for connection").into(),
                shade(MUTED),
            ),
            State::Awaiting => (
                tr("等待确认续传支持…", "Checking resume support…").into(),
                shade(MUTED),
            ),
            State::Retrying(attempt) => (
                format!("{} · {attempt}/3", tr("等待重试", "Waiting to retry")),
                shade(MUTED),
            ),
            State::Running if self.done == 0 && self.total.is_none() => {
                (tr("正在准备…", "Preparing…").into(), shade(BLUE))
            }
            State::Running => {
                let mut text = if self.resuming {
                    format!("{} · {}", tr("续传", "Resuming"), size(self.done))
                } else {
                    size(self.done)
                };
                if let Some(total) = self.total {
                    text.push_str(&format!(" / {}", size(total)));
                }
                if self.rate != 0 {
                    text.push_str(&format!(" · {}/s", size(self.rate)));
                    if let Some(total) = self.total.filter(|&n| n > self.done) {
                        let seconds = (total - self.done).div_ceil(self.rate);
                        text.push_str(&format!(
                            " · {} {}:{:02}",
                            tr("剩余", "Left"),
                            seconds / 60,
                            seconds % 60
                        ));
                    }
                }
                (text, shade(BLUE))
            }
            State::Cancelling => (tr("正在取消…", "Cancelling…").into(), shade(MUTED)),
            State::Saved(0) if self.verified => (
                tr("已完成 · SHA-256 校验通过", "Complete · SHA-256 verified").into(),
                color(0x087d5b, 0x6beacb),
            ),
            State::Saved(0) => (tr("已完成", "Complete").into(), color(0x087d5b, 0x6beacb)),
            State::Saved(n) => (
                format!("{} {n} {}", tr("已跳过", "Skipped"), tr("项", "items")),
                color(0x965300, 0xffc770),
            ),
            State::Cancelled => (tr("已取消", "Cancelled").into(), shade(MUTED)),
            State::Failed(error) => (error.clone(), color(0xb53642, 0xff9da6)),
        }
    }

    fn render(&self, cx: &Context<Manager>) -> Div {
        let id = self.id;
        let upload = self.dest.side() == Side::Remote;
        let (status, tint) = self.status();
        let name = if self.count > 1 {
            format!("{} {} · {}", self.count, tr("项", "items"), self.name)
        } else {
            self.name.clone()
        };
        let mut item = row()
            .w_full()
            .h(px(46.))
            .pl_3()
            .pr_4()
            .gap_3()
            .child(badge_icon(
                if upload { "upload" } else { "download" },
                shade(BLUE),
                28.,
            ))
            .child(
                column()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(name),
                    )
                    .child(
                        note(format!(
                            "{}  {}",
                            if upload {
                                tr("上传到", "Upload to")
                            } else {
                                tr("下载到", "Download to")
                            },
                            self.dest.display()
                        ))
                        .truncate()
                        .text_size(px(11.)),
                    ),
            );
        let mut progress = column().min_w_0().flex_1().items_end().gap_1().child(
            div()
                .id(("status", id as usize))
                .text_color(tint)
                .text_size(px(12.))
                .truncate()
                .max_w_full()
                .child(status.clone())
                .tooltip(move |w, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(status.clone()).build(w, cx)
                }),
        );
        if self.state == State::Running
            && let Some(total) = self.total.filter(|&n| n > 0)
        {
            let fraction = self.done.min(total) as f64 / total as f64;
            progress = progress.child(
                row()
                    .w_full()
                    .items_center()
                    .child(
                        div().flex_1().rounded_full().h(px(4.)).bg(wash()).child(
                            div()
                                .h_full()
                                .w(relative(fraction as f32))
                                .bg(accent())
                                .rounded_full(),
                        ),
                    )
                    .child(
                        note(format!("{}%", (fraction * 100.).floor() as u8)).text_size(px(11.)),
                    ),
            );
        }
        item = item.child(progress);
        let control = if self.state.pending() {
            let hint = tr("取消此任务", "Cancel this transfer");
            Button::new(("cancel-job", id as usize))
                .ghost()
                .small()
                .compact()
                .icon(icon("x", 15.))
                .accessibility_label(hint)
                .tooltip(hint)
                .disabled(self.state == State::Cancelling)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(job) = this
                        .queue
                        .rows
                        .iter_mut()
                        .find(|job| job.id == id && job.state.pending())
                    {
                        if let Some(action) = job.cancel() {
                            this.client.discard(&action);
                        } else {
                            this.client.cancel(id);
                        }
                        this.refresh_destinations(cx);
                        cx.notify();
                    }
                }))
                .into_any_element()
        } else if matches!(self.state, State::Interrupted | State::Failed(_))
            && self.action.is_some()
            && self.awaiting_scope.is_none()
        {
            let hint = tr("重试此任务", "Retry transfer");
            Button::new(("retry-job", id as usize))
                .ghost()
                .small()
                .compact()
                .icon(icon("refresh-cw", 15.))
                .accessibility_label(hint)
                .tooltip(hint)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(job) = this.queue.rows.iter_mut().find(|job| job.id == id) {
                        let client = &this.client;
                        let verified = this.queue.policy.is_some_and(|p| p.verified);
                        job.retry(&mut this.next, verified, |id, action| {
                            client.submit(id, action)
                        });
                        cx.notify();
                    }
                }))
                .into_any_element()
        } else {
            let glyph = match self.state {
                State::Saved(0) => "circle-check",
                State::Cancelled => "circle-slash",
                _ => "circle-alert",
            };
            icon(glyph, 16.).text_color(tint).into_any_element()
        };
        item.child(row().w(px(26.)).justify_center().child(control))
    }
}

impl Queue {
    pub(super) fn busy(&self) -> bool {
        self.rows.iter().any(|job| job.state.pending())
    }

    pub(super) fn closed(&mut self) {
        for job in &mut self.rows {
            if job.state == State::Cancelling {
                job.state = State::Cancelled;
                job.action = None;
            } else if job.state.pending() && job.state != State::Awaiting {
                job.state = State::Interrupted;
            }
        }
    }

    pub(super) fn suspend(&mut self) {
        self.closed();
        let scope = self
            .policy
            .take()
            .filter(|p| p.verified)
            .and_then(|p| p.resume_scope);
        for job in &mut self.rows {
            // Never replace the original scope on a second disconnect while
            // the first listing is still pending.
            if job.action.is_none() || job.awaiting_scope.is_some() {
                continue;
            }
            if scope.is_none() {
                job.stop_resume();
                continue;
            }
            job.awaiting_scope = scope;
            if job.state != State::Interrupted {
                continue;
            }
            job.reset_rate();
            job.state = if job.reconnects >= MAX_RECONNECTS {
                State::Failed(
                    tr(
                        "已达到自动续传次数上限，可手动重试。",
                        "Resume limit reached. Retry manually.",
                    )
                    .into(),
                )
            } else {
                State::Awaiting
            };
        }
    }

    pub(super) fn restore(
        &mut self,
        listed: bool,
        next: &mut u64,
        mut submit: impl FnMut(u64, Action) -> bool,
    ) {
        // A missing directory can still carry a valid handshake. A failed
        // request before negotiation tells us nothing about the next peer.
        let verified = self.policy.filter(|p| p.verified);
        if !listed && verified.is_none() {
            return;
        }
        let scope = verified.and_then(|p| p.resume_scope);
        for job in &mut self.rows {
            let Some(original) = job.awaiting_scope.take() else {
                continue;
            };
            if scope != Some(original) {
                job.stop_resume();
            } else if job.state == State::Awaiting {
                job.retry(next, true, &mut submit);
            }
        }
    }

    pub(super) fn push(&mut self, job: Transfer) {
        self.rows.push(job);
        self.scroll
            .scroll_to_item(self.rows.len() - 1, ScrollStrategy::Bottom);
    }

    pub(super) fn update(&mut self, event: Event) -> Option<Folder> {
        let id = match &event {
            Event::Policy {
                verified,
                resume_scope,
                direct,
                relay_limit,
                segment,
            } => {
                self.policy = Some(TransferPolicy {
                    verified: *verified,
                    resume_scope: *resume_scope,
                    direct: *direct,
                    relay_limit: *relay_limit,
                    segment: *segment,
                });
                return None;
            }
            Event::Started { id }
            | Event::Checking { id, .. }
            | Event::Retrying { id, .. }
            | Event::Interrupted { id }
            | Event::Rate { id, .. }
            | Event::Finished { id, .. }
            | Event::Progress { id, .. }
            | Event::Cancelled { id }
            | Event::Failed { id, .. } => *id,
            Event::Listed { .. } => return None,
        };
        let job = self
            .rows
            .iter_mut()
            .find(|job| job.id == id && job.state.pending())?;
        if job.state == State::Cancelling
            && !matches!(
                event,
                Event::Finished { .. }
                    | Event::Failed { .. }
                    | Event::Interrupted { .. }
                    | Event::Cancelled { .. }
            )
        {
            return None;
        }
        match event {
            Event::Started { .. } => {
                job.state = State::Running;
                job.started = true;
                job.reset_rate();
            }
            Event::Rate {
                bytes_per_second, ..
            } => job.limit = bytes_per_second,
            Event::Checking { active, .. } => {
                job.state = if active {
                    State::Checking
                } else {
                    State::Running
                };
                job.sample = None;
                job.rate = 0;
            }
            Event::Retrying { attempt, .. } => {
                job.state = State::Retrying(attempt);
                job.resuming = self.policy.is_some_and(|p| p.verified);
                job.reset_rate();
            }
            Event::Interrupted { .. } => {
                job.state = if job.state == State::Cancelling {
                    State::Cancelled
                } else {
                    State::Interrupted
                };
            }
            Event::Progress { done, total, .. } => {
                if matches!(job.state, State::Retrying(_)) {
                    job.state = State::Running;
                }
                job.progress(done, total, Instant::now());
            }
            Event::Finished { skipped, .. } => {
                job.verified = self.policy.is_some_and(|p| p.verified);
                job.state = State::Saved(skipped);
            }
            Event::Cancelled { .. } => job.state = State::Cancelled,
            Event::Failed { .. } if job.state == State::Cancelling => job.state = State::Cancelled,
            Event::Failed { reason, .. } => job.state = State::Failed(reason),
            _ => {}
        }
        if matches!(job.state, State::Saved(_) | State::Cancelled) {
            job.action = None;
        }
        // Completed top-level items are retained even on failure or cancellation.
        (!job.state.pending() && job.started && job.state != State::Interrupted)
            .then(|| job.dest.clone())
    }

    fn network_label(&self) -> String {
        let Some(policy) = self
            .policy
            .filter(|p| p.verified || !self.rows.iter().any(|job| job.awaiting_scope.is_some()))
        else {
            return tr("正在确认传输能力…", "Checking transfer support…").into();
        };
        let route = route(policy);
        if !policy.direct && policy.relay_limit == Some(0) {
            return route;
        }
        if !policy.verified {
            return format!(
                "{route} · {}",
                tr("兼容模式 · 不自动续传", "Legacy mode · no auto-resume")
            );
        }
        let limit = self
            .rows
            .iter()
            .find(|job| matches!(job.state, State::Running))
            .and_then(|job| job.limit);
        let mode = tr("智能限速", "Adaptive rate");
        let mut label = if let Some(rate) = limit {
            format!("{route} · {mode} {}/s", size(rate))
        } else {
            format!("{route} · SHA-256 · {mode}")
        };
        if policy.resume_scope.is_none() {
            label.push_str(tr(
                " · 断线后不自动续传",
                " · No auto-resume after disconnect",
            ));
        }
        label
    }

    pub(super) fn view(&self, w: &Window, cx: &Context<Manager>) -> Div {
        let pending = self.rows.iter().filter(|t| t.state.pending()).count();
        let label = self.network_label();
        let hint = match self.policy {
            Some(policy)
                if !policy.direct && policy.segment.is_some() && policy.relay_limit.is_none() =>
            {
                let help = tr(
                    "按中转服务器的单流上限自动分片，接收后校验并合成一个文件。",
                    "Files are split at the relay's stream limit and verified as a single file on receipt.",
                );
                format!("{label}\n{help}")
            }
            Some(policy) if !policy.direct && policy.relay_limit.is_some_and(|n| n > 0) => {
                let help = if policy.verified {
                    tr(
                        "整批超限时可分批发送或使用直连。更新两端可自动识别单流上限，仍须遵守服务器设置的整批上限。",
                        "Send smaller batches or connect directly. Updated peers detect the stream limit and respect any separate batch limit.",
                    )
                } else {
                    tr(
                        "文件超限时可使用直连。更新两端后才能续传和校验文件。",
                        "Use a direct connection for larger files. Update both devices for resume and integrity checks.",
                    )
                };
                format!("{label}\n{help}")
            }
            _ => label.clone(),
        };
        let title = row()
            .h(px(38.))
            .px_3()
            .flex_none()
            .child(icon("list-checks", 16.).text_color(shade(BLUE)))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("传输队列", "Transfers")),
            )
            .when(pending > 0, |r| {
                r.child(note(format!("{pending} {}", tr("项待完成", "pending"))))
            })
            .child(
                note(label)
                    .id("file-network")
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(px(12.))
                    .tooltip(move |w, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(hint.clone()).build(w, cx)
                    }),
            )
            .when(self.rows.len() > pending, |r| {
                r.child(
                    Button::new("clear-transfers")
                        .small()
                        .ghost()
                        .label(tr("清除已结束任务", "Clear finished"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.queue.rows.retain(|job| job.state.pending());
                            cx.notify();
                        })),
                )
            })
            .when(self.rows.is_empty(), |r| {
                r.child(note(tr(
                    "可将本机文件拖到右侧文件夹",
                    "Drop local files into a folder on the right",
                )))
            });
        let mut panel = panel_surface().overflow_hidden().child(title);
        if !self.rows.is_empty() {
            let limit = if w.viewport_size().height < px(640.) {
                2
            } else {
                3
            };
            let list = uniform_list(
                "transfer-list",
                self.rows.len(),
                cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                    range
                        .filter_map(|i| this.queue.rows.get(i).map(|item| item.render(cx)))
                        .collect::<Vec<_>>()
                }),
            )
            .size_full()
            .track_scroll(&self.scroll);
            panel = panel.child(
                div()
                    .relative()
                    .border_t_1()
                    .border_color(shade(LINE))
                    .h(px(46. * self.rows.len().min(limit) as f32 + 1.))
                    .child(list)
                    .child(Scrollbar::vertical(&self.scroll).id("transfer-scroll")),
            );
        }
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Action, Event, Folder, MAX_RECONNECTS, Queue, State, Transfer, TransferPolicy, route, tr,
    };
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn upload(id: u64) -> Transfer {
        Transfer::new(
            id,
            &Action::Upload {
                dir: vec!["Documents".into()],
                paths: vec![PathBuf::from("archive.zip")],
                token: [id as u8; 16].into(),
            },
        )
        .unwrap()
    }

    fn policy(verified: bool) -> Event {
        scoped_policy(verified, verified.then_some([42; 16]))
    }

    fn scoped_policy(verified: bool, resume_scope: Option<[u8; 16]>) -> Event {
        Event::Policy {
            direct: false,
            verified,
            resume_scope,
            relay_limit: Some(512 << 20),
            segment: Some(50 << 20),
        }
    }

    #[test]
    fn late_events_cannot_retarget_or_revive_jobs() {
        let dest = Folder::Remote(vec!["Documents".into()]);
        let mut q = Queue::default();
        q.push(upload(1));
        q.push(upload(2));
        q.update(Event::Started { id: 1 });
        q.rows[0].state = State::Cancelling;
        q.update(Event::Progress {
            id: 1,
            done: 10,
            total: Some(20),
        });
        assert!(q.rows[0].state == State::Cancelling);
        assert_eq!(q.update(Event::Cancelled { id: 1 }), Some(dest));
        assert_eq!(q.update(Event::Finished { id: 1, skipped: 0 }), None);
        assert!(q.rows[0].state == State::Cancelled);
        assert!(q.rows[1].state == State::Queued);
        q.closed();
        assert!(q.rows[0].state == State::Cancelled);
        assert!(q.rows[1].state == State::Interrupted);
    }

    #[test]
    fn rates_allow_an_unknown_size_and_ignore_zero_time() {
        let mut job = upload(4);
        let now = Instant::now();
        job.progress(0, None, now);
        job.progress(1024, None, now + Duration::from_millis(500));
        assert_eq!(job.rate, 2048);
        job.progress(2048, Some(2048), now + Duration::from_secs(1));
        assert_eq!(job.rate, 2048);
        assert_eq!(job.total, Some(2048));
        job.reset_rate();
        job.progress(1 << 30, None, now);
        job.progress((1 << 30) + 1024, None, now + Duration::from_millis(500));
        assert_eq!(job.rate, 2048);
    }

    #[test]
    fn only_unfinished_transfers_resume_with_original_tokens_and_new_job_ids() {
        let mut q = Queue::default();
        assert!(
            Transfer::new(
                1,
                &Action::Create {
                    dir: vec![],
                    name: "x".into()
                }
            )
            .is_none()
        );
        assert!(
            Transfer::new(
                1,
                &Action::Rename {
                    dir: vec![],
                    name: "x".into(),
                    new_name: "y".into()
                }
            )
            .is_none()
        );
        q.update(policy(true));
        for id in 1..=4 {
            q.push(upload(id));
        }
        q.push(
            Transfer::new(
                5,
                &Action::Download {
                    token: [5; 16].into(),
                    dir: vec!["Downloads".into()],
                    names: vec!["资料.txt".into()],
                    dest: "original".into(),
                },
            )
            .unwrap(),
        );
        q.update(Event::Finished { id: 1, skipped: 0 });
        q.rows[1].state = State::Cancelling;
        q.update(Event::Failed {
            id: 3,
            reason: "denied".into(),
        });
        q.update(Event::Started { id: 4 });
        q.update(Event::Interrupted { id: 4 });
        q.suspend();
        assert!(q.busy());
        assert!(q.rows[0].state == State::Saved(0));
        assert!(q.rows[0].action.is_none());
        assert!(q.rows[1].state == State::Cancelled);
        assert!(matches!(q.rows[2].state, State::Failed(_)));
        q.update(policy(true));
        let mut next = 5;
        q.restore(true, &mut next, |id, action| {
            match action {
                Action::Upload { dir, paths, token } => {
                    assert_eq!(id, 6);
                    assert_eq!(dir, ["Documents"]);
                    assert_eq!(paths, [PathBuf::from("archive.zip")]);
                    assert_eq!(token, [4; 16]);
                }
                Action::Download {
                    dir,
                    names,
                    dest,
                    token,
                } => {
                    assert_eq!(id, 7);
                    assert_eq!(dir, ["Downloads"]);
                    assert_eq!(dest, PathBuf::from("original"));
                    assert_eq!(names, ["资料.txt"]);
                    assert_eq!(token, [5; 16]);
                }
                _ => panic!("unexpected operation"),
            }
            true
        });
        assert_eq!(next, 7);
        q.restore(true, &mut next, |_, _| panic!("submitted twice"));
        q.update(Event::Finished { id: 4, skipped: 0 });
        assert!(q.rows[3].state == State::Queued);
        q.update(Event::Started { id: 6 });
        assert!(q.rows[3].resuming);
        q.update(Event::Checking {
            id: 6,
            active: true,
        });
        assert!(q.rows[3].state == State::Checking);
        q.update(Event::Checking {
            id: 6,
            active: false,
        });
        q.update(Event::Rate {
            id: 6,
            bytes_per_second: Some(1024),
        });
        assert!(q.network_label().contains("KiB/s"));
        q.update(Event::Retrying { id: 6, attempt: 1 });
        assert!(q.rows[3].state == State::Retrying(1));
        q.update(Event::Progress {
            id: 6,
            done: 100,
            total: Some(200),
        });
        assert!(q.rows[3].state == State::Running);
    }

    #[test]
    fn changed_or_missing_scope_blocks_running_queued_and_manual_retries() {
        let a = Some([1; 16]);
        let b = Some([2; 16]);
        for (before, after) in [(a, b), (a, None), (None, b), (None, None)] {
            let mut q = Queue::default();
            q.update(scoped_policy(true, before));
            for id in 1..=3 {
                q.push(upload(id));
            }
            q.update(Event::Started { id: 1 });
            q.update(Event::Failed {
                id: 3,
                reason: "denied".into(),
            });
            q.suspend();
            let mut next = 3;
            q.rows[2].retry(&mut next, true, |_, _| panic!("unconfirmed account"));
            q.update(scoped_policy(true, after));
            q.restore(true, &mut next, |_, _| panic!("cross-account replay"));
            for job in &mut q.rows {
                assert!(matches!(job.state, State::Failed(_)));
                assert!(job.action.is_none());
                job.retry(&mut next, true, |_, _| panic!("cross-account manual retry"));
            }
            assert_eq!(next, 3);
        }
    }

    #[test]
    fn failed_listing_waits_for_negotiation_and_preserves_original_scope() {
        for same_account in [true, false] {
            let mut q = Queue::default();
            q.update(policy(true));
            q.push(upload(1));
            q.suspend();
            let mut next = 1;
            let checking = q.network_label();
            q.update(policy(false)); // Initial policy before the first response.
            q.restore(false, &mut next, |_, _| panic!("no handshake"));
            assert_eq!(q.network_label(), checking);
            assert!(q.rows[0].state == State::Awaiting);
            assert_eq!(q.rows[0].reconnects, 0);
            q.suspend();
            let scope = if same_account { [42; 16] } else { [7; 16] };
            q.update(scoped_policy(true, Some(scope)));
            // A confirmed peer can return a directory error, e.g. if the
            // last browsed folder disappeared while disconnected.
            q.restore(false, &mut next, |_, _| {
                assert!(same_account);
                true
            });
            if same_account {
                assert!(q.rows[0].state == State::Queued);
                assert_eq!(q.rows[0].reconnects, 1);
            } else {
                assert!(matches!(q.rows[0].state, State::Failed(_)));
                assert!(q.rows[0].action.is_none());
            }
        }
    }

    #[test]
    fn cancellation_while_awaiting_returns_the_original_action_for_cleanup() {
        let mut q = Queue::default();
        q.update(policy(true));
        let action = Action::Download {
            dir: vec!["Downloads".into()],
            names: vec!["large.zip".into()],
            dest: "original".into(),
            token: [5; 16].into(),
        };
        q.push(Transfer::new(1, &action).unwrap());
        q.update(Event::Started { id: 1 });
        q.suspend();
        let Some(Action::Download { dest, token, .. }) = q.rows[0].cancel() else {
            panic!("missing cleanup action")
        };
        assert_eq!(dest, PathBuf::from("original"));
        assert_eq!(token, [5; 16]);
        q.update(policy(true));
        q.restore(true, &mut 1, |_, _| panic!("cancelled transfer"));
        assert!(q.rows[0].state == State::Cancelled);
        assert!(q.rows[0].action.is_none());
        assert!(!q.busy());
    }

    #[test]
    fn auto_resume_requires_both_grants_and_stops_at_the_budget() {
        for (old, new) in [(true, false), (false, true)] {
            let mut q = Queue::default();
            q.push(upload(1));
            q.update(policy(old));
            q.suspend();
            q.update(policy(new));
            q.restore(true, &mut 1, |_, _| panic!("legacy peer"));
            assert!(matches!(q.rows[0].state, State::Failed(_)));
        }
        let mut q = Queue::default();
        q.push(upload(1));
        let mut next = 1;
        q.update(policy(true));
        for _ in 0..MAX_RECONNECTS {
            q.suspend();
            q.update(policy(true));
            q.restore(true, &mut next, |_, _| true);
            assert!(q.rows[0].state == State::Queued);
        }
        q.suspend();
        q.update(policy(true));
        q.restore(true, &mut next, |_, _| panic!("unbounded retry"));
        assert!(matches!(q.rows[0].state, State::Failed(_)));
        q.rows[0].retry(
            &mut next,
            true,
            |_, action| matches!(action, Action::Upload {token,..} if token == [1;16]),
        );
        assert!(q.rows[0].state == State::Queued);
        assert_eq!(q.rows[0].reconnects, 0);
    }

    #[test]
    fn display_distinguishes_batch_limit_from_segment_size_and_direct_routes() {
        let mut p = TransferPolicy {
            verified: true,
            resume_scope: Some([42; 16]),
            direct: false,
            relay_limit: Some(512 << 20),
            segment: Some(50 << 20),
        };
        assert!(route(p).contains("512.0 MiB"));
        assert!(route(p).contains("50.0 MiB"));
        p.relay_limit = None;
        assert_eq!(
            route(p),
            format!(
                "{} · {} 50.0 MiB",
                tr("中转", "Relay"),
                tr("自动分片", "Auto segment")
            )
        );
        p.segment = Some(12_345);
        assert!(route(p).contains("12.1 KiB"));
        p.direct = true;
        assert_eq!(route(p), tr("直连", "Direct"));
        p.direct = false;
        p.relay_limit = Some(0);
        assert!(!route(p).contains("KiB"));
    }
}
