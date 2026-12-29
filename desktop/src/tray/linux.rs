//! Linux: use the session bus, not a second GTK event loop.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_channel::Sender;
use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{Icon, MenuItem, OfflineReason, ToolTip, TrayMethods};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use super::{Event, Icons, Model, Row};

pub(super) struct Backend(watch::Sender<Arc<Model>>);

#[derive(Clone)]
struct Notifier {
    tx: Sender<Event>,
    icons: Arc<Icons<Icon>>,
    online: watch::Sender<bool>,
    model: Arc<Model>,
    layout_guard: bool,
}

impl Backend {
    pub(super) fn new(tx: Sender<Event>, model: Model) -> Result<Self> {
        let notifier = Notifier::new(tx.clone(), model)?;
        let (updates, rx) = watch::channel(notifier.model.clone());
        // Registration can entail several D-Bus round trips. Never block
        // GPUI on a missing session bus, watcher or panel.
        tokio::runtime::Handle::try_current()?.spawn(async move {
            if let Err(error) = notifier.run(rx).await {
                tracing::warn!(%error, "system tray unavailable");
                let _ = tx.send(Event::Unavailable).await;
            }
        });
        Ok(Self(updates))
    }

    pub(super) fn refresh(&mut self, model: Model) {
        let _ = self.0.send(Arc::new(model));
    }
}

impl Notifier {
    fn new(tx: Sender<Event>, model: Model) -> Result<Self> {
        let icons = Icons::load(|rgba| {
            let (width, height) = rgba.dimensions();
            let mut data = rgba.into_raw();
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.rotate_right(1); // RGBA -> network-order ARGB32
            }
            Ok(Icon {
                width: width.try_into()?,
                height: height.try_into()?,
                data,
            })
        })?;
        Ok(Self {
            tx,
            icons: Arc::new(icons),
            online: watch::channel(true).0,
            model: Arc::new(model),
            layout_guard: false,
        })
    }

    fn refresh(&mut self, model: Arc<Model>) {
        // ksni reuses item IDs on property-only changes. When an update or
        // code target changes without changing the row count, toggle a hidden
        // row to force a new layout and invalidate late D-Bus clicks.
        if self.model.rows.len() == model.rows.len()
            && self
                .model
                .rows
                .iter()
                .zip(&model.rows)
                .any(|(old, new)| old.target() != new.target())
        {
            self.layout_guard = !self.layout_guard;
        }
        self.model = model;
    }

    async fn run(mut self, mut rx: watch::Receiver<Arc<Model>>) -> Result<()> {
        // XDG autostart often runs *before* the panel. Retry only at login;
        // after registration ksni tracks the watcher via NameOwnerChanged.
        let online = self.online.subscribe();
        let handle = timeout(Duration::from_secs(12), async {
            let mut delay = Duration::from_millis(400);
            loop {
                if rx.has_changed().is_err() {
                    anyhow::bail!("tray closed");
                }
                self.model = rx.borrow_and_update().clone();
                match timeout(Duration::from_secs(3), self.clone().spawn()).await {
                    Ok(Ok(handle)) => return Ok::<_, anyhow::Error>(handle),
                    Ok(Err(error)) => tracing::debug!(%error, "tray not ready"),
                    Err(_) => tracing::debug!("tray registration timed out"),
                }
                sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(3));
            }
        })
        .await
        .context("tray registration grace expired")??;
        drop(self);
        let result = Self::monitor(&handle, rx, online).await;
        // Close even on a timeout: don't leave an untracked D-Bus object
        // that could reappear with a stale menu after the shell restarts.
        let _ = timeout(Duration::from_secs(1), handle.shutdown()).await;
        result
    }

    async fn monitor(
        handle: &ksni::Handle<Self>,
        mut rx: watch::Receiver<Arc<Model>>,
        mut online: watch::Receiver<bool>,
    ) -> Result<()> {
        loop {
            tokio::select! {
                changed = online.changed() => {
                    changed?;
                    if !*online.borrow_and_update() {
                        // Give a restarting shell time to re-register. A
                        // permanently absent tray must open a visible window.
                        timeout(Duration::from_secs(8), async {
                            loop {
                                drop(online.wait_for(|v| *v).await?);
                                // ksni signals online before completing
                                // registration. Wait for the same tray lock.
                                if handle.update(|tray| *tray.online.borrow()).await
                                    .context("status notifier stopped")?
                                {
                                    return Ok::<_, anyhow::Error>(());
                                }
                            }
                        }).await.context("system tray did not recover")??;
                    }
                }
                changed = rx.changed() => {
                    if changed.is_err() { break; }
                    let model = rx.borrow_and_update().clone();
                    timeout(Duration::from_secs(5), handle.update(|tray| tray.refresh(model)))
                        .await.context("tray update timed out")?
                        .context("status notifier stopped")?;
                }
            }
        }
        Ok(())
    }
}

