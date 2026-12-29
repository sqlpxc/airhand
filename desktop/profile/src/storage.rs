//! One atomically replaced file, separate from the executable and host config.
//! Serializing updates on a stable sidecar lock lets TOFU callbacks on other
//! threads (or another process) merge with settings edits, not undo them.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use airhand_link::net::{TrustStore, parse_fingerprint};
use airhand_link::secure::Identity;
use airhand_paths::{is_link, lock_directory, write_atomic, write_new};
use airhand_proto::handshake::RoutePolicy;
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::{DEFAULT_SERVER, DEFAULT_SERVER_FP, Device, MAX_RELAYS, Relay, address};

const FILE_NAME: &str = "profile.dat";
pub(super) const VERSION: u8 = 3;
pub(super) const MAX_BYTES: usize = 1024 * 1024;
// Trust outlives the editable list. Never evict an old certificate to make room.
const MAX_TRUSTED_RELAYS: usize = 128;
#[cfg(windows)]
const PROFILE_ENTROPY: &[u8] = b"airhand desktop profile v1";

/// Private on-disk credentials, not a UI snapshot or portable backup.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u8,
    pub relay_revision: u64,
    pub relays: Vec<Relay>,
    /// Canonical address of a listed relay, empty only when the list is empty.
    pub selected: String,
    // Accept the retired v3 key without writing it or using it as a preference.
    #[serde(default, rename = "sound", skip_serializing)]
    _discarded_sound: bool,
    pub route: RoutePolicy,
    #[serde(default, skip_serializing_if = "crate::SessionDefaults::is_default")]
    pub session_defaults: crate::SessionDefaults,
    #[serde(deserialize_with = "read_trust")]
    pub remembered: BTreeMap<String, [u8; 32]>,
    pub key: [u8; 32],
    pub devices: Vec<Device>,
}

/// BTreeMap's normal decoder silently lets the last duplicate certificate win.
fn read_trust<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, [u8; 32]>, D::Error> {
    struct Certificates;
    impl<'de> serde::de::Visitor<'de> for Certificates {
        type Value = BTreeMap<String, [u8; 32]>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a map of distinct relay certificates")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut trust = BTreeMap::new();
            while let Some((server, fp)) = map.next_entry()? {
                if trust.len() >= MAX_TRUSTED_RELAYS || trust.insert(server, fp).is_some() {
                    return Err(serde::de::Error::custom("invalid relay trust store"));
                }
            }
            Ok(trust)
        }
    }
    deserializer.deserialize_map(Certificates)
}

impl Drop for State {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl State {
    fn new() -> Result<Self> {
        let seed = Relay::new("", DEFAULT_SERVER, DEFAULT_SERVER_FP)?;
        let mut remembered = BTreeMap::new();
        if let Some(fp) = parse_fingerprint(&seed.fingerprint)? {
            remembered.insert(seed.server.clone(), fp);
        }
        Ok(Self {
            version: VERSION,
            relay_revision: 0,
            selected: seed.server.clone(),
            relays: vec![seed],
            _discarded_sound: false,
            route: RoutePolicy::Auto,
            session_defaults: Default::default(),
            remembered,
            key: *Identity::generate().private(),
            devices: Vec::new(),
        })
    }

    fn read(path: &Path) -> Result<Self> {
        let bytes = read_file(path, true)?;
        #[cfg(windows)]
        let bytes = Zeroizing::new(crate::dpapi::unprotect(&bytes, PROFILE_ENTROPY)?);
        Self::decode(&bytes)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        // Don't include parser diagnostics containing credentials in UI errors.
        let state: State =
            serde_json::from_slice(bytes).map_err(|_| anyhow!("invalid desktop profile"))?;
        state.validate()?;
        Ok(state)
    }

