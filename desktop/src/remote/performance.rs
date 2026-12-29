//! Sample at link stats cadence, never on the frame thread. Receive FPS
//! follows the fastest stream; presentation and dimensions follow stream 0.
use super::*;
use airhand_link::{controller::CaptureClockSync, direct::controller::RouteStats};
use airhand_player::PlaybackStats;
use airhand_proto::{handshake::RoutePolicy, session::PathState};
use std::{collections::VecDeque, time::Instant};

const WINDOW: Duration = Duration::from_secs(30);
// Stats arrive once a second, with extra snapshots on media path changes.
const MAX_SAMPLES: usize = 64;

#[derive(Debug)]
pub(super) struct Sample {
    pub(super) fps: f32,
    pub(super) kbps: f32,
    pub(super) rtt_ms: Option<f32>,
    pub(super) jitter_ms: Option<f32>,
    pub(super) stall_pct: f32,
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) path: &'static str,
    pub(super) lan: bool,
    pub(super) route: RouteStats,
    pub(super) gpu: Option<bool>,
}

#[derive(Default)]
pub(super) struct Report {
    latest: Option<(Instant, Sample)>,
    history: VecDeque<(Instant, f32)>,
    streams: Vec<(u8, Option<Codec>, PlaybackStats)>,
    sync: Option<CaptureClockSync>,
}

fn measured(value: Option<f32>) -> Option<f32> {
    value.filter(|v| v.is_finite() && *v >= 0.)
}

fn latency(value: Option<f32>) -> String {
    measured(value).map_or_else(|| "—".into(), |n| format!("{n:.1} ms"))
}

fn ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |n| format!("{n:.1}"))
}

fn rate(s: &PlaybackStats) -> String {
    if s.presented > 0 {
        format!("{} {:.0} FPS", tr("呈现", "Presented"), s.fps)
    } else if s.queued > 0 {
        format!(
            "{} {} {}",
            tr("GL 入队", "GL queued"),
            s.queued,
            tr("帧", "frames")
        )
    } else if s.fallback > 0 {
        format!(
            "{} {} {}",
            tr("GPUI 提交", "GPUI submitted"),
            s.fallback,
            tr("帧", "frames")
        )
    } else {
        tr("呈现 —", "Presented —").into()
    }
}

fn strategy(route: &RouteStats) -> String {
    let policy = match route.policy {
        RoutePolicy::Auto => tr("自动选路", "Auto"),
        RoutePolicy::PreferDirect => tr("优先直连", "Prefer direct"),
        RoutePolicy::RelayOnly => tr("仅中转", "Relay only"),
    };
    let state = match route.state {
        PathState::Waiting => tr("等待直连", "Waiting for direct"),
        PathState::Punching => tr("正在打洞", "Punching"),
        PathState::PunchFailed => tr("打洞失败", "Punch failed"),
        PathState::HandshakeFailed => tr("握手失败", "Handshake failed"),
        PathState::Measuring => tr("正在测速", "Measuring"),
        PathState::RelayFaster => tr("中转更快", "Relay faster"),
        PathState::Direct | PathState::RelayOnly => return policy.into(),
        PathState::Lost => tr("直连已断开", "Direct lost"),
        PathState::NoAnswer => tr("对端未回应", "No answer"),
        PathState::Unavailable => tr("直连不可用", "Direct unavailable"),
        PathState::Standby => tr("直连备用", "Direct standby"),
        PathState::Unknown(_) => "—",
    };
    format!("{policy} · {state}")
}

fn metric(label: impl Into<SharedString>, value: String) -> Div {
    column().min_w_0().child(tools::section_label(label)).child(
        div()
            .text_size(px(14.))
            .line_height(px(20.))
            .font_weight(FontWeight::MEDIUM)
            .child(value),
    )
}