impl ksni::Tray for Notifier {
    fn id(&self) -> String {
        "airhand".into()
    }

    fn title(&self) -> String {
        "Airhand".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![self.icons.get(self.model.online)]
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.title(),
            description: self.model.tooltip.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.tx.try_send(Event::Open);
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        tracing::debug!(?reason, "status notifier watcher offline");
        self.online.send_replace(false);
        true // allow re-registration if the shell restarts
    }

    fn watcher_online(&self) {
        self.online.send_replace(true);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu: Vec<_> = self.model.rows.iter().map(menu_item).collect();
        if self.layout_guard {
            menu.push(
                StandardItem {
                    enabled: false,
                    visible: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        menu
    }
}

#[cfg(test)]
#[test]
fn replacing_an_update_in_place_invalidates_old_menu_ids() {
    use airhand_updater::{Asset, Release};
    use ksni::Tray;
    let (tx, _rx) = async_channel::unbounded();
    let model = |hash| Model {
        online: false,
        tooltip: String::new(),
        rows: vec![Row::Button(
            "Update to v1.2.3".into(),
            Event::Install {
                expected: Release {
                    version: "1.2.3".into(),
                    prerelease: false,
                    page: String::new(),
                    asset: Asset {
                        sha256: Some([hash; 32]),
                        ..Default::default()
                    },
                },
                manual: false,
            },
        )],
    };
    let mut notifier = Notifier::new(tx, model(1)).unwrap();
    assert_eq!(notifier.menu().len(), 1);
    notifier.refresh(Arc::new(model(2)));
    let menu = notifier.menu();
    assert!(matches!(&menu[1], MenuItem::Standard(item) if !item.visible && !item.enabled));
    notifier.refresh(Arc::new(model(2)));
    assert_eq!(notifier.menu().len(), 2);
    notifier.refresh(Arc::new(model(3)));
    assert_eq!(notifier.menu().len(), 1);
}

#[cfg(test)]
#[test]
fn a_new_pin_invalidates_copy_ids_even_with_the_same_label_and_code() {
    use super::CopyCode;
    use airhand_host::config::ServerChoice;
    use ksni::Tray;
    let (tx, _rx) = async_channel::unbounded();
    let model = |pin: &str| Model {
        online: true,
        tooltip: String::new(),
        rows: vec![Row::Button(
            "a.example:443 · Copy control code 123 456".into(),
            Event::CopyCode(CopyCode {
                choice: ServerChoice::new("a.example:443", pin).unwrap(),
                expected: 123456,
            }),
        )],
    };
    let mut notifier = Notifier::new(tx, model("")).unwrap();
    assert_eq!(notifier.menu().len(), 1);
    notifier.refresh(Arc::new(model(&"ab".repeat(32))));
    assert_eq!(notifier.menu().len(), 2);
}

fn menu_item(row: &Row) -> MenuItem<Notifier> {
    let event = row.event();
    let enabled = event.is_some();
    let activate = Box::new(move |tray: &mut Notifier| {
        if let Some(event) = &event {
            let _ = tray.tx.try_send(event.clone());
        }
    });
    match row {
        Row::Separator => MenuItem::Separator,
        Row::Label(text) | Row::Button(text, _) => StandardItem {
            label: text.replace('_', "__"),
            enabled,
            activate,
            ..Default::default()
        }
        .into(),
        Row::Check(text, checked, _) => CheckmarkItem {
            label: text.replace('_', "__"),
            checked: *checked,
            enabled,
            activate,
            ..Default::default()
        }
        .into(),
    }
}

#[cfg(test)]
#[test]
fn notifier_exports_disabled_rows_and_reports_watcher_loss_without_a_bus() {
    use ksni::Tray;
    let (tx, rx) = async_channel::unbounded();
    let model = Model {
        online: false,
        tooltip: String::new(),
        rows: vec![
            Row::Label("Status".into()),
            Row::Check("Unavailable".into(), true, None),
        ],
    };
    let notifier = Notifier::new(tx, model).unwrap();
    let menu = notifier.menu();
    assert!(matches!(&menu[0], MenuItem::Standard(item) if !item.enabled));
    assert!(matches!(&menu[1], MenuItem::Checkmark(item) if item.checked && !item.enabled));
    assert!(notifier.watcher_offline(OfflineReason::No));
    assert!(!*notifier.online.borrow());
    notifier.watcher_online();
    assert!(*notifier.online.borrow());
    assert!(rx.try_recv().is_err());
}
