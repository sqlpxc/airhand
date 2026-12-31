//! Console appearance is personal, even when the host is a system service.
//! Only the update policy belongs to the installation.

mod geometry;
mod store;
mod updates;
pub(crate) use geometry::{Geometries, WindowGeometry};
pub(crate) use store::Worker;

use airhand_host::{
    i18n::{self, Lang},
    theme::Theme,
};
use anyhow::{Result, anyhow};
use gpui_kit::component::{
    ActiveTheme, Disableable,
    input::{InputEvent, InputState},
    switch::Switch,
};
use gpui_kit::{prelude::*, *};
use serde::{Deserialize, Serialize};

use crate::input::mapping::Keymaps;
use crate::ui::{
    SavedSize, apply_theme, capsule, column, field, icon, note, row, section, segment, tr,
};
use crate::{remote::Toolbar, shell::Shell};
use std::sync::Arc;

pub(crate) struct Shortcuts(pub Arc<Keymaps>);
impl Global for Shortcuts {}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Appearance {
    language: Lang,
    theme: Theme,
    #[serde(default)]
    reduce_motion: bool,
}

impl Appearance {
    fn apply(self, cx: &mut App) {
        base::set_reduce_motion_preference(
            if self.reduce_motion {
                base::ReduceMotionPreference::Reduce
            } else {
                base::ReduceMotionPreference::System
            },
            cx,
        );
        let changed = i18n::set(self.language);
        component::set_locale(match self.language {
            Lang::Zh => "zh-CN",
            Lang::En => "en",
        });
        if changed && let Some(shell) = Shell::get(cx) {
            // The tray rebuilds localized menus on hub changes.
            shell.hub.send_modify(|_| {});
        }
        apply_theme(self.theme, cx);
    }
}

struct State {
    worker: Worker,
    appearance: Appearance,
    unsaved: bool,
    size: Option<SavedSize>,
    // 按设备记住的会话窗口几何（键为主机公钥）。
    geometries: Arc<Geometries>,
    generation: u64,
    resetting: bool,
    // Replace only the feedback task, never the already queued transaction.
    appearance_save: Option<Task<()>>,
    toolbar_save: Option<Task<()>>,
}

impl Global for State {}

impl Worker {
    pub fn init(self, cx: &mut App, ready: impl FnOnce(&mut App) + 'static) {
        let worker = self.clone();
        cx.on_app_quit(move |_| {
            let worker = worker.clone();
            // GPUI releases windows after calling the observers but before
            // polling their futures. Enqueue final sizes before closing.
            async move { worker.shutdown().await }
        })
        .detach();
        let load = self.submit(|paths| {
            (
                store::load_or_create(paths),
                store::load_size(paths),
                store::keymaps(paths),
                store::geometries(paths),
            )
        });
        cx.spawn(async move |cx| {
            let (saved, size, maps, windows) = load
                .await
                .unwrap_or_else(|e| {
                    (
                        Err(e.into()),
                        None,
                        Ok(Keymaps::default()),
                        Ok(Geometries::default()),
                    )
                });
            let unsaved = saved.is_err();
            let saved = saved.unwrap_or_else(|_| {
                tracing::warn!("could not open UI preferences");
                store::Settings::defaults()
            });
            cx.update(|cx| {
                cx.set_global(saved.toolbar);
                cx.set_global(Shortcuts(Arc::new(maps.unwrap_or_else(|_| {
                    tracing::warn!("could not open keyboard mappings");
                    Keymaps::default()
                }))));
                cx.set_global(State {
                    worker: self,
                    appearance: saved.appearance,
                    unsaved,
                    size,
                    // 损坏的几何文件不阻塞启动，与 keymaps 一致。
                    geometries: Arc::new(windows.unwrap_or_else(|_| {
                        tracing::warn!("could not open window geometries");
                        Geometries::default()
                    })),
                    generation: 0,
                    resetting: false,
                    appearance_save: None,
                    toolbar_save: None,
                });
                saved.appearance.apply(cx);
                ready(cx);
            });
        })
        .detach();
    }
}

pub fn generation(cx: &App) -> u64 {
    cx.global::<State>().generation
}

pub fn saved_size(cx: &App) -> Option<SavedSize> {
    cx.global::<State>().size
}

pub fn save_size(size: SavedSize, generation: u64, cx: &mut App) {
    let state = cx.global_mut::<State>();
    if state.resetting || state.generation != generation {
        return;
    }
    // Reopening from the tray need not wait for the disk transaction.
    state.size = Some(size);
    drop(state.worker.submit(move |paths| {
        if let Err(e) = store::save_size(paths, size) {
            tracing::warn!("could not save window size: {e:#}");
        }
    }));
}