impl Report {
    fn record_rtt(&mut self, now: Instant, rtt_ms: Option<f32>) {
        while self
            .history
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= WINDOW)
        {
            self.history.pop_front();
        }
        if let Some(value) = measured(rtt_ms) {
            if self.history.len() == MAX_SAMPLES {
                self.history.pop_front();
            }
            self.history.push_back((now, value));
        }
    }

    pub(super) fn update(&mut self, media: Option<Arc<Media>>, sample: Sample) {
        let now = Instant::now();
        self.record_rtt(now, sample.rtt_ms);
        self.sync = media.as_ref().and_then(|m| m.clock_sync());
        self.streams.clear();
        if let Some(media) = media {
            for id in 0..MAX_STREAMS {
                if let Some((codec, playback)) = media.sample(id) {
                    tracing::debug!(
                        target: "airhand_performance",
                        stream = id, sample = ?playback, network = ?sample,
                        sync = ?self.sync, "playback interval"
                    );
                    self.streams.push((id, codec, playback));
                }
            }
        }
        self.latest = Some((now, sample));
    }

    fn sparkline(&self, now: Instant) -> Div {
        let peak = self.history.iter().map(|&(_, v)| v).fold(1., f32::max);
        // Position by elapsed time, not event index: path changes may emit
        // extra snapshots, and missing RTT samples must leave gaps.
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(36.))
            .overflow_hidden()
            .children(self.history.iter().map(|&(at, value)| {
                let age = now.duration_since(at).as_secs_f32() / WINDOW.as_secs_f32();
                div()
                    .absolute()
                    .right(relative(age))
                    .bottom(px(0.))
                    .w(px(4.))
                    .h(px(2. + 34. * (value / peak)))
                    .rounded(px(2.))
                    .bg(shade(BLUE).opacity(0.82))
            }))
    }

    pub(super) fn panel(&self, cx: &Context<Remote>) -> Div {
        let Some((now, s)) = &self.latest else {
            return column()
                .w_full()
                .child(tools::caption(tr("正在获取数据…", "Waiting for data…")));
        };
        let family = match s.route.family {
            Some(4) => "IPv4",
            Some(6) => "IPv6",
            _ => "—",
        };
        // LAN snapshots mirror session RTT into direct_ms; this is not an
        // independent probe and there is no relay selection strategy.
        let route = if s.lan {
            family.to_owned()
        } else {
            strategy(&s.route)
        };
        let resolution = if s.width == 0 || s.height == 0 {
            "—".into()
        } else {
            format!("{} × {}", s.width, s.height)
        };
        let surface = match s.gpu {
            Some(true) => tr("GPU 直显", "GPU direct"),
            Some(false) => tr("内存帧", "CPU frame"),
            None => "—",
        };
        let first = self.streams.first().filter(|(id, ..)| *id == 0);
        let codec = first
            .and_then(|(_, codec, _)| *codec)
            .map_or("—", video_quality::codec_name);
        let presentation = first.map_or_else(
            || tr("呈现 —", "Presented —").into(),
            |(_, _, stats)| rate(stats),
        );
        let multi = self.streams.len() > 1;
        column()
            .w_full()
            .flex_none()
            .gap(px(6.))
            .px(px(3.))
            .child(
                row()
                    .w_full()
                    .flex_none()
                    .rounded(px(9.))
                    .bg(shade(BLUE).opacity(0.07))
                    .px(px(10.))
                    .py(px(6.))
                    .child(
                        column()
                            .flex_none()
                            .child(tools::section_label(tr(
                                "往返时延 · 30 秒",
                                "RTT · last 30 s",
                            )))
                            .child(
                                div()
                                    .text_color(shade(BLUE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(22.))
                                    .line_height(px(28.))
                                    .child(latency(s.rtt_ms)),
                            ),
                    )
                    .child(self.sparkline(*now)),
            )
            .child(
                tools::grid(3)
                    .child(metric(tr("抖动", "Jitter"), latency(s.jitter_ms)))
                    .child(metric(
                        tr("媒体接收", "Media in"),
                        format!("{:.2} Mbps", s.kbps / 1000.),
                    ))
                    .child(metric(
                        tr("受损帧", "Impaired frames"),
                        format!("{:.1}%", s.stall_pct),
                    )),
            )
            .child(
                row()
                    .w_full()
                    .flex_none()
                    .child(
                        tools::section_label(s.path)
                            .text_color(shade(BLUE))
                            .bg(shade(BLUE).opacity(0.10))
                            .rounded(px(5.))
                            .px(px(7.))
                            .py(px(2.)),
                    )
                    .child(tools::section_label(route)),
            )
            .when(
                !s.lan && s.route.policy != RoutePolicy::RelayOnly,
                |panel| {
                    panel.child(
                        tools::grid(2)
                            .child(metric(
                                format!("{} · {family}", tr("直连探测", "Direct probe")),
                                latency(s.route.direct_ms),
                            ))
                            .child(metric(
                                tr("中转探测", "Relay probe"),
                                latency(s.route.relay_ms),
                            )),
                    )
                },
            )
            .child(tools::divider().mx_0())
            .child(
                row()
                    .w_full()
                    .flex_none()
                    .justify_between()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .child(format!(
                        "{} {:.0} FPS",
                        if multi {
                            tr("最高收帧", "Received (fastest)")
                        } else {
                            tr("接收", "Received")
                        },
                        s.fps
                    ))
                    .child(if multi {
                        format!("{} · {presentation}", tr("流 1", "Stream 1"))
                    } else {
                        presentation
                    }),
            )
            .child(tools::section_label(format!(
                "{resolution} · {codec} · {surface}"
            )))
            .child(
                tools::link(
                    cx,
                    "performance-details",
                    "activity",
                    tr("帧统计与对时", "Frame details & clock sync"),
                    false,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.dock.panel == Some(Panel::Performance) {
                        this.dock.panel = Some(Panel::FrameDetails);
                        window.focus(&this.focus, cx);
                        cx.notify();
                    }
                })),
            )
    }

    pub(super) fn details(&self, encoder: Option<&str>) -> Div {
        let mut panel = column().w_full().flex_none().gap(px(6.)).px(px(3.));
        if let Some(encoder) = encoder.filter(|s| !s.is_empty()) {
            panel = panel.child(tools::caption(format!(
                "{} · {encoder}",
                tr("流 1 编码器", "Stream 1 encoder")
            )));
        }
        let sync = self.sync.map_or_else(
            || "—".into(),
            |sync| {
                format!(
                    "±{:.1} ms   ·   {} {:.1} s",
                    sync.uncertainty.as_secs_f64() * 1000.,
                    tr("样本年龄", "Sample age"),
                    sync.sample_age.as_secs_f64(),
                )
            },
        );
        panel = panel.child(tools::caption(format!(
            "{} {sync}",
            tr("对时", "Clock sync")
        )));
        let compact = |name, value: String| {
            row()
                .min_w_0()
                .gap(px(5.))
                .child(tools::section_label(name))
                .child(div().text_size(px(12.)).child(value))
        };
        for (id, codec, s) in &self.streams {
            let timings = |label, mean, p95| {
                row()
                    .w_full()
                    .justify_between()
                    .child(tools::section_label(label))
                    .child(
                        div()
                            .text_size(px(12.))
                            .child(format!("{} / {}", ms(mean), ms(p95))),
                    )
            };
            let counts = [
                (tr("送解", "Submitted"), s.submitted),
                (tr("解码", "Decoded"), s.decoded),
                (tr("呈现", "Presented"), s.presented),
                (tr("GL 入队", "GL queued"), s.queued),
                (tr("GPUI 提交", "GPUI"), s.fallback),
                (tr("丢弃", "Dropped"), s.dropped),
                (tr("错误", "Errors"), s.errors),
                (tr("请求恢复", "Recovery"), s.recovery),
                (tr("关键帧", "Keyframes"), s.keyframes),
            ];
            panel = panel
                .child(tools::divider().mx_0())
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(format!("{} {} · {}", tr("流", "Stream"), id + 1, rate(s))),
                        )
                        .child(tools::section_label(
                            codec.map_or("—", video_quality::codec_name),
                        ))
                        .child(tools::section_label(tr(
                            "平均 / P95（ms）",
                            "Mean / P95 (ms)",
                        ))),
                )
                .child(timings(
                    tr("采集 → 呈现", "Capture → present"),
                    s.capture_mean_ms,
                    s.capture_p95_ms,
                ))
                .child(timings(
                    tr("接收 → 呈现", "Arrival → present"),
                    s.arrival_mean_ms,
                    s.arrival_p95_ms,
                ))
                .child(timings(
                    tr("解码前排队", "Decode queue"),
                    s.queue_ms,
                    s.queue_p95_ms,
                ))
                .child(
                    tools::grid(3)
                        .child(compact(tr("超时跳帧", "Late skips"), s.late.to_string()))
                        .child(compact(tr("解码", "Decode"), ms(s.decode_ms)))
                        .child(compact(tr("渲染", "Render"), ms(s.present_ms))),
                )
                .child(tools::section_label(tr(
                    "本周期帧统计",
                    "Frames this interval",
                )))
                .child(
                    tools::grid(3)
                        .gap_y(px(4.))
                        .children(counts.map(|(name, value)| compact(name, value.to_string()))),
                );
        }
        panel.child(tools::caption(tr(
            "呈现不含屏幕扫描。跨端时间按往返中点估算，未测得时显示 —。",
            "Present excludes scanout. Cross-device timing uses the RTT midpoint. — means unavailable.",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Duration, Instant, MAX_SAMPLES, PlaybackStats, Report, WINDOW, latency, ms, rate, tr,
    };

    #[test]
    fn rtt_history_expires_by_time_even_without_a_new_measurement() {
        let start = Instant::now();
        let mut report = Report::default();
        report.record_rtt(start, Some(12.));
        report.record_rtt(start + Duration::from_secs(3), Some(0.));
        report.record_rtt(start + Duration::from_secs(5), None);
        report.record_rtt(start + Duration::from_secs(6), Some(f32::NAN));
        assert_eq!(report.history.len(), 2);
        report.record_rtt(start + WINDOW, None);
        assert_eq!(report.history.len(), 1);
        assert_eq!(report.history[0].1, 0.);
        report.record_rtt(start + WINDOW + Duration::from_secs(3), None);
        assert!(report.history.is_empty());
    }

    #[test]
    fn route_change_bursts_cannot_grow_history_without_bound() {
        let start = Instant::now();
        let mut report = Report::default();
        for n in 0..=MAX_SAMPLES {
            report.record_rtt(start + Duration::from_millis(n as u64), Some(n as f32));
        }
        assert_eq!(report.history.len(), MAX_SAMPLES);
        assert_eq!(report.history.front().unwrap().1, 1.);
        assert_eq!(report.history.back().unwrap().1, MAX_SAMPLES as f32);
    }

    #[test]
    fn missing_latency_and_submissions_are_not_present_measurements() {
        assert_eq!(ms(None), "—");
        assert_eq!(latency(None), "—");
        assert_eq!(latency(Some(0.)), "0.0 ms");
        assert_eq!(latency(Some(f32::INFINITY)), "—");
        let mut stats = PlaybackStats::default();
        assert_eq!(rate(&stats), tr("呈现 —", "Presented —"));
        stats.fallback = 3;
        assert_eq!(
            rate(&stats),
            tr("GPUI 提交 3 帧", "GPUI submitted 3 frames")
        );
        stats.queued = 4;
        assert_eq!(rate(&stats), tr("GL 入队 4 帧", "GL queued 4 frames"));
        stats.presented = 12;
        stats.fps = 12.;
        assert_eq!(rate(&stats), tr("呈现 12 FPS", "Presented 12 FPS"));
    }
}
