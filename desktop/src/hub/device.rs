use super::*;
use airhand_profile::ViewStyle;
use airhand_proto::handshake::ExtensionResolution;
use gpui_kit::component::ActiveTheme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Options {
    Video,
    Connection,
    Display,
    Control,
}

fn mode_icon(mode: ConnectionMode) -> &'static str {
    match mode {
        ConnectionMode::Control => "mouse-pointer",
        ConnectionMode::Watch => "eye",
        ConnectionMode::Files => "folder-open",
        ConnectionMode::Terminal => "square-terminal",
        ConnectionMode::Application => "app-window",
        ConnectionMode::Extend => "screen-share",
    }
}

fn mode_hint(mode: ConnectionMode) -> &'static str {
    match mode {
        ConnectionMode::Control => tr(
            "使用本机键盘和鼠标操作对方设备。",
            "Control the remote device with your mouse and keyboard.",
        ),
        ConnectionMode::Watch => tr(
            "只看画面和听声音，不发送键鼠操作。",
            "Watch and listen without sending input.",
        ),
        ConnectionMode::Files => tr(
            "浏览两台电脑上的文件并双向传输，无需共享屏幕。",
            "Browse and transfer files between computers without sharing the screen.",
        ),
        ConnectionMode::Terminal => tr(
            "打开远程命令行。可在同一窗口新建多个终端标签，断开后程序继续运行。",
            "Open remote shells in tabs, without streaming video. Programs keep running when you disconnect.",
        ),
        ConnectionMode::Application => tr(
            "选择对方 Windows 设备上的一个应用窗口。",
            "Choose an app window on a remote Windows computer.",
        ),
        ConnectionMode::Extend => tr(
            "将本机用作对方电脑的另一块屏幕。",
            "Use this device as an extra display for the remote computer.",
        ),
    }
}

/// Presets belong to the saved device. A monitor-derived or hand-entered size
/// belongs to this launch form, not to other devices or the manual form.
#[derive(Default)]
pub(super) enum ExtensionDraft {
    #[default]
    Preset,
    Local(Option<bool>),
    Custom {
        width: Entity<InputState>,
        height: Entity<InputState>,
        follow: bool,
    },
}

impl ExtensionDraft {
    pub(super) fn resolution(
        &self,
        preset: ExtensionSize,
        w: &Window,
        cx: &App,
    ) -> Option<ExtensionResolution> {
        let size = match self {
            Self::Preset => preset.resolution(),
            Self::Local(landscape) => {
                let screen = local_screen(w, cx)?;
                landscape.map_or(screen, |wide| launch::oriented(screen, wide))
            }
            Self::Custom {
                width,
                height,
                follow,
            } => {
                let size = launch::custom_size(&width.read(cx).value(), &height.read(cx).value())?;
                if *follow {
                    let screen = local_screen(w, cx)?;
                    launch::oriented(size, screen.width > screen.height)
                } else {
                    size
                }
            }
        };
        size.valid().then_some(size)
    }
}

pub(super) fn size_error() -> &'static str {
    tr(
        "请选择可用的扩展屏尺寸。宽高须为 320–8192 的整数，总像素不超过 8192 × 4320。",
        "Choose a valid display size. Each side must be 320–8192 whole pixels, with at most 8192 × 4320 pixels in total.",
    )
}

impl Hub {
    fn paste_target(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Quick || !w.is_window_active() {
            return;
        }
        // Only read text in response to the explicit paste action. Normalize
        // it for review; a clipboard item never initiates a connection.
        let target = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .and_then(|text| launch::manual_key(&self.profile(cx).server, &text));
        if let Some((_, code)) = target {
            self.code.update(cx, |s, cx| s.set_value(code, w, cx));
            self.notice = None;
            self.code_error = false;
        } else {
            self.notice = Some(
                tr(
                    "剪贴板中没有可用的局域网地址或控制码。",
                    "No usable LAN address or control code on the clipboard.",
                )
                .into(),
            );
        }
        cx.focus_view(&self.code, w);
        cx.notify();
    }