    fn encode(&self) -> Result<Zeroizing<Vec<u8>>> {
        self.validate()?;
        let bytes = Zeroizing::new(serde_json::to_vec(self)?);
        #[cfg(windows)]
        let bytes = Zeroizing::new(crate::dpapi::protect(&bytes, PROFILE_ENTROPY)?);
        ensure!(bytes.len() <= MAX_BYTES, "desktop profile too large");
        Ok(bytes)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == VERSION,
            "unsupported desktop profile version"
        );
        ensure!(self.key != [0; 32], "invalid controller identity");
        ensure!(self.relays.len() <= MAX_RELAYS, "too many relays");
        let mut seen = HashSet::new();
        for r in &self.relays {
            ensure!(
                Relay::new(&r.name, &r.server, &r.fingerprint)? == *r,
                "invalid saved relay"
            );
            ensure!(seen.insert(&r.server), "duplicate relay");
            if let Some(fp) = parse_fingerprint(&r.fingerprint)? {
                ensure!(
                    self.remembered.get(&r.server) == Some(&fp),
                    "inconsistent saved relay pin"
                );
            }
        }
        ensure!(
            seen.contains(&self.selected) || (self.relays.is_empty() && self.selected.is_empty()),
            "invalid relay selection"
        );
        ensure!(
            self.remembered.len() <= MAX_TRUSTED_RELAYS,
            "relay trust store full"
        );
        for server in self.remembered.keys() {
            ensure!(address(server)? == *server, "invalid trusted relay");
        }
        crate::validate_saved_devices(&self.devices)?;
        Ok(())
    }

    /// Don't begin first-use authentication if there's no room to save the
    /// result. Dropping an older relay to make space would also forget trust.
    pub(super) fn expected(&self, server: &str) -> Result<Option<[u8; 32]>> {
        let fp = self.remembered.get(server).copied();
        ensure!(
            fp.is_some() || self.remembered.len() < MAX_TRUSTED_RELAYS,
            "relay trust store full"
        );
        Ok(fp)
    }

    pub(super) fn check_relay_revision(&self, revision: u64) -> Result<()> {
        ensure!(
            self.relay_revision == revision,
            "another controller changed the relays; reload the profile"
        );
        Ok(())
    }
}

/// A dangling link is an invalid existing entry, never a new profile.
pub(super) fn entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn read_backup(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    read_file(path, false)
}

fn read_file(path: &Path, _private: bool) -> Result<Zeroizing<Vec<u8>>> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file() && !is_link(&meta), "expected a regular file");
    ensure!(meta.len() <= MAX_BYTES as u64, "file too large");
    // Do not follow a link swapped in after symlink_metadata or block on a pipe.
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.read(true).open(path)?;
    let opened = file.metadata()?;
    ensure!(
        opened.is_file() && !is_link(&opened),
        "expected a regular file"
    );
    #[cfg(unix)]
    if _private {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            opened.uid() == unsafe { libc::geteuid() } && opened.mode() & 0o077 == 0,
            "desktop profile must be owned by this user and private (0600)"
        );
    }
    ensure!(opened.len() == meta.len(), "file changed while opening");
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "file too large");
    ensure!(
        bytes.len() as u64 == opened.len(),
        "file changed while reading"
    );
    Ok(bytes)
}

// A long-lived LinkConfig must not turn trust disappearing from an otherwise
// well-formed file into first use. Relay edits advance the revision.
struct TrustHistory {
    revision: u64,
    certificates: BTreeMap<String, [u8; 32]>,
}

impl From<&State> for TrustHistory {
    fn from(state: &State) -> Self {
        Self {
            revision: state.relay_revision,
            certificates: state.remembered.clone(),
        }
    }
}

pub(super) struct Store {
    dir: PathBuf,
    identity: [u8; 32], // public key only
    observed: Mutex<TrustHistory>,
    trust_save_failed: AtomicBool,
}

