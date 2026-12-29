//! Wayland 桌面共享策略。门户凭证属于共享入口（中转地址或局域网）和配对公钥，不属于 IP、控制码或设备名称。
//! 和配对记录一起保存（权限 0600），不进 HostView、日志或控制端协议。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use airhand_link::secure::hex;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use super::{edit, lan::active_host, put_setting};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Portal,
    Remember,
    Wlr,
    Virtual,
    VirtualRemember,
}

impl Mode {
    pub fn virtual_monitor(self) -> bool {
        matches!(self, Self::Virtual | Self::VirtualRemember)
    }

    pub fn remembers(self) -> bool {
        matches!(self, Self::Remember | Self::VirtualRemember)
    }

    pub(super) fn read(doc: &DocumentMut) -> Self {
        match doc.get("wayland_mode").and_then(Item::as_str) {
            Some("remember") => Self::Remember,
            Some("wlr") => Self::Wlr,
            Some("virtual") => Self::Virtual,
            Some("virtualremember") => Self::VirtualRemember,
            _ => Self::Portal,
        }
    }

    pub(super) fn write(self, doc: &mut DocumentMut) {
        let name = match self {
            Self::Portal => "portal",
            Self::Remember => "remember",
            Self::Wlr => "wlr",
            Self::Virtual => "virtual",
            Self::VirtualRemember => "virtualremember",
        };
        put_setting(doc, "wayland_mode", value(name), || {
            tr!(
                "# Wayland：portal 每次询问（默认），remember 记住授权，virtual / virtualremember 虚拟屏，wlr 直接共享所有屏幕（无门户弹窗）\n",
                "# Wayland: portal (default) / remember, virtual / virtualremember for virtual monitors, wlr shares all outputs without prompting\n"
            )
        });
    }
}

static MODE: LazyLock<Mutex<Mode>> = LazyLock::new(|| Mutex::new(super::settings().wayland_mode));

pub fn current() -> Mode {
    *MODE.lock().unwrap()
}

/// Explicit consent in the foreground host's controlling terminal. A
/// temporary virtual compositor must not change the next desktop login.
pub(crate) fn allow_wlr_for_console() {
    *MODE.lock().unwrap() = Mode::Wlr;
}

pub fn set(mode: Mode) -> Result<()> {
    let mut current = MODE.lock().unwrap();
    if *current != mode {
        edit(|doc| {
            mode.write(doc);
            clear(doc);
            Ok(())
        })?;
        *current = mode;
    }
    Ok(())
}

const PHYSICAL: [&str; 3] = [
    "wayland_view_token",
    "wayland_cast_token",
    "wayland_desktop_token",
];
const VIRTUAL: [&str; 3] = [
    "wayland_virtual_view_token",
    "wayland_virtual_cast_token",
    "wayland_virtual_desktop_token",
];

fn fields() -> impl Iterator<Item = &'static str> {
    PHYSICAL.into_iter().chain(VIRTUAL)
}
type Slot = (String, String, &'static str);
static ACTIVE: LazyLock<Mutex<HashMap<Slot, u64>>> = LazyLock::new(Default::default);

// 切换模式时清除，重新打开也不能接受上一次弹窗的迟到答复。
fn clear(doc: &mut DocumentMut) {
    let clear_grants = |relay: &mut Table| {
        if let Some(peers) = relay
            .get_mut("paired")
            .and_then(Item::as_array_of_tables_mut)
        {
            for peer in peers.iter_mut() {
                for field in fields() {
                    peer.remove(field);
                }
            }
        }
    };
    if let Some(lan) = doc.get_mut("lan").and_then(Item::as_table_mut) {
        clear_grants(lan);
    }
    if let Some(relays) = doc["relays"].as_array_of_tables_mut() {
        for relay in relays.iter_mut() {
            clear_grants(relay);
        }
    }
    ACTIVE.lock().unwrap().clear();
}

fn matches(t: &Table, key: &str) -> bool {
    t.get("key")
        .and_then(Item::as_str)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(key))
}

fn valid(token: &&str) -> bool {
    !token.is_empty() && token.len() <= 4096 && !token.contains('\0')
}

pub(super) fn check_grants(peer: &Table) -> Result<()> {
    for field in fields() {
        if let Some(token) = peer.get(field) {
            ensure!(
                token.as_str().filter(valid).is_some(),
                "invalid Wayland grant"
            );
        }
    }
    Ok(())
}

/// A prompt from an old registration must not authorize a replacement.
pub(super) fn invalidate(server: &str) {
    ACTIVE.lock().unwrap().retain(|(s, _, _), _| s != server);
}

