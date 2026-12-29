//! The worker owns the writable profile. Submit synchronously in UI event
//! order; dropping a window or its receipt cannot cancel an accepted edit.
use std::{collections::HashMap, sync::Arc};

use airhand_profile::Profile;
use anyhow::{Result, bail};
use async_channel::{Receiver, Sender, TrySendError};
use tokio::{sync::oneshot, task::JoinHandle};

use crate::controller::Controller;

type Acknowledge = Box<dyn FnOnce() + Send>;
type Edit = Box<dyn FnOnce(&mut Profile) -> Acknowledge + Send>;
type Started<T> = Vec<(String, Result<Arc<T>>)>;

pub(super) struct Update {
    pub profile: Profile,
    pub relays: Started<Controller>,
    pub acknowledge: Acknowledge,
}

/// Idle links are an allow-list, not a list of addresses from a device file.
/// The launch override (if any) supplies its own pin, even for a saved address.
fn links<T>(
    profile: &Profile,
    previous: &mut HashMap<(String, String), Arc<T>>,
    start: impl Fn(&Profile, &str) -> Result<Arc<T>>,
) -> Started<T> {
    let quick = (!profile.server.is_empty()).then_some((&profile.server, &profile.fingerprint));
    let saved = profile.relays.iter().filter(|relay| {
        relay.server != profile.server && profile.devices.iter().any(|d| d.server == relay.server)
    });
    let mut keep = HashMap::new();
    let mut links = Vec::new();
    for (server, pin) in quick
        .into_iter()
        .chain(saved.map(|r| (&r.server, &r.fingerprint)))
    {
        let key = (server.clone(), pin.clone());
        let link = previous
            .remove(&key)
            .map_or_else(|| start(profile, server), Ok);
        // A failed trust check must not displace other working links. Retry
        // that address on the next refresh; never fall back to an older pin.
        if let Ok(relay) = &link {
            keep.insert(key, relay.clone());
        }
        links.push((server.clone(), link));
    }
    *previous = keep;
    links
}

pub(super) struct Queue {
    edits: Sender<Edit>,
    worker: Option<JoinHandle<()>>,
}

impl Queue {
    pub fn start(
        mut profile: Profile,
        start_relay: fn(&Profile, &str) -> Result<Arc<Controller>>,
    ) -> (Self, Receiver<Update>) {
        // A different process can hold the profile lock indefinitely. Bound
        // the backlog without blocking GPUI or silently dropping a write.
        let (edits, jobs) = async_channel::bounded::<Edit>(128);
        let (publish, updates) = async_channel::unbounded();
        let worker = tokio::task::spawn_blocking(move || {
            let mut started = HashMap::new();
            while let Ok(edit) = jobs.recv_blocking() {
                let acknowledge = edit(&mut profile);
                // Link creation itself validates the store and may persist a
                // pin. Publish every link and its matching snapshot together.
                let relays = links(&profile, &mut started, start_relay);
                // Drain accepted writes even when the UI has already gone.
                let _ = publish.try_send(Update {
                    profile: profile.clone(),
                    relays,
                    acknowledge,
                });
            }
        });
        (
            Self {
                edits,
                worker: Some(worker),
            },
            updates,
        )
    }