pub fn save_toolbar(toolbar: Toolbar, cx: &mut App, failed: impl FnOnce(&mut App) + 'static) {
    let save = cx
        .global::<State>()
        .worker
        .submit(move |paths| store::edit(paths, |s| s.toolbar = toolbar));
    let feedback = cx.spawn(async move |cx| {
        if !matches!(save.await, Ok(Ok(()))) {
            cx.update(failed);
        }
    });
    cx.global_mut::<State>().toolbar_save = Some(feedback);
}

/// 按设备取记住的会话窗口几何；越屏位置由调用方回退居中。
pub fn geometry(host_key: Option<&str>, cx: &App) -> Option<WindowGeometry> {
    let geometry = cx
        .global::<State>()
        .geometries
        .devices
        .get(host_key?)
        .copied()?;
    geometry.valid().then_some(geometry)
}

/// 会话窗口关闭时记住其几何；重置中或非法几何直接丢弃。
pub fn save_geometry(host_key: &str, geometry: WindowGeometry, cx: &mut App) {
    let state = cx.global_mut::<State>();
    // 非有限浮点会让 serde_json 序列化失败，必须先挡掉。
    if state.resetting || !geometry.valid() {
        return;
    }
    let mut next = (*state.geometries).clone();
    // 与 Keymaps 相同的 128 台设备上限；已满时只更新已知设备。
    if !next.devices.contains_key(host_key) && next.devices.len() >= 128 {
        return;
    }
    next.devices.insert(host_key.to_owned(), geometry);
    state.geometries = Arc::new(next);
    let key = host_key.to_owned();
    drop(state.worker.submit(move |paths| {
        if let Err(e) = store::save_geometry(paths, &key, geometry) {
            tracing::warn!("could not save window geometry: {e:#}");
        }
    }));
}

/// 删除设备时同步清除其窗口几何记忆。
pub fn forget_geometry(host_key: &str, cx: &mut App) {
    let state = cx.global_mut::<State>();
    if !state.geometries.devices.contains_key(host_key) {
        return;
    }
    let mut next = (*state.geometries).clone();
    next.devices.remove(host_key);
    state.geometries = Arc::new(next);
    let key = host_key.to_owned();
    drop(state.worker.submit(move |paths| {
        if let Err(e) = store::forget_geometry(paths, &key) {
            tracing::warn!("could not forget window geometry: {e:#}");
        }
    }));
}

pub fn resetting(cx: &App) -> bool {
    cx.global::<State>().resetting
}

pub fn save_keymaps(before: Arc<Keymaps>, after: Keymaps, cx: &mut App) -> Task<Result<()>> {
    let save = cx.global::<State>().worker.submit(move |paths| {
        store::save_keymaps(paths, &before, &after)?;
        Ok::<_, anyhow::Error>(after)
    });
    cx.spawn(async move |cx| {
        let saved = save.await??;
        cx.update(|cx| cx.set_global(Shortcuts(Arc::new(saved))));
        Ok(())
    })
}

pub fn reset(cx: &mut App) -> Task<Result<()>> {
    let state = cx.global_mut::<State>();
    if state.resetting {
        return Task::ready(Err(anyhow!("appearance reset already in progress")));
    }
    // Do not accept edits based on pre-reset controls until the write resolves.
    state.resetting = true;
    let reset = state.worker.submit(store::reset);
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = reset.await.unwrap_or_else(|e| Err(e.into()));
        cx.update(|cx| {
            let state = cx.global_mut::<State>();
            state.resetting = false;
            let defaults = match result {
                Ok(defaults) => defaults,
                Err(e) => {
                    cx.refresh_windows();
                    return Err(e);
                }
            };
            state.generation += 1;
            state.appearance_save = None;
            state.toolbar_save = None;
            state.appearance = defaults.appearance;
            state.unsaved = false;
            state.size = None;
            state.geometries = Arc::new(Geometries::default());
            cx.set_global(defaults.toolbar);
            defaults.appearance.apply(cx);
            Ok(())
        })
    })
}

pub fn theme(cx: &App) -> Theme {
    cx.global::<State>().appearance.theme
}

pub struct Preferences {
    proxy: Entity<InputState>,
    editing_proxy: bool,
    _updates: Option<Task<()>>,
}