/// 配对码刷新时保留同一条记录中的授权，忘记控制端时也撤销在途请求。
pub(super) fn keep_grants(server: &str, mode: Mode, new: &mut ArrayOfTables) {
    if !mode.remembers() {
        invalidate(server);
        for peer in new.iter_mut() {
            for field in fields() {
                peer.remove(field);
            }
        }
        return;
    }
    ACTIVE
        .lock()
        .unwrap()
        .retain(|(s, key, _), _| s != server || new.iter().any(|t| matches(t, key)));
}

/// 令牌只能用一次。取出时就在配置锁内删除，Start 成功后仅最新请求能写回或撤销。
pub struct Grant {
    slot: Slot,
    id: u64,
    pub token: Option<String>,
}

impl Grant {
    pub fn take(
        server: &str,
        key: &[u8; 32],
        view_only: bool,
        desktop: bool,
        mode: Mode,
    ) -> Result<Option<Self>> {
        let mut result = None;
        edit(|doc| {
            if Mode::read(doc) == mode {
                result = Self::take_from(doc, server, key, view_only, desktop);
            }
            Ok(())
        })?;
        Ok(result)
    }

    fn take_from(
        doc: &mut DocumentMut,
        server: &str,
        key: &[u8; 32],
        view_only: bool,
        desktop: bool,
    ) -> Option<Self> {
        // 控制模式因没有 RemoteDesktop 降级到 ScreenCast 时也不能借用仅观看的授权。
        let fields = if Mode::read(doc).virtual_monitor() {
            VIRTUAL
        } else {
            PHYSICAL
        };
        let field = fields[if view_only {
            0
        } else if desktop {
            2
        } else {
            1
        }];
        let key = hex(key);
        let paired = entry(doc, server, &key)?;
        let token = paired
            .remove(field)
            .and_then(|v| v.as_str().filter(valid).map(str::to_owned));
        let slot = (server.to_owned(), key, field);
        let id = rand::random();
        ACTIVE.lock().unwrap().insert(slot.clone(), id);
        Some(Self { slot, id, token })
    }

    pub fn replace(&self, token: Option<&str>) -> Result<bool> {
        let mut changed = false;
        edit(|doc| {
            changed = self.replace_in(doc, token);
            Ok(())
        })?;
        Ok(changed)
    }

    fn replace_in(&self, doc: &mut DocumentMut, token: Option<&str>) -> bool {
        if Mode::read(doc).virtual_monitor() == VIRTUAL.contains(&self.slot.2)
            && ACTIVE.lock().unwrap().get(&self.slot) == Some(&self.id)
            && let Some(paired) = entry(doc, &self.slot.0, &self.slot.1)
        {
            let field = self.slot.2;
            // Some portals explicitly reissue the same opaque string. It
            // is the new Start response, not a replay of the consumed token.
            match token {
                Some(t) if valid(&t) => paired[field] = value(t),
                Some(_) => return false,
                None => {
                    paired.remove(field);
                }
            }
            return true;
        }
        false
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap();
        if active.get(&self.slot) == Some(&self.id) {
            active.remove(&self.slot);
        }
    }
}