    pub(super) fn quick_page(&self, w: &Window, cx: &mut Context<Self>) -> Div {
        let title = heading(tr("快速连接", "Quick connect"));
        let local = self.lan_target(cx);
        let profile = self.profile(cx);
        let raw = self.code.read(cx).value();
        let known = launch::manual_key(&profile.server, &raw)
            .and_then(|(server, code)| launch::find_device(&profile.devices, server, &code));
        let mode = self.manual_mode;
        let quick_key = self.quick_key.clone();
        // Keep all six modes legible in a narrow window, including the
        // longer English labels and the selection check mark.
        let narrow = !self.collapsed && w.viewport_size().width < px(1020.);
        let mut modes = if cfg!(any(windows, target_os = "macos")) && narrow {
            div().grid().grid_cols(3)
        } else {
            row()
        }
        .w_full()
        .gap(px(10.));
        for option in ConnectionMode::ALL
            .into_iter()
            .filter(|mode| mode.offered(""))
        {
            let glyph = mode_icon(option);
            let selected = option == mode;
            let entry = column()
                .id(("mode", option as usize))
                .role(Role::Button)
                .aria_label(option.title())
                .aria_selected(selected)
                .focusable()
                .tab_stop(true)
                .focus_visible(|s| s.border_color(shade(BLUE)).bg(elevated()))
                .flex_1()
                .min_w_0()
                .relative()
                .gap_2()
                .py_3()
                .items_center()
                .justify_center()
                .rounded(px(10.))
                .border_1()
                .cursor_pointer()
                .border_color(shade(LINE))
                .bg(paper().opacity(0.54))
                .when(selected, |s| {
                    s.bg(shade(BLUE).opacity(0.09))
                        .border_color(shade(BLUE))
                        .text_color(shade(BLUE))
                        .child(
                            icon("circle-check", 14.)
                                .text_color(shade(BLUE))
                                .absolute()
                                .right(px(8.))
                                .top(px(8.)),
                        )
                })
                .when(!selected, |s| {
                    s.hover(|h| h.bg(elevated()).border_color(shade(BLUE).opacity(0.43)))
                })
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.manual_mode = option;
                    this.notice = None;
                    if option == ConnectionMode::Extend {
                        this.options = Options::Display;
                    } else if this.options == Options::Display || !option.has_video() {
                        this.options = Options::Connection;
                    }
                    cx.focus_view(&this.code, w);
                    cx.notify();
                }))
                .child(icon(glyph, 22.))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(option.title()),
                );
            modes = modes.child(entry);
        }
        let hint = if self.code_error
            && profile.server.is_empty()
            && airhand_proto::parse_code(&raw).is_some()
        {
            tr(
                "控制码需要中转服务器。请添加服务器，或改用对方的局域网 IP 地址。",
                "Control codes require a relay. Add a relay or enter the remote device’s LAN IP.",
            )
            .to_string()
        } else if self.code_error && local {
            tr(
                "请输入私有 IPv4、CGNAT IPv4 或 IPv6 ULA 地址，例如 100.101.102.103:4434 或 [fd00::20]:4434。",
                "Enter a private IPv4, CGNAT IPv4 or IPv6 ULA address, e.g. 100.101.102.103:4434 or [fd00::20]:4434.",
            )
            .to_string()
        } else if self.code_error {
            tr(
                "请输入完整的 6 位控制码或局域网 IP:端口。",
                "Enter the complete six-digit control code or a LAN IP:port.",
            )
            .to_string()
        } else if let Some(device) = known {
            let mut hint = format!("{}  ·  {}", tr("已保存", "Saved"), device.title());
            if matches!(mode, ConnectionMode::Control | ConnectionMode::Watch)
                && !device.session.is_empty()
            {
                hint.push_str(tr(
                    "  ·  使用此设备的会话偏好",
                    "  ·  Using device session overrides",
                ));
            }
            hint
        } else if local {
            format!(
                "{} {}",
                tr(
                    "请在对方的「共享本机」中开启局域网共享。首次连接需配对。默认端口：",
                    "Enable LAN sharing under Share this device on the host. Pair on first use. Default port:",
                ),
                lan::DEFAULT_PORT
            )
        } else {
            tr(
                "在对方的「共享本机」中查看控制码或 IP 地址。局域网直连无需中转服务器。",
                "Find the code or IP under Share this device. LAN connections need no relay.",
            )
            .to_string()
        };
        let connect = panel_surface()
            .p_5()
            .gap_4()
            .child(
                row()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(17.))
                            .child(if local {
                                tr("对方的局域网地址", "Remote LAN address")
                            } else {
                                tr("控制码或局域网地址", "Control code or LAN address")
                            }),
                    )
                    .child(
                        row()
                            .gap_1()
                            .child(icon("shield-check", 16.).text_color(color(0x088368, 0x64ddbd)))
                            .child(
                                note(tr("端到端加密", "End-to-end encrypted")).text_size(px(12.)),
                            ),
                    ),
            )
            .child(
                row()
                    .gap_3()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.code)
                                .large()
                                .h(px(44.))
                                .prefix(
                                    icon(if local { "network" } else { "keyboard" }, 20.)
                                        .text_color(shade(MUTED)),
                                )
                                .bg(elevated())
                                .cleanable(true),
                        ),
                    )
                    .child(
                        Button::new("paste-target")
                            .h(px(44.))
                            .icon(icon("clipboard-paste", 18.))
                            .accessibility_label(tr("粘贴地址或控制码", "Paste address or code"))
                            .tooltip(tr("粘贴地址或控制码", "Paste address or code"))
                            .on_click(cx.listener(|this, _, w, cx| this.paste_target(w, cx))),
                    )
                    .child(
                        Button::new("connect-code")
                            .primary()
                            .h(px(44.))
                            .min_w(px(132.))
                            .rounded(px(10.))
                            .label(tr("连接", "Connect"))
                            .icon(icon("arrow-up-right", 19.))
                            .disabled(self.launch_unavailable(cx))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if this.page == Page::Quick && this.quick_key == quick_key {
                                    this.launch(mode, w, cx);
                                }
                            })),
                    ),
            )
            .child(note(hint).when(self.code_error, |el| el.text_color(cx.theme().danger)))
            .child(div().h(px(1.)).bg(shade(LINE)))
            .child(
                row()
                    .flex_wrap()
                    .gap_3()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr("连接方式", "Session mode")),
                    )
                    .child(note(mode_hint(mode)).text_size(px(12.))),
            )
            .child(modes);
        column()
            .gap_4()
            .child(
                row()
                    .justify_between()
                    .flex_wrap()
                    .child(title)
                    .children(self.quick_relay(cx)),
            )
            .child(connect)
            .child(if mode == ConnectionMode::Files {
                section("network", tr("网络路径", "Network route"))
                    .child(self.route_options(self.manual_preferences, cx))
            } else {
                self.preference_panel(None, w, cx)
            })
    }

    fn actions(&self, cx: &mut Context<Self>) -> Div {
        let mut actions = row().w_full().flex_wrap().gap_2();
        let os = self.selected(cx).map_or("", |d| d.os.as_str());
        let mut first = true;
        for mode in ConnectionMode::ALL.into_iter().filter(|m| m.offered(os)) {
            let glyph = mode_icon(mode);
            let target = self.page.clone();
            actions = actions.child(
                Button::new(glyph)
                    .h(px(38.))
                    .rounded(px(10.))
                    .icon(icon(glyph, 17.))
                    .label(mode.title())
                    .disabled(self.launch_unavailable(cx))
                    .when(first, |b| b.primary())
                    .on_click(cx.listener(move |this, _, w, cx| {
                        // A queued click must not follow selection to another
                        // row (or to the manual form after a profile refresh).
                        if this.page == target {
                            this.launch(mode, w, cx);
                        }
                    })),
            );
            first = false;
        }
        actions
    }

    fn preference_panel(&self, device: Option<&Device>, w: &Window, cx: &mut Context<Self>) -> Div {
        let prefs = device.map_or(self.manual_preferences, |d| d.connection);
        let quality = device.map_or(self.manual_quality, |d| d.quality.unwrap_or_default());
        let mut tabs = capsule();
        let mut active = self.options;
        let control = device.is_some();
        let display = device.is_none_or(|d| ConnectionMode::Extend.offered(&d.os));
        if active == Options::Control && !control || active == Options::Display && !display {
            active = Options::Video;
        }
        for (tab, name) in [
            (Options::Video, tr("画面", "Video")),
            (Options::Connection, tr("网络与声音", "Network & audio")),
            (Options::Display, tr("扩展屏", "Display")),
            (Options::Control, tr("控制与隐私", "Controls")),
        ] {
            if tab == Options::Control && !control || tab == Options::Display && !display {
                continue;
            }
            tabs = tabs.child(
                segment(("preference", tab as usize), name, tab == active).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.options = tab;
                        this.bitrate_input = None;
                        cx.notify();
                    },
                )),
            );
        }
        let panel = match active {
            Options::Video => self
                .quality_options(quality, prefs.auto_resolution, cx)
                .when_some(device, |s, d| s.child(self.zoom(d.view_style, cx))),
            Options::Connection => self.connection_options(prefs, cx),
            Options::Display => self.display_options(prefs, w, cx),
            Options::Control => {
                self.control_options(device.expect("control tab requires a saved device"), cx)
            }
        };
        column()
            .gap_3()
            .child(
                row()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(17.))
                            .child(if device.is_some() {
                                tr("设备偏好", "Device preferences")
                            } else {
                                tr("连接偏好", "Connection preferences")
                            }),
                    )
                    .child(tabs),
            )
            .child(appear(panel, ("preferences", active as usize)))
    }

    fn quality_options(&self, quality: QualitySettings, auto: bool, cx: &mut Context<Self>) -> Div {
        let mut presets = row()
            .flex_wrap()
            .child(label(tr("画质预设", "Quality preset")));
        for preset in video_quality::Preset::ALL {
            presets = presets.child(
                choice(preset.title(), preset.matches(quality, auto)).on_click(cx.listener(
                    move |this, _, _, cx| this.edit_quality(QualityEdit::Preset(preset), cx),
                )),
            );
        }
        let mut codecs = row()
            .flex_wrap()
            .child(label(tr("视频编码", "Video codec")));
        for codec in video_quality::CODECS {
            if airhand_player::supported(codec) {
                codecs = codecs.child(
                    choice(video_quality::codec_name(codec), quality.codec == codec).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.edit_quality(QualityEdit::Codec(codec), cx)
                        }),
                    ),
                );
            }
        }
        let hint = if !airhand_player::supported(quality.codec) {
            tr(
                "当前设备没有所选解码器，本次连接将使用 H.264。",
                "This device lacks the selected decoder. The session will use H.264.",
            )
        } else {
            match quality.codec {
                airhand_proto::session::Codec::Riv => tr(
                    "无损桌面与视频混合，适合文字和窗口操作。视频层由双方协商。",
                    "Lossless desktop with a negotiated video layer for text and window movement.",
                ),
                airhand_proto::session::Codec::AV1High => tr(
                    "4:4:4 保留文字彩色边缘，使用软件解码，对处理器要求较高。",
                    "4:4:4 preserves colored text edges. Software decoding uses more CPU.",
                ),
                _ => tr(
                    "优先硬件解码。对方不支持所选格式时，回退到 H.264。",
                    "Prefers hardware decoding. Falls back to H.264 when the host lacks this codec.",
                ),
            }
        };
        let mut resolution = row().flex_wrap().child(label(tr("分辨率", "Resolution")));
        let selected = video_quality::Resolution {
            auto,
            cap: quality.max_short,
        };
        let mut listed = false;
        for (value, text) in selected.choices(quality, true) {
            listed |= value == selected;
            resolution = resolution.child(choice(text, value == selected).on_click(cx.listener(
                move |this, _, _, cx| this.edit_quality(QualityEdit::Resolution(value), cx),
            )));
        }
        let mut fps = row()
            .flex_wrap()
            .child(label(tr("帧率上限", "Frame rate cap")));
        for n in video_quality::FRAME_RATES {
            fps = fps.child(choice(format!("{n}"), quality.fps == n).on_click(
                cx.listener(move |this, _, _, cx| this.edit_quality(QualityEdit::Fps(n), cx)),
            ));
        }
        if !listed {
            resolution = resolution.child(note(format!("{}p", quality.max_short)));
        }
        if !video_quality::FRAME_RATES.contains(&quality.fps) {
            fps = fps.child(note(format!("{}", quality.fps)));
        }
        let size = match (auto, quality.max_short) {
            (true, 0) => tr("自动", "Auto").to_owned(),
            (true, cap) => format!("{} ≤ {cap}p", tr("自动", "Auto")),
            (false, 0) => tr("原始", "Native").to_owned(),
            (false, cap) => format!("{cap}p"),
        };
        let summary = format!(
            "{}   ·   {} FPS   ·   {} Mbps   ·   {}",
            size,
            quality.fps,
            video_quality::mbps(quality.bitrate_kbps),
            video_quality::codec_name(quality.codec)
        );
        let expanded = self.advanced || self.bitrate_input.is_some();
        panel_surface()
            .p_5()
            .gap_3()
            .child(presets)
            .child(
                row()
                    .flex_wrap()
                    .justify_between()
                    .child(
                        row()
                            .gap_2()
                            .child(icon("gauge", 16.).text_color(shade(MUTED)))
                            .child(note(summary)),
                    )
                    .child(
                        Button::new("advanced-video")
                            .ghost()
                            .compact()
                            .icon(icon(
                                if expanded {
                                    "chevron-up"
                                } else {
                                    "chevron-down"
                                },
                                16.,
                            ))
                            .label(tr("高级参数", "Advanced"))
                            .aria_expanded(expanded)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.advanced = !expanded;
                                this.bitrate_input = None;
                                cx.notify();
                            })),
                    ),
            )
            .when(expanded, |s| {
                s.child(appear(
                    column()
                        .gap_3()
                        .pt_3()
                        .border_t_1()
                        .border_color(shade(LINE))
                        .child(codecs)
                        .child(note(hint))
                        .child(resolution)
                        .child(note(tr(
                            "自动：适应窗口时按窗口大小调整单屏画面，不超过画质上限。",
                            "Auto adjusts a single desktop to the window in Fit mode, up to the quality cap.",
                        )))
                        .child(fps.child(note("FPS")))
                        .child(self.bitrate(quality.bitrate_kbps, cx)),
                    "advanced-video-in",
                ))
            })
            .child(
                switch_row(
                    tr("自适应码率", "Adaptive bitrate"),
                    tr(
                        "网络拥堵时降低码率，优先保持操作流畅。",
                        "Reduce bitrate when the network is congested to keep controls responsive.",
                    ),
                    quality.adaptive,
                    cx.listener(|this, on: &bool, _, cx| {
                        this.edit_quality(QualityEdit::Adaptive(*on), cx)
                    }),
                )
                .border_t_1()
                .border_color(shade(LINE))
                .pt_3(),
            )
    }

    fn bitrate(&self, kbps: u32, cx: &mut Context<Self>) -> Div {
        let mut row = row()
            .flex_wrap()
            .child(label(tr("视频码率", "Video bitrate")));
        if let Some(input) = &self.bitrate_input {
            let invalid = video_quality::parse_mbps(&input.read(cx).value()).is_none();
            return row
                .child(div().w(px(108.)).child(
                    Input::new(input).aria_label(tr("视频码率（Mbps）", "Video bitrate (Mbps)")),
                ))
                .child(
                    note(tr(
                        "0.5–100 Mbps，最多 3 位小数",
                        "0.5–100 Mbps, up to 3 decimal places",
                    ))
                    .when(invalid, |s| s.text_color(cx.theme().danger)),
                )
                .child(
                    Button::new("apply-bitrate")
                        .small()
                        .primary()
                        .label(tr("应用", "Apply"))
                        .disabled(invalid)
                        .on_click(cx.listener(|this, _, _, cx| this.apply_bitrate(cx))),
                )
                .child(
                    Button::new("cancel-bitrate")
                        .small()
                        .label(tr("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.bitrate_input = None;
                            cx.notify();
                        })),
                );
        }
        let rates = [4, 8, 16, 30, 60];
        for n in rates {
            row = row.child(
                choice(format!("{n} Mbps"), kbps == n * 1000).on_click(cx.listener(
                    move |this, _, _, cx| this.edit_quality(QualityEdit::Bitrate(n * 1000), cx),
                )),
            );
        }
        let value = video_quality::mbps(kbps);
        let custom = !rates.iter().any(|n| n * 1000 == kbps);
        let title = if custom {
            format!("{value} Mbps")
        } else {
            tr("自定义", "Custom").into()
        };
        row.child(
            choice(title, custom)
                .icon(icon("pencil", 13.))
                .on_click(cx.listener(move |this, _, w, cx| {
                    let input = field("Mbps", value.to_string(), w, cx);
                    cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
                        InputEvent::PressEnter { .. } => this.apply_bitrate(cx),
                        InputEvent::Change => cx.notify(),
                        _ => {}
                    })
                    .detach();
                    cx.focus_view(&input, w);
                    this.bitrate_input = Some(input);
                    cx.notify();
                })),
        )
    }

    fn apply_bitrate(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.bitrate_input else {
            return;
        };
        if let Some(kbps) = video_quality::parse_mbps(&input.read(cx).value()) {
            self.edit_quality(QualityEdit::Bitrate(kbps), cx);
        }
    }

    fn edit_preferences(
        &mut self,
        edit: impl FnOnce(&mut ConnectionPreferences) + Send + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.page == Page::Quick {
            edit(&mut self.manual_preferences);
            cx.notify();
            true
        } else {
            self.edit_device(move |d| edit(&mut d.connection), cx)
        }
    }

    pub(super) fn extension_draft(&self) -> &ExtensionDraft {
        if self.page == Page::Quick {
            &self.manual_extension
        } else {
            &self.device_extension
        }
    }

    fn set_extension_draft(&mut self, draft: ExtensionDraft, cx: &mut Context<Self>) {
        if self.page == Page::Quick {
            self.manual_extension = draft;
        } else {
            self.device_extension = draft;
        }
        self.notice = None;
        cx.notify();
    }

    fn custom_display(
        &mut self,
        size: ExtensionResolution,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let width = field("1920", size.width.to_string(), w, cx);
        let height = field("1080", size.height.to_string(), w, cx);
        for input in [&width, &height] {
            cx.subscribe(input, |_, _, _: &InputEvent, cx| cx.notify())
                .detach();
        }
        cx.focus_view(&width, w);
        self.set_extension_draft(
            ExtensionDraft::Custom {
                width,
                height,
                follow: false,
            },
            cx,
        );
    }

    fn orient_display(&mut self, landscape: Option<bool>, w: &mut Window, cx: &mut Context<Self>) {
        match self.extension_draft() {
            ExtensionDraft::Preset => (),
            ExtensionDraft::Local(_) => {
                self.set_extension_draft(ExtensionDraft::Local(landscape), cx)
            }
            ExtensionDraft::Custom { width, height, .. } => {
                let width = width.clone();
                let height = height.clone();
                if let Some(wide) = landscape {
                    let Some(size) =
                        launch::custom_size(&width.read(cx).value(), &height.read(cx).value())
                    else {
                        return;
                    };
                    let oriented = launch::oriented(size, wide);
                    width.update(cx, |s, cx| s.set_value(oriented.width.to_string(), w, cx));
                    height.update(cx, |s, cx| s.set_value(oriented.height.to_string(), w, cx));
                }
                self.set_extension_draft(
                    ExtensionDraft::Custom {
                        width,
                        height,
                        follow: landscape.is_none(),
                    },
                    cx,
                );
            }
        }
    }

    fn display_options(
        &self,
        prefs: ConnectionPreferences,
        w: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let draft = self.extension_draft();
        let size = draft.resolution(prefs.extension, w, cx);
        let mut resolution = row().flex_wrap().child(label(tr("常用尺寸", "Presets")));
        for size in [
            ExtensionSize::FullHd,
            ExtensionSize::QuadHd,
            ExtensionSize::UltraHd,
            ExtensionSize::Portrait,
        ] {
            let r = size.resolution();
            resolution = resolution.child(
                choice(
                    format!("{} × {}", r.width, r.height),
                    matches!(draft, ExtensionDraft::Preset) && prefs.extension == size,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.edit_preferences(move |p| p.extension = size, cx) {
                        this.set_extension_draft(ExtensionDraft::Preset, cx);
                    }
                })),
            );
        }
        let mut display = section("screen-share", tr("扩展屏", "Extended display"))
            .child(resolution)
            .child(
                row()
                    .id("display-source")
                    .flex_wrap()
                    .child(label(tr("本次尺寸", "This session")))
                    .child(
                        choice(
                            tr("本机屏幕", "Local screen"),
                            matches!(draft, ExtensionDraft::Local(_)),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_extension_draft(ExtensionDraft::Local(None), cx)
                        })),
                    )
                    .child(
                        choice(
                            tr("自定义", "Custom"),
                            matches!(draft, ExtensionDraft::Custom { .. }),
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if !matches!(this.extension_draft(), ExtensionDraft::Custom { .. }) {
                                this.custom_display(
                                    size.unwrap_or_else(|| prefs.extension.resolution()),
                                    w,
                                    cx,
                                );
                            }
                        })),
                    )
                    .children(size.map(|s| note(format!("{} × {} px", s.width, s.height)))),
            );
        if let ExtensionDraft::Custom { width, height, .. } = draft {
            display = display.child(
                row()
                    .flex_wrap()
                    .child(label(tr("宽 × 高", "Width × height")))
                    .child(div().w(px(100.)).child(Input::new(width)))
                    .child(note("×"))
                    .child(div().w(px(100.)).child(Input::new(height)))
                    .child(note("px")),
            );
        }
        if size.is_none() {
            display = display.child(note(size_error()).text_color(cx.theme().danger));
        } else if let Some(size) = size
            && size.width != size.height
            && !matches!(draft, ExtensionDraft::Preset)
        {
            let follow = matches!(
                draft,
                ExtensionDraft::Local(None) | ExtensionDraft::Custom { follow: true, .. }
            );
            let mut orientation = row().flex_wrap().child(label(tr("方向", "Orientation")));
            for (landscape, name) in [
                (None, tr("跟随本机", "Follow screen")),
                (Some(true), tr("横屏", "Landscape")),
                (Some(false), tr("竖屏", "Portrait")),
            ] {
                let active =
                    landscape.map_or(follow, |wide| !follow && wide == (size.width > size.height));
                orientation = orientation.child(choice(name, active).on_click(
                    cx.listener(move |this, _, w, cx| this.orient_display(landscape, w, cx)),
                ));
            }
            display = display.child(orientation);
        }
        let mut location = row().flex_wrap().child(label(tr("相对主屏", "Position")));
        for (value, text) in [
            (ExtensionPosition::Left, tr("左侧", "Left")),
            (ExtensionPosition::Right, tr("右侧", "Right")),
            (ExtensionPosition::Above, tr("上方", "Above")),
            (ExtensionPosition::Below, tr("下方", "Below")),
        ] {
            location = location.child(choice(text, prefs.position == value).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.edit_preferences(move |p| p.position = value, cx);
                },
            )));
        }
        display
            .child(location)
            .child(note(tr("本机屏幕和自定义尺寸不会覆盖常用尺寸。扩展屏不会更改对方主屏分辨率。",
                "Local and custom sizes do not replace the preset. Extending a display leaves the host’s main screen unchanged.")))
    }

    fn route_options(&self, prefs: ConnectionPreferences, cx: &mut Context<Self>) -> AnyElement {
        if self.lan_target(cx) {
            return note(tr(
                "局域网地址始终直连，不使用中转服务器或网络路径偏好。",
                "LAN addresses always connect directly, regardless of relay or route settings.",
            ))
            .into_any_element();
        }
        let mut routes = row()
            .id("device-route")
            .flex_wrap()
            .child(label(tr("网络路径", "Network route")));
        let defaults = std::iter::once((None, tr("跟随默认", "Default")));
        let options = network_routes().map(|(route, text)| (Some(route), text));
        for (value, text) in defaults.chain(options) {
            routes = routes.child(choice(text, prefs.route == value).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.edit_preferences(move |p| p.route = value, cx);
                },
            )));
        }
        routes.into_any_element()
    }

    fn connection_options(&self, prefs: ConnectionPreferences, cx: &mut Context<Self>) -> Div {
        let mut sound = row()
            .id("device-sound")
            .flex_wrap()
            .child(label(tr("本机声音", "Local audio")));
        for (value, text) in [(true, tr("播放", "Play")), (false, tr("静音", "Mute"))] {
            sound = sound.child(choice(text, prefs.sound == value).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.edit_preferences(move |p| p.sound = value, cx);
                },
            )));
        }
        section("network", tr("连接与声音", "Connection and audio"))
            .child(self.route_options(prefs, cx))
            .child(sound)
    }

    fn zoom(&self, style: Option<ViewStyle>, cx: &mut Context<Self>) -> Div {
        let mut options = row()
            .flex_wrap()
            .child(label(tr("画面缩放", "Display zoom")));
        for (value, text) in video_quality::display_modes() {
            let selected = style.unwrap_or_default() == value;
            options = options.child(choice(text, selected).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.edit_device(move |d| d.view_style = Some(value), cx);
                },
            )));
        }
        options
    }

    pub(super) fn save_alias(&mut self, cx: &mut Context<Self>) {
        let name = self.alias.read(cx).value().trim().to_owned();
        if name.chars().count() > 60 || name.chars().any(char::is_control) {
            self.notice = Some(
                tr(
                    "备注名最多 60 个字符，不能包含控制字符。",
                    "Use at most 60 characters without control characters.",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        if self.edit_device(
            move |d| d.alias = (!name.is_empty() && name != d.name).then_some(name),
            cx,
        ) {
            self.editing_alias = false;
        }
    }

    pub(super) fn detail(&self, d: &Device, w: &Window, cx: &mut Context<Self>) -> Div {
        let (color, status) = self.presence(d, cx);
        let identity = row()
            .gap_3()
            .flex_wrap()
            .child(dot(color))
            .child(note(status))
            .child(note(code_label(&d.code)))
            .when(!d.is_lan(), |r| {
                r.child(note(relay_label(self.profile(cx), &d.server)).truncate())
            })
            .when(d.alias.is_some() && !d.name.is_empty(), |r| {
                r.child(note(d.name.clone()).truncate())
            })
            .child(note(d.os.clone()).truncate());
        let mut title = row().w_full().gap_3();
        if self.editing_alias {
            title = title
                .child(div().flex_1().child(Input::new(&self.alias)))
                .child(
                    Button::new("save-alias")
                        .primary()
                        .label(tr("保存", "Save"))
                        .on_click(cx.listener(|this, _, _, cx| this.save_alias(cx))),
                )
                .child(
                    Button::new("cancel-alias")
                        .label(tr("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.editing_alias = false;
                            this.notice = None;
                            cx.notify();
                        })),
                );
        } else {
            let alias = d.alias.clone().unwrap_or_default();
            title = title.child(heading(d.title()).truncate()).child(
                Button::new("edit")
                    .ghost()
                    .icon(icon("pencil", 16.))
                    .accessibility_label(tr("修改备注名", "Edit device alias"))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.editing_alias = true;
                        this.alias
                            .update(cx, |state, cx| state.set_value(alias.clone(), w, cx));
                        cx.focus_view(&this.alias, w);
                        cx.notify();
                    })),
            );
        }
        let mut remove = row().flex_wrap().justify_end();
        if self.confirming_removal {
            remove = remove
                .child(note(tr(
                    "移除后将同时忘记此设备的身份和重连凭证。",
                    "Removing this device also forgets its identity and reconnect credentials.",
                )))
                .child(
                    Button::new("cancel-remove")
                        .label(tr("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming_removal = false;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("remove-now")
                        .danger()
                        .label(tr("确认移除", "Confirm removal"))
                        .disabled(self.launch_pending(cx))
                        .on_click(cx.listener(|this, _, w, cx| this.forget(w, cx))),
                );
        } else {
            remove = remove.child(
                Button::new("remove")
                    .ghost()
                    .icon(icon("trash", 16.))
                    .label(tr("移除设备", "Remove device"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirming_removal = true;
                        cx.notify();
                    })),
            );
        }
        let mut footer = column().flex_1().min_w_0().gap_1().child(
            note(if d.is_lan() {
                d.code.clone()
            } else {
                d.server.clone()
            })
            .truncate(),
        );
        if let Some(last) = airhand_profile::timestamp::from_unix_millis(d.last_used) {
            footer = footer.child(note(format!(
                "{} {}",
                tr("上次连接：", "Last connected:"),
                last
            )));
        }
        column().gap_4()
            .child(row().gap_3().child(device_badge(&d.os, shade(BLUE), 48.))
                .child(column().min_w_0().flex_1().gap_1().child(title).child(identity)))
            .child(panel_surface().p_4().gap_3().child(self.actions(cx))
                .child(note(tr(
                "设备偏好自动保存，下次连接时生效。本次扩展屏尺寸除外。",
                "Preferences are saved for the next connection, except session-only display sizes.",
            ))))
            .child(self.preference_panel(Some(d),w,cx))
            .children(self.power_panel(d, cx))
            .child(panel_surface().p_4().child(row().flex_wrap().gap_3().child(footer).child(remove)))
    }

    fn control_options(&self, d: &Device, cx: &mut Context<Self>) -> Div {
        let panel = column().gap_4().child(self.session_panel(Some(d), cx));
        if !ConnectionMode::Terminal.offered(&d.os) {
            return panel;
        }
        panel.child(self.host_options(d, cx))
    }

    fn host_options(&self, d: &Device, cx: &mut Context<Self>) -> Div {
        panel_surface()
            .p_5()
            .gap_3()
            .when(ConnectionMode::Extend.offered(&d.os), |section| {
                section.child(switch_row(
                    tr("连接时开启防窥", "Privacy on connect"),
                    tr(
                        "仅在远程控制时向支持的电脑请求隐藏本机画面。",
                        "Ask supported hosts to hide their screen during remote control.",
                    ),
                    d.auto_privacy,
                    cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.edit_device(move |d| d.auto_privacy = on, cx);
                    }),
                ))
            })
            .child(switch_row(
                tr("静音对方扬声器", "Mute host speakers"),
                tr(
                    "远程控制时静音对方的默认输出，不影响本机播放。",
                    "Mute the host during remote control without changing local playback.",
                ),
                d.auto_host_mute,
                cx.listener(|this, on: &bool, _, cx| {
                    let on = *on;
                    this.edit_device(move |d| d.auto_host_mute = on, cx);
                }),
            ))
            .child(switch_row(
                tr("互换 Ctrl 和 Command", "Swap Ctrl and Command"),
                tr(
                    "连接不同系统的电脑时沿用熟悉的快捷键。",
                    "Use familiar shortcuts across operating systems.",
                ),
                d.swap_ctrl_command,
                cx.listener(|this, on: &bool, _, cx| {
                    let on = *on;
                    this.edit_device(move |d| d.swap_ctrl_command = on, cx);
                }),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::{Device, Profile, change_device};

    #[test]
    fn delayed_device_edits_keep_prior_edits_and_never_follow_a_repair() {
        let root = tempfile::tempdir().unwrap();
        let open = || Profile::isolated(root.path().join("profile"), "127.0.0.1:4433").unwrap();
        let mut profile = open();
        let target = Device {
            server: profile.server.clone(),
            code: "123456".into(),
            host_key: Some("ab".repeat(32)),
            ..Default::default()
        };
        profile.save_devices(vec![target.clone()]).unwrap();
        change_device(&mut profile, &target, |list, i| {
            list[i].alias = Some("First edit".into());
        })
        .unwrap();
        profile
            .update_devices(|list| {
                let mut updated = list.to_vec();
                updated[0].resume = Some([9; 16]);
                updated
            })
            .unwrap();
        change_device(&mut profile, &target, |list, i| {
            list[i].swap_ctrl_command = true;
        })
        .unwrap();
        let saved = open().devices.remove(0);
        assert_eq!(saved.alias.as_deref(), Some("First edit"));
        assert!(saved.swap_ctrl_command);
        assert_eq!(saved.resume, Some([9; 16]));

        let mut other = open();
        other.save_devices(Vec::new()).unwrap();
        assert!(change_device(&mut profile, &target, |list, i| list[i].alias = None).is_err());
        profile.refresh().unwrap();
        let replacement = Device {
            host_key: Some("cd".repeat(32)),
            ..target.clone()
        };
        profile.save_devices(vec![replacement.clone()]).unwrap();
        assert!(change_device(&mut profile, &target, |list, _| list.clear()).is_err());
        assert_eq!(open().devices, [replacement]);
    }
}