impl Store {
    pub(super) fn open(dir: PathBuf) -> Result<(Self, State)> {
        let _guard = lock_directory(&dir)?;
        let path = dir.join(FILE_NAME);
        let state = if entry_exists(&path)? {
            State::read(&path)?
        } else {
            // First use must not clobber an external restore racing this write.
            let state = State::new()?;
            write_new(&path, &state.encode()?)?;
            state
        };
        let store = Self {
            dir,
            identity: *Identity::from_private(state.key).public(),
            observed: Mutex::new(TrustHistory::from(&state)),
            trust_save_failed: AtomicBool::new(false),
        };
        Ok((store, state))
    }

    // Keep the sidecar locked from the read through any subsequent save.
    // After first use a missing file is an error, not a new identity.
    fn locked_read(&self) -> Result<(File, State)> {
        let guard = lock_directory(&self.dir)?;
        let state = State::read(&self.dir.join(FILE_NAME))?;
        ensure!(
            Identity::from_private(state.key).public() == &self.identity,
            "controller identity changed"
        );
        let mut observed = self.observed.lock().unwrap();
        ensure!(
            state.relay_revision >= observed.revision,
            "saved relay settings rolled back"
        );
        for (server, fp) in &observed.certificates {
            // The other console can explicitly rotate a pin, then switch
            // relays again before we poll. It can never delete trust.
            ensure!(
                state.remembered.get(server).is_some_and(
                    |current| current == fp || state.relay_revision > observed.revision
                ),
                "saved relay trust changed unexpectedly"
            );
        }
        *observed = TrustHistory::from(&state);
        Ok((guard, state))
    }

    pub(super) fn snapshot(&self) -> Result<State> {
        let (_guard, state) = self.locked_read()?;
        Ok(state)
    }

    pub(super) fn edit<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let (_guard, mut state) = self.locked_read()?;
        let result = change(&mut state)?;
        self.commit(&state)?;
        Ok(result)
    }

    /// The list, selection and any newly verified pin form a single revision.
    /// Return the committed snapshot so publishing it cannot fail after a write.
    pub(super) fn edit_relays(
        &self,
        revision: u64,
        change: impl FnOnce(&mut State) -> Result<()>,
    ) -> Result<State> {
        let (_guard, mut state) = self.locked_read()?;
        state.check_relay_revision(revision)?;
        let relays = state.relays.clone();
        let selected = state.selected.clone();
        change(&mut state)?;
        if state.relays != relays || state.selected != selected {
            state.relay_revision = revision
                .checked_add(1)
                .context("relay revision exhausted")?;
            self.commit(&state)?;
        }
        Ok(state)
    }

    fn commit(&self, state: &State) -> Result<()> {
        write_atomic(&self.dir.join(FILE_NAME), &state.encode()?)?;
        *self.observed.lock().unwrap() = TrustHistory::from(state);
        Ok(())
    }

    pub(super) fn expected(&self, server: &str) -> Result<Option<[u8; 32]>> {
        self.expected_in(&self.snapshot()?, &address(server)?)
    }

    pub(super) fn expected_in(&self, state: &State, server: &str) -> Result<Option<[u8; 32]>> {
        ensure!(
            !self.trust_save_failed.load(Ordering::Acquire),
            "could not save relay trust; verify the relay and set its fingerprint"
        );
        state.expected(server)
    }
}

impl TrustStore for Store {
    fn load(&self, server: &str) -> Option<[u8; 32]> {
        // The trait has no error channel. Never interpret damaged/missing trust
        // as first use, including on reconnects through an existing LinkConfig.
        self.expected(server).unwrap_or(Some([0; 32]))
    }

    fn save(&self, server: &str, fp: [u8; 32]) {
        if let Err(e) = self.try_save(server, fp) {
            tracing::error!("could not save initial relay trust: {e}");
        }
    }

    fn try_save(&self, server: &str, fp: [u8; 32]) -> Result<()> {
        let saved = self
            .edit(|state| Ok(*state.remembered.entry(address(server)?).or_insert(fp)))
            .inspect_err(|_| self.trust_save_failed.store(true, Ordering::Release))?;
        ensure!(
            saved == fp,
            "another connection pinned a different certificate"
        );
        Ok(())
    }
}
