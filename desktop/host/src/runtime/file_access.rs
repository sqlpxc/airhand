//! Policy for dedicated file sessions. An open session watches for any
//! change, including a disable/re-enable cycle before its next poll.
use std::sync::{LazyLock, Mutex};

use tokio::sync::watch;

use crate::{config, status::StatusHub};

static ALLOWED: LazyLock<watch::Sender<bool>> =
    LazyLock::new(|| watch::Sender::new(config::settings().remote_files));

pub(super) fn allowed() -> bool {
    *ALLOWED.borrow()
}

pub(super) fn subscribe() -> watch::Receiver<bool> {
    ALLOWED.subscribe()
}

fn publish(policy: &watch::Sender<bool>, on: bool) {
    policy.send_if_modified(|old| {
        let changed = *old != on;
        *old = on;
        changed
    });
}

pub(crate) fn save_allowed(hub: &StatusHub, on: bool) {
    // Multiple local service clients may update the setting. Publish in
    // disk order, without blocking file readers while writing config.toml.
    static WRITER: Mutex<()> = Mutex::new(());
    let _writing = WRITER.lock().unwrap();
    match config::save_remote_files(on) {
        Ok(()) => publish(&ALLOWED, on),
        Err(error) => tracing::warn!("cannot save file manager permission: {error:#}"),
    }
    let value = allowed();
    hub.send_modify(|s| s.host.remote_files = Some(value));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggling_back_on_cannot_restore_an_existing_grant() {
        let policy = watch::Sender::new(true);
        let grant = policy.subscribe();
        publish(&policy, true);
        assert!(!grant.has_changed().unwrap());
        publish(&policy, false);
        assert!(!*policy.borrow());
        publish(&policy, true);
        assert!(grant.has_changed().unwrap());
        assert!(!policy.subscribe().has_changed().unwrap());
    }
}