impl Preferences {
    pub fn new(w: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx: &mut Context<Self>| {
            // The system may have changed while only the tray was running.
            if theme(cx) == Theme::System {
                apply_theme(Theme::System, cx);
            }
            cx.observe_window_appearance(w, |_, _, cx| {
                if theme(cx) == Theme::System {
                    apply_theme(Theme::System, cx);
                }
            })
            .detach();
            let proxy = field("https://mirror.example.org/", "", w, cx);
            cx.subscribe(&proxy, |this, _, event: &InputEvent, cx| {
                if this.editing_proxy {
                    match event {
                        InputEvent::PressEnter { .. } => this.save_proxy(cx),
                        InputEvent::Change => cx.notify(),
                        _ => {}
                    }
                }
            })
            .detach();
            Self {
                proxy,
                editing_proxy: false,
                _updates: Self::watch_updates(cx),
            }
        })
    }

    fn change(edit: impl FnOnce(&mut Appearance), cx: &mut App) {
        let state = cx.global_mut::<State>();
        if state.resetting {
            return;
        }
        edit(&mut state.appearance);
        let next = state.appearance;
        let save = state
            .worker
            .submit(move |paths| store::edit(paths, |s| s.appearance = next));
        let feedback = cx.spawn(async move |cx| {
            let unsaved = !matches!(save.await, Ok(Ok(())));
            cx.update(|cx| {
                let state = cx.global_mut::<State>();
                if state.unsaved != unsaved {
                    state.unsaved = unsaved;
                    cx.refresh_windows();
                }
            });
        });
        cx.global_mut::<State>().appearance_save = Some(feedback);
        next.apply(cx);
    }

    fn general(&self, cx: &mut Context<Self>) -> Div {
        let appearance = cx.global::<State>().appearance;
        let mut languages = capsule();
        for (lang, name) in [(Lang::Zh, "简体中文"), (Lang::En, "English")] {
            languages = languages.child(
                segment(lang.code(), name, lang == appearance.language)
                    .disabled(resetting(cx))
                    .on_click(move |_, _, cx| Self::change(|a| a.language = lang, cx)),
            );
        }
        let mut themes = capsule();
        for (mode, symbol, name) in [
            (Theme::System, "monitor", tr("跟随系统", "System")),
            (Theme::Light, "sun", tr("浅色", "Light")),
            (Theme::Dark, "moon", tr("深色", "Dark")),
        ] {
            themes = themes.child(
                segment(mode.code(), name, appearance.theme == mode)
                    .icon(icon(symbol, 15.))
                    .disabled(resetting(cx))
                    .on_click(move |_, _, cx| Self::change(|a| a.theme = mode, cx)),
            );
        }
        let motion = tr("减少动态效果", "Reduce motion");
        section("sliders-horizontal", tr("基本设置", "Preferences"))
            .child(setting(tr("界面语言", "Language"), languages))
            .child(setting(tr("主题", "Theme"), themes))
            .child(setting(
                motion,
                Switch::new("reduce-motion")
                    .checked(appearance.reduce_motion)
                    .accessibility_label(motion)
                    .disabled(resetting(cx))
                    .on_change(|v, _, cx| Self::change(|a| a.reduce_motion = *v, cx)),
            ))
            .when(cx.global::<State>().unsaved, |s| {
                s.child(
                    note(tr(
                        "无法保存外观设置，更改仅本次有效。",
                        "Couldn’t save appearance. Changes apply until you quit.",
                    ))
                    .text_color(cx.theme().danger),
                )
            })
    }
}

impl Render for Preferences {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let updates = self.updates(cx);
        let general = self.general(cx).when(updates.is_none(), |card| {
            card.child(setting(
                tr("当前版本", "Current version"),
                note(concat!("Airhand v", env!("CARGO_PKG_VERSION"))),
            ))
        });
        column()
            .w_full()
            .flex_none()
            .gap_4()
            .child(general)
            .children(updates)
    }
}

fn setting(label: &'static str, choices: impl IntoElement) -> Div {
    row()
        .min_h(px(36.))
        .justify_between()
        .flex_wrap()
        .child(label)
        .child(choices)
}

fn confirm(
    window: &mut Window,
    cx: &mut Context<Preferences>,
    title: &str,
    detail: &str,
    accept: &'static str,
    action: impl FnOnce(&mut App) + 'static,
) {
    let answer = window.prompt(
        PromptLevel::Warning,
        title,
        Some(detail),
        &[
            PromptButton::cancel(tr("取消", "Cancel")),
            PromptButton::ok(accept),
        ],
        cx,
    );
    cx.spawn(async move |this, cx| {
        if matches!(answer.await, Ok(1)) {
            let _ = this.update(cx, |_, cx| action(cx));
        }
    })
    .detach();
}