    pub fn submit<T: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut Profile) -> Result<T> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<T>>> {
        let (reply, receipt) = oneshot::channel();
        let job: Edit = Box::new(move |profile| {
            let result = edit(profile);
            Box::new(move || {
                let _ = reply.send(result);
            })
        });
        match self.edits.try_send(job) {
            Ok(()) => Ok(receipt),
            Err(TrySendError::Full(_)) => bail!("too many pending profile edits; try again"),
            Err(TrySendError::Closed(_)) => bail!("profile worker stopped"),
        }
    }

    pub fn shutdown(&mut self) -> impl Future<Output = ()> + use<> {
        self.edits.close();
        let worker = self.worker.take();
        async move {
            if let Some(worker) = worker
                && let Err(error) = worker.await
            {
                tracing::warn!("profile worker stopped: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_profile::Device;
    use airhand_proto::handshake::RoutePolicy;

    fn no_network(_: &Profile, _: &str) -> Result<Arc<Controller>> {
        bail!("network disabled in persistence tests")
    }

    #[test]
    fn idle_links_only_follow_the_selection_and_configured_saved_devices() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = Profile::isolated(root.path().join("profile"), "launch:1").unwrap();
        let mut cache = HashMap::new();
        let start = |_: &Profile, server: &str| Ok(Arc::new(server.to_owned()));
        let first = links(&profile, &mut cache, start);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, "launch:1");

        for server in ["idle:1", "a:1", "b:1", "quick:1"] {
            profile.set_server(server, "").unwrap();
        }
        let device = |server: &str| Device {
            server: server.into(),
            code: "123456".into(),
            ..Default::default()
        };
        let local = Device {
            server: airhand_link::lan::NAMESPACE.into(),
            code: "10.0.0.2:4434".into(),
            ..Default::default()
        };
        profile
            .save_devices(vec![
                device("a:1"),
                device("b:1"),
                device("untrusted:1"),
                local,
            ])
            .unwrap();
        let active = links(&profile, &mut cache, start);
        assert_eq!(
            active.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(),
            ["quick:1", "a:1", "b:1"]
        );
        let session = active[1].1.as_ref().unwrap().clone();
        let b = active[2].1.as_ref().unwrap();
        profile.use_relay("b:1").unwrap();
        let switched = links(&profile, &mut cache, |_, _| {
            panic!("links should be reused")
        });
        assert_eq!(switched.len(), 2);
        assert!(Arc::ptr_eq(switched[0].1.as_ref().unwrap(), b));
        assert!(Arc::ptr_eq(switched[1].1.as_ref().unwrap(), &session));

        profile.set_server("a:1", &"ab".repeat(32)).unwrap();
        let blocked = links(&profile, &mut cache, |_, address| {
            assert_eq!(address, "a:1");
            bail!("trust store unavailable")
        });
        assert!(blocked[0].1.is_err());
        assert!(Arc::ptr_eq(blocked[1].1.as_ref().unwrap(), b));
        let retried = links(&profile, &mut cache, start);
        assert!(!Arc::ptr_eq(retried[0].1.as_ref().unwrap(), &session));
        assert!(Arc::ptr_eq(retried[1].1.as_ref().unwrap(), b));

        while let Some(relay) = profile.relays.last().cloned() {
            profile.edit_relay(Some(&relay), None).unwrap();
        }
        assert!(!profile.devices.is_empty());
        assert!(links(&profile, &mut cache, |_, _| panic!("no configured relays")).is_empty());
        assert!(cache.is_empty());
        assert_eq!(session.as_str(), "a:1");
    }

    #[tokio::test]
    async fn submitted_edits_are_fifo_even_if_the_first_receipt_is_dropped() {
        let root = tempfile::tempdir().unwrap();
        let open = || Profile::isolated(root.path().join("profile"), "127.0.0.1:4433").unwrap();
        let (mut queue, updates) = Queue::start(open(), no_network);
        let (entered, started) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let first = queue
            .submit(move |p| {
                entered.send(std::thread::current().id()).unwrap();
                wait.blocking_recv()?;
                p.set_default_route(RoutePolicy::PreferDirect)
            })
            .unwrap();
        drop(first);
        assert_ne!(started.await.unwrap(), std::thread::current().id());
        let mut second = queue
            .submit(|p| {
                let previous = p.route;
                p.set_default_route(RoutePolicy::RelayOnly)?;
                Ok(previous)
            })
            .unwrap();
        assert!(updates.try_recv().is_err());
        release.send(()).unwrap();

        let first = updates.recv().await.unwrap();
        assert_eq!(first.profile.route, RoutePolicy::PreferDirect);
        (first.acknowledge)();
        let next = updates.recv().await.unwrap();
        assert_eq!(next.profile.route, RoutePolicy::RelayOnly);
        assert!(matches!(
            second.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        (next.acknowledge)();
        assert_eq!(second.await.unwrap().unwrap(), RoutePolicy::PreferDirect);
        queue.shutdown().await;
        assert_eq!(open().route, RoutePolicy::RelayOnly);
    }

    #[tokio::test]
    async fn partial_failure_is_published_and_shutdown_drains_accepted_edits() {
        let root = tempfile::tempdir().unwrap();
        let open = || Profile::isolated(root.path().join("profile"), "127.0.0.1:4433").unwrap();
        let (mut queue, updates) = Queue::start(open(), no_network);
        let receipt = queue
            .submit(|p| {
                p.set_default_route(RoutePolicy::RelayOnly)?;
                p.set_server("invalid", "")
            })
            .unwrap();
        let update = updates.recv().await.unwrap();
        assert_eq!(update.profile.route, RoutePolicy::RelayOnly);
        (update.acknowledge)();
        assert!(receipt.await.unwrap().is_err());

        drop(updates);
        drop(
            queue
                .submit(|p| p.set_default_route(RoutePolicy::PreferDirect))
                .unwrap(),
        );
        queue.shutdown().await;
        assert!(queue.submit(Profile::refresh).is_err());
        assert_eq!(open().route, RoutePolicy::PreferDirect);
    }
}