fn entry<'a>(doc: &'a mut DocumentMut, server: &str, key: &str) -> Option<&'a mut Table> {
    if !Mode::read(doc).remembers() {
        return None;
    }
    active_host(doc, server)
        .ok()?
        .get_mut("paired")?
        .as_array_of_tables_mut()?
        .iter_mut()
        .find(|t| matches(t, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Paired, credentials::put_paired, parse, regenerate};

    #[test]
    fn wayland_mode_defaults_to_local_approval() {
        for text in ["", "wayland_mode = 'other'", "wayland_mode = true"] {
            assert_eq!(
                parse(&format!("relays = []\n{text}")).unwrap().wayland_mode,
                Mode::Portal
            );
        }
        for mode in [
            Mode::Remember,
            Mode::Wlr,
            Mode::Portal,
            Mode::Virtual,
            Mode::VirtualRemember,
        ] {
            let mut doc = regenerate(None).unwrap();
            mode.write(&mut doc);
            assert_eq!(parse(&doc.to_string()).unwrap().wayland_mode, mode);
            assert_eq!(
                Mode::read(&regenerate(Some(&doc.to_string())).unwrap()),
                mode
            );
        }
    }

    #[test]
    fn wayland_grants_are_single_use_scoped_and_revocable() {
        // File tests can also invalidate the one process-wide LAN epoch.
        let _guard = crate::config::tests::file_test();
        let mut doc = regenerate(Some(
            "[[relays]]\nserver = 'a:4433'\nfingerprint = ''\nenabled = true\n\
             [[relays]]\nserver = 'b:4433'\nfingerprint = ''\nenabled = true\n\
             [lan]\nenabled = true\n",
        ))
        .unwrap();
        let server = "a:4433";
        let other = "b:4433";
        let paired = [[1; 32], [2; 32]].map(|key| Paired {
            key: hex(&key),
            name: "same name".into(),
            since: 1234567890000,
        });
        put_paired(&mut doc, server, &paired).unwrap();
        put_paired(&mut doc, other, &paired).unwrap();
        let lan = airhand_link::lan::NAMESPACE;
        put_paired(&mut doc, lan, &paired).unwrap();
        let take_lan =
            |doc: &mut DocumentMut| Grant::take_from(doc, lan, &[1; 32], false, true).unwrap();
        let take = |doc: &mut DocumentMut| Grant::take_from(doc, server, &[1; 32], false, true);
        let take_other =
            |doc: &mut DocumentMut| Grant::take_from(doc, other, &[1; 32], false, true).unwrap();
        assert!(take(&mut doc).is_none());
        Mode::Remember.write(&mut doc);
        assert!(Grant::take_from(&mut doc, server, &[3; 32], false, true).is_none());
        assert!(Grant::take_from(&mut doc, "missing:4433", &[1; 32], false, true).is_none());
        let first = take(&mut doc).unwrap();
        first.replace_in(&mut doc, Some("one"));
        let direct = take_lan(&mut doc);
        assert!(direct.token.is_none());
        direct.replace_in(&mut doc, Some("direct"));
        let parallel = take_other(&mut doc);
        assert!(parallel.token.is_none());
        put_paired(&mut doc, server, &paired).unwrap();
        let mut doc = regenerate(Some(&doc.to_string())).unwrap();
        for (key, view, desktop) in [(2, false, true), (1, true, false), (1, false, false)] {
            let other = Grant::take_from(&mut doc, server, &[key; 32], view, desktop).unwrap();
            assert!(other.token.is_none());
        }
        let second = take(&mut doc).unwrap();
        assert_eq!(second.token.as_deref(), Some("one"));
        let concurrent = take(&mut doc).unwrap();
        assert!(concurrent.token.is_none());
        concurrent.replace_in(&mut doc, Some("two"));
        second.replace_in(&mut doc, Some("late"));
        first.replace_in(&mut doc, None);
        let latest = take(&mut doc).unwrap();
        assert_eq!(latest.token.as_deref(), Some("two"));
        latest.replace_in(&mut doc, Some("three"));
        latest.replace_in(&mut doc, None);
        let pending = take(&mut doc).unwrap();
        assert!(pending.token.is_none());
        put_paired(&mut doc, server, &[]).unwrap();
        put_paired(&mut doc, server, &paired).unwrap();
        pending.replace_in(&mut doc, Some("forgotten"));
        parallel.replace_in(&mut doc, Some("independent"));
        let independent = take_other(&mut doc);
        assert_eq!(independent.token.as_deref(), Some("independent"));
        independent.replace_in(&mut doc, Some("saved"));
        let fresh = take(&mut doc).unwrap();
        assert!(fresh.token.is_none());
        invalidate(server);
        fresh.replace_in(&mut doc, Some("removed"));
        let fresh = take(&mut doc).unwrap();
        assert!(fresh.token.is_none());
        fresh.replace_in(&mut doc, Some("clear"));
        let direct = take_lan(&mut doc);
        assert_eq!(direct.token.as_deref(), Some("direct"));
        direct.replace_in(&mut doc, Some("direct"));
        clear(&mut doc);
        direct.replace_in(&mut doc, Some("stale"));
        assert!(take_lan(&mut doc).token.is_none());
        fresh.replace_in(&mut doc, Some("stale"));
        independent.replace_in(&mut doc, Some("stale"));
        assert!(take(&mut doc).unwrap().token.is_none());
        assert!(take_other(&mut doc).token.is_none());
        let physical = take(&mut doc).unwrap();
        assert!(physical.replace_in(&mut doc, Some("physical")));
        Mode::VirtualRemember.write(&mut doc);
        let virtual_grant = take(&mut doc).unwrap();
        assert!(virtual_grant.token.is_none());
        assert!(!physical.replace_in(&mut doc, Some("wrong-source")));
        assert!(virtual_grant.replace_in(&mut doc, Some("virtual")));
        Mode::Remember.write(&mut doc);
        assert_eq!(take(&mut doc).unwrap().token.as_deref(), Some("physical"));
        Mode::VirtualRemember.write(&mut doc);
        let restored = take(&mut doc).unwrap();
        assert_eq!(restored.token.as_deref(), Some("virtual"));
        assert!(restored.replace_in(&mut doc, Some("virtual")));
        clear(&mut doc);
        assert!(!restored.replace_in(&mut doc, Some("late")));
    }
}
