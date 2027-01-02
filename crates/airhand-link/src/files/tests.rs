//! 两个 [`Files`]（给的一方、取的一方）经真的 QUIC 连接说话：消息直接交给对方的 [`Files::handle`]，文件流走连接
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use airhand_proto::files::{FileEntry, FileError, FileKind, FileMsg, TransferFeatures, WINDOW};
use tokio::sync::mpsc;

use super::*;
use crate::lanes::Router;
use crate::tasks::OwnedTask;

struct ChanPeer(mpsc::UnboundedSender<FileMsg>);

impl Peer for ChanPeer {
    fn send(&self, msg: FileMsg) -> bool {
        self.0.send(msg).is_ok()
    }
}

/// 一对接好的 [`Files`]：`giver` 给、`taker` 取（反过来也行）。`limit`：中转的上限（这里没有直连，都算中转）
struct Pair {
    giver: Files,
    taker: Files,
    /// 取的一方收到的公告
    offers: mpsc::UnboundedReceiver<RemoteOffer>,
    fetches: Arc<Mutex<Vec<(u32, u64, u64)>>>,
    _tasks: Vec<OwnedTask<()>>,
    _conns: (quinn::Connection, quinn::Connection),
}

async fn pair(limit: Option<u64>) -> Pair {
    const SID: u64 = 42;
    let (a, b) = crate::tests::quic_pair().await;
    let (ra, ta) = Router::start(&a);
    let (rb, tb) = Router::start(&b);
    let (inbox_a, reg_a) = ra.register(SID);
    let (inbox_b, reg_b) = rb.register(SID);
    let (keys_a, keys_b) = crate::secure::FileKeys::test_pair();
    let (to_b, mut from_a) = mpsc::unbounded_channel();
    let (to_a, mut from_b) = mpsc::unbounded_channel();
    let (giver, ga) = Files::start(
        SID,
        Paths::new(a.clone()),
        keys_a,
        limit,
        ChanPeer(to_b),
        inbox_a.files,
    );
    let (taker, gb) = Files::start(
        SID,
        Paths::new(b.clone()),
        keys_b,
        limit,
        ChanPeer(to_a),
        inbox_b.files,
    );
    let (offers_tx, offers) = mpsc::unbounded_channel();
    let t = taker.clone();
    let pump_b = tokio::spawn(async move {
        while let Some(m) = from_a.recv().await {
            if let Some(o) = t.handle(m) {
                let _ = offers_tx.send(o);
            }
        }
    });
    let g = giver.clone();
    let fetches = Arc::new(Mutex::new(Vec::new()));
    let requests = fetches.clone();
    let pump_a = tokio::spawn(async move {
        while let Some(m) = from_b.recv().await {
            if let FileMsg::Fetch {
                fetch,
                offset,
                until,
                ..
            } = &m
            {
                requests.lock().unwrap().push((*fetch, *offset, *until));
            }
            g.handle(m);
        }
    });
    let keep = tokio::spawn(async move {
        let _keep = (reg_a, reg_b, ta, tb);
        std::future::pending::<()>().await
    });
    Pair {
        giver,
        taker,
        offers,
        fetches,
        _tasks: vec![
            ga,
            gb,
            OwnedTask(pump_a),
            OwnedTask(pump_b),
            OwnedTask(keep),
        ],
        _conns: (a, b),
    }
}

fn managers(pair: &Pair, batch: Option<u64>, verified: bool) -> (FileChannel, FileChannel) {
    for files in [&pair.giver, &pair.taker] {
        files.enable_manager_with_limit(batch);
        files.negotiate(verified.then_some(TransferFeatures {
            version: 1,
            stream: files.0.limit,
            batch,
            auto_segment: true,
            resume_scope: Some([1; 16]),
            stream_extensions: true,
        }));
    }
    (pair.giver.manager().unwrap(), pair.taker.manager().unwrap())
}

async fn manager_offer(channel: &mut FileChannel) -> RemoteOffer {
    loop {
        if let ManagerEvent::Offer(offer) =
            tokio::time::timeout(Duration::from_secs(5), channel.recv())
                .await
                .unwrap()
                .unwrap()
        {
            return offer;
        }
    }
}

fn file_paths(files: &Files) -> Paths {
    files
        .0
        .transport
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .paths
        .clone()
}

async fn attach_direct(files: &Files, connection: &quinn::Connection) -> OwnedTask<()> {
    let paths = file_paths(files);
    let stream = connection.open_uni().await.unwrap();
    OwnedTask(tokio::spawn(paths.attach(connection.clone(), stream)))
}

#[tokio::test]
async fn resumed_upload_rejects_new_children_before_announcing_them() {
    let tmp = Temp::new("manifest");
    let dir = tmp.0.join("root");
    let nested = dir.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("original"), b"old").unwrap();
    let pair = pair(None).await;
    let (sender, mut receiver) = managers(&pair, None, true);
    let manifest = std::sync::OnceLock::new();
    let send = || sender.offer_checked(std::slice::from_ref(&dir), &manifest, || true);
    let first = send().unwrap();
    let original = manager_offer(&mut receiver).await;
    drop(first);
    std::fs::write(nested.join("added"), b"new").unwrap();
    assert!(matches!(send(), Err(FileError::Changed)));
    // No replacement offer was published.
    assert!(original.is_current());
}

#[tokio::test]
async fn manager_segments_a_resumed_file_without_gaps_or_double_counting() {
    let temp = Temp::new("segments");
    let path = temp.0.join("large.bin");
    let cap = WINDOW + 11;
    let start = 77;
    let len = cap * 2 + start + 123;
    let bytes = content(len as usize, 3);
    std::fs::write(&path, &bytes).unwrap();
    let pair = pair(Some(cap)).await;
    let (sender, mut receiver) = managers(&pair, Some(len), true);
    let grant = sender.offer(&[path], || true).unwrap();
    let offer = manager_offer(&mut receiver).await;
    let mut file = offer.open(p(&["large.bin"]), len, None);
    file.seek(start);
    let got = read_all(&mut file).await.unwrap();
    assert!(got == bytes[start as usize..]);
    assert_eq!(
        *pair.fetches.lock().unwrap(),
        [
            (1, start, start + WINDOW),
            (2, start + cap, start + cap + WINDOW),
            (3, start + 2 * cap, len),
        ]
    );
    assert_eq!(grant.progress().bytes, len);
    assert_eq!(grant.progress().state, SendState::Sent);
    file.seek(cap * 2);
    assert!(read_all(&mut file).await.unwrap() == bytes[2 * cap as usize..]);
    assert_eq!(grant.progress().bytes, len);
}

#[tokio::test]
async fn file_manager_automatically_sizes_ranges_on_a_stream_only_relay() {
    let temp = Temp::new("auto-range");
    let path = temp.0.join("payload");
    for cap in [53, 1_003, 256 * 1024 + 37] {
        let len = cap * 2 + 1;
        let bytes = content(len as usize, 47);
        std::fs::write(&path, &bytes).unwrap();
        let pair = pair(Some(cap)).await;
        let (sender, mut receiver) = managers(&pair, None, true);
        assert_eq!(sender.policy().segment, Some(cap));
        assert_eq!(sender.policy().relay_limit, None);
        let _grant = sender.offer(std::slice::from_ref(&path), || true).unwrap();
        let remote = manager_offer(&mut receiver).await;
        let mut file = remote.open(p(&["payload"]), len, None);
        assert!(read_all(&mut file).await.unwrap() == bytes);
        assert_eq!(
            *pair.fetches.lock().unwrap(),
            [(1, 0, cap), (2, cap, 2 * cap), (3, 2 * cap, len)]
        );
    }
}

#[tokio::test]
async fn manager_limits_are_frozen_and_legacy_peers_keep_their_wire_layout() {
    let pair = pair(Some(1000)).await;
    let features = TransferFeatures {
        version: 1,
        stream: Some(1000),
        batch: None,
        auto_segment: false,
        resume_scope: None,
        stream_extensions: false,
    };
    pair.giver.enable_manager();
    pair.giver.negotiate(Some(features));
    let channel = pair.giver.manager().unwrap();
    assert!(channel.policy().verified);
    assert_eq!(channel.policy().segment, None);
    assert_eq!(channel.policy().relay_limit, Some(1000));
    pair.giver.negotiate(Some(TransferFeatures {
        auto_segment: true,
        ..features
    }));
    assert_eq!(channel.policy().segment, None);

    pair.taker.enable_manager_with_limit(Some(3000));
    pair.taker.negotiate(Some(TransferFeatures {
        batch: Some(3000),
        ..features
    }));
    let channel = pair.taker.manager().unwrap();
    assert_eq!(channel.policy().segment, Some(1000));
    assert_eq!(channel.policy().relay_limit, Some(3000));
}

#[tokio::test]
async fn only_extended_direct_peers_fetch_past_the_relay_boundary() {
    let tmp = Temp::new("direct-ranges");
    let path = tmp.0.join("data");
    let bytes = content(2_007, 31);
    std::fs::write(&path, &bytes).unwrap();
    for extended in [true, false] {
        let pair = pair(Some(1_000)).await;
        for files in [&pair.giver, &pair.taker] {
            files.enable_manager_with_limit(Some(2_000));
            files.negotiate(Some(TransferFeatures {
                version: 1,
                stream: Some(1_000),
                batch: Some(2_000),
                auto_segment: true,
                resume_scope: Some([1; 16]),
                stream_extensions: extended,
            }));
        }
        let sender = pair.giver.manager().unwrap();
        let mut receiver = pair.taker.manager().unwrap();
        let (a, b) = &pair._conns;
        let _send = attach_direct(&pair.giver, a).await;
        let _recv = attach_direct(&pair.taker, b).await;
        let _grant = sender.offer(std::slice::from_ref(&path), || true).unwrap();
        let offer = manager_offer(&mut receiver).await;
        let mut file = offer.open(p(&["data"]), bytes.len() as u64, None);
        assert_eq!(read_all(&mut file).await.unwrap(), bytes);
        let expected = if extended {
            vec![(1, 0, 2_007)]
        } else {
            vec![(1, 0, 1_000), (2, 1_000, 2_000), (3, 2_000, 2_007)]
        };
        assert_eq!(*pair.fetches.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn stale_direct_request_restarts_at_the_same_offset_and_obeys_relay_limits() {
    let tmp = Temp::new("direct-stale");
    let path = tmp.0.join("data");
    let bytes = content(2_084, 31);
    std::fs::write(&path, &bytes).unwrap();
    for batch in [None, Some(2_000)] {
        let pair = pair(Some(1_000)).await;
        let (sender, mut receiver) = managers(&pair, batch, true);
        // Only the receiver still believes a direct connection is usable.
        let b = &pair._conns.1;
        let _recv = attach_direct(&pair.taker, b).await;
        let grant = sender.offer(std::slice::from_ref(&path), || true).unwrap();
        let offer = manager_offer(&mut receiver).await;
        let mut file = offer.open(p(&["data"]), bytes.len() as u64, None);
        file.seek(77);
        let result = read_all(&mut file).await;
        let requests = pair.fetches.lock().unwrap();
        assert_eq!(requests[..2], [(1, 77, 2_084), (2, 77, 1_077)]);
        if batch.is_some() {
            assert_eq!(result, Err(FileError::TooLarge));
            assert_eq!(grant.progress().bytes, 0);
        } else {
            assert_eq!(result.unwrap(), bytes[77..]);
            assert_eq!(requests[2..], [(3, 1_077, 2_077), (4, 2_077, 2_084)]);
        }
    }
}

#[tokio::test]
async fn broken_direct_stream_resumes_by_relay_ranges_after_consumed_bytes() {
    let tmp = Temp::new("direct-break");
    let path = tmp.0.join("data");
    let bytes = content(2 * WINDOW as usize + 17, 31);
    std::fs::write(&path, &bytes).unwrap();
    let cap = WINDOW / 4;
    let pair = pair(Some(cap)).await;
    let (sender, mut receiver) = managers(&pair, None, true);
    let (a, b) = crate::tests::quic_pair().await;
    let _send = attach_direct(&pair.giver, &a).await;
    let _recv = attach_direct(&pair.taker, &b).await;
    let inbox = crate::lanes::Inbox::new();
    let _direct = OwnedTask(tokio::spawn(crate::lanes::accept_direct(
        b.clone(),
        pair.taker.0.session_id,
        inbox.feed.clone(),
        None,
    )));
    let _files = OwnedTask(tokio::spawn(fetch::accept(
        pair.taker.0.clone(),
        inbox.files,
    )));
    let grant = sender.offer(&[path], || true).unwrap();
    let offer = manager_offer(&mut receiver).await;
    let mut file = offer.open(p(&["data"]), bytes.len() as u64, None);
    let mut first = [0; 1_000];
    assert_eq!(file.read(&mut first).await.unwrap(), first.len());
    assert_eq!(first, &bytes[..first.len()]);
    // The initial credit cannot cover the whole file. Break the real QUIC
    // stream with data in flight, leaving the primary connection intact.
    b.close(0u32.into(), b"direct path lost");
    a.close(0u32.into(), b"direct path lost");
    let rest = read_all(&mut file).await.unwrap();
    assert!(rest == bytes[first.len()..]);
    assert_eq!(grant.progress().bytes, bytes.len() as u64);
    let requests = pair.fetches.lock().unwrap();
    assert_eq!(requests[0], (1, 0, WINDOW));
    assert!((first.len() as u64..=WINDOW).contains(&requests[1].1));
    for &(_, offset, until) in &requests[1..] {
        assert_eq!(until, (offset + cap).min(bytes.len() as u64));
    }
}

#[tokio::test]
async fn auto_segments_match_after_falling_back_from_direct_to_relay() {
    let tmp = Temp::new("auto-fallback");
    let path = tmp.0.join("data");
    let bytes = content(2_007, 31);
    std::fs::write(&path, &bytes).unwrap();
    let pair = pair(Some(1000)).await;
    let (sender, mut receiver) = managers(&pair, None, true);
    let paths = file_paths(&pair.giver);
    let connection = pair._conns.0.clone();
    let _mirror = paths.attach(connection.clone(), connection.open_uni().await.unwrap());
    assert!(sender.policy().direct);
    let _grant = sender.offer(&[path], || true).unwrap();
    let offer = manager_offer(&mut receiver).await;
    let mut file = offer.open(p(&["data"]), bytes.len() as u64, None);
    let mut first = [0; 1_000];
    assert_eq!(file.read(&mut first).await.unwrap(), first.len());
    paths.detach();
    assert!(!sender.policy().direct);
    assert_eq!(&first[..], &bytes[..1000]);
    assert_eq!(read_all(&mut file).await.unwrap(), bytes[1000..]);
}

#[tokio::test]
async fn manager_never_segments_when_disabled_or_over_the_batch_limit() {
    let temp = Temp::new("segments-policy");
    let small = temp.0.join("small");
    let big = temp.0.join("big");
    std::fs::write(&small, [0u8; 500]).unwrap();
    std::fs::write(&big, [1u8; 1501]).unwrap();
    for (stream, batch, verified) in [
        (1000, None, false),
        (1000, Some(3000), false),
        (0, Some(3000), true),
        (1000, Some(2000), true),
    ] {
        let pair = pair(Some(stream)).await;
        let (sender, mut receiver) = managers(&pair, batch, verified);
        let _grant = sender
            .offer(&[small.clone(), big.clone()], || true)
            .unwrap();
        let offer = manager_offer(&mut receiver).await;
        let mut file = offer.open(p(&["small"]), 500, None);
        file.seek(499);
        assert_eq!(read_all(&mut file).await, Err(FileError::TooLarge));
    }
}

#[tokio::test]
async fn manager_retries_a_busy_range_from_the_same_byte_with_a_new_id() {
    struct BusyOnce(LocalFs, std::sync::atomic::AtomicBool);
    impl Provider for BusyOnce {
        fn items(&self) -> Vec<FileEntry> {
            self.0.items()
        }
        fn read_dir(&self, path: &[String]) -> Result<Vec<FileEntry>, FileError> {
            self.0.read_dir(path)
        }
        fn open(
            &self,
            path: &[String],
            offset: u64,
        ) -> Result<(Box<dyn std::io::Read + Send>, FileEntry), FileError> {
            if offset == 1_000 && !self.1.swap(true, Ordering::Relaxed) {
                return Err(FileError::Busy);
            }
            self.0.open(path, offset)
        }
    }
    let temp = Temp::new("segments-retry");
    let path = temp.0.join("data");
    let data = content(1_901, 9);
    std::fs::write(&path, &data).unwrap();
    let pair = pair(Some(1_000)).await;
    let (_sender, mut receiver) = managers(&pair, Some(2_000), true);
    let provider = BusyOnce(LocalFs::new(&[path]), Default::default());
    pair.giver.offer(Arc::new(provider)).unwrap();
    let offer = manager_offer(&mut receiver).await;
    let mut file = offer.open(p(&["data"]), data.len() as u64, None);
    assert_eq!(read_all(&mut file).await.unwrap(), data);
    assert_eq!(
        *pair.fetches.lock().unwrap(),
        [(1, 0, 1_000), (2, 1_000, 1_901), (3, 1_000, 1_901)]
    );
}

#[tokio::test]
async fn manager_rechecks_the_relay_budget_after_a_direct_path_disconnects() {
    let temp = Temp::new("segments-direct");
    let path = temp.0.join("data");
    let payload = content(2_003, 31);
    std::fs::write(&path, &payload).unwrap();
    let pair = pair(Some(1_000)).await;
    let (sender, mut receiver) = managers(&pair, Some(2_000), true);
    let paths = file_paths(&pair.giver);
    // The real loopback QUIC connection can occupy either path slot.
    let connection = pair._conns.0.clone();
    let _mirror = paths.attach(connection.clone(), connection.open_uni().await.unwrap());
    let _grant = sender.offer(&[path], || true).unwrap();
    let offer = manager_offer(&mut receiver).await;
    let mut file = offer.open(p(&["data"]), payload.len() as u64, None);
    let mut first = [0; 1_000];
    assert_eq!(file.read(&mut first).await.unwrap(), first.len());
    assert_eq!(first, &payload[..1_000]);
    paths.detach();
    assert_eq!(read_all(&mut file).await, Err(FileError::TooLarge));
}

#[tokio::test]
#[ignore = "large QUIC loopback transfer for checking the default 50 MiB stream boundary"]
async fn manager_transports_more_than_fifty_mib() {
    let temp = Temp::new("segments-50");
    let path = temp.0.join("large.bin");
    let cap = 50 << 20;
    let len = cap + 900_007;
    let bytes = content(len as usize, 17);
    std::fs::write(&path, &bytes).unwrap();
    let pair = pair(Some(cap)).await;
    let (sender, mut receiver) = managers(&pair, None, true);
    let grant = sender.offer(&[path], || true).unwrap();
    let offer = manager_offer(&mut receiver).await;
    let mut file = offer.open(p(&["large.bin"]), len, None);
    let mut buf = [0; 98_997];
    while file.position() < len {
        let start = file.position() as usize;
        let n = tokio::time::timeout(Duration::from_secs(5), file.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0 && buf[..n] == bytes[start..start + n]);
    }
    assert_eq!(
        *pair.fetches.lock().unwrap(),
        [(1, 0, WINDOW), (2, cap, len)]
    );
    assert_eq!(grant.progress().bytes, len);
}

/// 临时目录（测试结束时删掉）
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "airhand-files-e2e-{name}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn p(s: &[&str]) -> Vec<String> {
    s.iter().map(|s| s.to_string()).collect()
}

/// 有点规律、又不是全一样的内容（错位了看得出来）
fn content(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1] ^ seed)
        .collect()
}

async fn read_all(f: &mut RemoteFile) -> Result<Vec<u8>, FileError> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 100_000];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), f.read(&mut buf))
            .await
            .expect("reading timed out")?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

async fn next_offer(pair: &mut Pair) -> RemoteOffer {
    tokio::time::timeout(Duration::from_secs(5), pair.offers.recv())
        .await
        .expect("no offer")
        .unwrap()
}

#[tokio::test]
async fn cross_session_copy_is_lazy_scoped_and_seekable() {
    let tmp = Temp::new("bridge");
    let root = tmp.0.join("folder");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let data = content(2 * WINDOW as usize + 91, 17);
    std::fs::write(root.join("sub/example"), &data).unwrap();
    let mut source = pair(None).await;
    let mut target = pair(Some(data.len() as u64)).await;
    source.giver.offer(Arc::new(LocalFs::new(&[root]))).unwrap();
    let old = next_offer(&mut source).await;
    let selection = source.taker.detach_copy(Some(old.clone())).unwrap();
    assert!(!old.is_current());
    assert_eq!(
        old.list(&p(&["folder"]), true).await,
        Err(FileError::Expired)
    );
    assert!(source.taker.forward_copy(selection.clone()).is_none());
    target.giver.set_paused(true);
    assert!(target.giver.forward_copy(selection.clone()).is_none());
    target.giver.set_paused(false);
    target.giver.forward_copy(selection).unwrap();
    let offered = next_offer(&mut target).await;
    offered.ready();
    let items = offered.list(&p(&["folder"]), true).await.unwrap();
    let file = items.iter().find(|e| e.name() == "example").unwrap();
    assert_eq!(file.path, p(&["sub", "example"]));
    assert_eq!(serve::serving(&source.giver.0), 0);
    assert_eq!(
        offered.list(&p(&["folder", ".."]), false).await,
        Err(FileError::Invalid)
    );
    let open = || offered.open(p(&["folder", "sub", "example"]), file.size, file.mtime);
    let mut stream = open();
    stream.seek(33);
    assert_eq!(read_all(&mut stream).await.unwrap(), data[33..]);
    source.taker.set_paused(true);
    source.taker.set_paused(false);
    assert!(read_all(&mut open()).await.is_err());
}

#[tokio::test]
async fn cross_session_copy_respects_both_relay_limits_and_refuses_images() {
    let tmp = Temp::new("bridge-limits");
    let file = tmp.0.join("document");
    std::fs::write(&file, b"hello").unwrap();
    for (src, dst) in [(Some(4), None), (None, Some(4))] {
        let mut a = pair(src).await;
        let mut b = pair(dst).await;
        a.giver
            .offer(Arc::new(LocalFs::new(std::slice::from_ref(&file))));
        let original = next_offer(&mut a).await;
        let copy = a.taker.detach_copy(Some(original)).unwrap();
        b.giver.forward_copy(copy).unwrap();
        let offered = next_offer(&mut b).await;
        let mut reader = offered.open(p(&["document"]), 5, None);
        assert!(read_all(&mut reader).await.is_err());
        a.giver.offer_image(bytes::Bytes::from_static(b"png"));
        let image = next_offer(&mut a).await;
        assert!(a.taker.detach_copy(Some(image)).is_none());
        assert!(a.taker.paused());
    }
}

#[tokio::test]
async fn handoff_revokes_buffered_readers_and_binds_source_metadata() {
    let tmp = Temp::new("handoff");
    let path = tmp.0.join("document");
    std::fs::write(&path, b"original").unwrap();
    let mut a = pair(None).await;
    let mut b = pair(None).await;
    let publish = || Arc::new(LocalFs::new(std::slice::from_ref(&path)));
    a.giver.offer(publish());
    let original = next_offer(&mut a).await;
    let mut old = original.open(p(&["document"]), 8, None);
    assert_eq!(old.read(&mut [0]).await.unwrap(), 1);
    let selection = a.taker.detach_copy(Some(original)).unwrap();
    assert_eq!(old.read(&mut [0]).await, Err(FileError::Expired));
    b.giver.forward_copy(selection).unwrap();
    let forwarded = next_offer(&mut b).await;
    std::fs::write(&path, b"new").unwrap();
    // C cannot claim the new size or remove the original mtime to fetch
    // something different from the selection that A approved.
    let mut forged = forwarded.open(p(&["document"]), 3, None);
    assert_eq!(read_all(&mut forged).await, Err(FileError::Changed));

    a.giver.offer(publish());
    let next = next_offer(&mut a).await;
    let unused = a.taker.detach_copy(Some(next)).unwrap();
    unused.discard();
    assert!(b.giver.forward_copy(unused).is_none());
}

#[tokio::test]
async fn revoking_clipboard_access_survives_a_viewer_round_trip() {
    let mut pair = pair(None).await;
    let data = bytes::Bytes::from_static(b"clipboard");
    pair.giver.offer_image(data.clone()).unwrap();
    let old = next_offer(&mut pair).await;
    pair.taker.set_clipboard_enabled(false);
    pair.taker.set_paused(true);
    pair.taker.set_paused(false);
    assert!(pair.taker.paused());
    assert!(!old.is_current());
    pair.taker.set_paused(true);
    pair.taker.set_clipboard_enabled(true);
    assert!(pair.taker.paused());
    pair.taker.set_paused(false);
    assert!(!pair.taker.paused());
    assert!(read_all(&mut old.image().unwrap()).await.is_err());
    pair.giver.offer_image(data.clone()).unwrap();
    let new = next_offer(&mut pair).await;
    assert_eq!(read_all(&mut new.image().unwrap()).await.unwrap(), data);
}

#[tokio::test]
async fn view_only_revokes_offers_and_resume_requires_a_new_copy() {
    let mut pair = pair(None).await;
    let data = bytes::Bytes::from_static(b"clipboard");
    let first = pair.giver.offer_image(data.clone()).unwrap();
    let old = next_offer(&mut pair).await;
    pair.giver.set_paused(true);
    pair.taker.set_paused(true);
    assert!(!pair.giver.awaiting_ready());
    assert!(pair.giver.offer_image(data.clone()).is_none());
    assert!(!old.is_current());
    assert!(read_all(&mut old.image().unwrap()).await.is_err());
    pair.giver.set_paused(false);
    pair.taker.set_paused(false);
    assert!(read_all(&mut old.image().unwrap()).await.is_err());
    let second = pair.giver.offer_image(data.clone()).unwrap();
    assert!(second > first);
    let new = next_offer(&mut pair).await;
    assert_eq!(read_all(&mut new.image().unwrap()).await.unwrap(), data);
}

/// 图片内容走文件流（可以比大块帧还大）；同名的普通 PNG 文件没有图片标记，不会被自动取回。
#[tokio::test]
async fn clipboard_bitmap_and_copied_png_file_are_distinct() {
    let mut pair = pair(None).await;
    let data = bytes::Bytes::from(content(airhand_proto::MAX_BULK_MSG + 123, 7));
    let clip = pair.giver.offer_image(data.clone()).unwrap();
    let offer = next_offer(&mut pair).await;
    assert_eq!(offer.clip(), clip);
    let item = &offer.items()[0];
    assert_eq!(item.name(), "clipboard.png");
    assert_eq!(item.size, data.len() as u64);
    // 旧端用 open 粘贴文件，新桌面端用 image 取回位图：两者看到同一份字节。
    assert_eq!(
        read_all(&mut offer.open(item.path.clone(), item.size, item.mtime))
            .await
            .unwrap(),
        data
    );
    assert_eq!(read_all(&mut offer.image().unwrap()).await.unwrap(), data);
    offer.ready();
    assert!(pair.giver.await_ready(Duration::from_secs(5)).await);

    let t = Temp::new("plain-png");
    let path = t.0.join("clipboard.png");
    std::fs::write(&path, &data).unwrap();
    pair.giver.offer(Arc::new(LocalFs::new(&[path])));
    assert!(next_offer(&mut pair).await.image().is_none());
    assert!(!offer.is_current());
}

#[tokio::test]
async fn only_bounded_single_file_image_offers_can_be_fetched_as_images() {
    let mut pair = pair(Some(1)).await;
    assert!(pair.giver.offer_image(bytes::Bytes::new()).is_none());
    pair.giver.offer_image(bytes::Bytes::from_static(b"png"));
    let offer = next_offer(&mut pair).await;
    // 位图也遵守中转限额。
    assert_eq!(
        read_all(&mut offer.image().unwrap()).await,
        Err(FileError::TooLarge)
    );
    let entry = offer.items()[0].clone();
    for items in [
        vec![],
        vec![entry.clone(), entry.clone()],
        vec![FileEntry {
            size: 0,
            ..entry.clone()
        }],
        vec![FileEntry {
            size: airhand_proto::files::MAX_CLIPBOARD_PNG as u64 + 1,
            ..entry.clone()
        }],
        vec![FileEntry {
            kind: FileKind::Dir,
            ..entry
        }],
    ] {
        let offer = pair
            .taker
            .handle(FileMsg::Offer {
                clip: 2,
                items,
                png: true,
            })
            .unwrap();
        assert!(offer.image().is_none());
    }
}

/// 复制一个文件夹：取的一方列出整棵树、一个个读出来，和原来的一样；大文件（好几个额度窗口）也一样；
/// 跳着读也对；对方放好了（Ready）给的一方就不再等
#[tokio::test]
async fn a_folder_travels_on_paste() {
    let t = Temp::new("folder");
    let dir = t.0.join("photos");
    std::fs::create_dir_all(dir.join("2024").join("empty")).unwrap();
    let big = content(3 * WINDOW as usize + 12_345, 1);
    std::fs::write(dir.join("big.bin"), &big).unwrap();
    std::fs::write(dir.join("2024").join("a.txt"), b"hello").unwrap();
    std::fs::write(dir.join("2024").join("zero"), b"").unwrap();
    std::fs::write(t.0.join("note.txt"), content(1000, 2)).unwrap();
    let mut pair = pair(None).await;

    let provider = Arc::new(LocalFs::new(&[dir.clone(), t.0.join("note.txt")]));
    let clip = pair.giver.offer(provider).unwrap();
    assert!(pair.giver.awaiting_ready());
    let offer = next_offer(&mut pair).await;
    assert_eq!(offer.clip(), clip);
    assert!(offer.is_current());
    let names: Vec<_> = offer.items().iter().map(|i| (i.name(), i.kind)).collect();
    assert_eq!(
        names,
        [("photos", FileKind::Dir), ("note.txt", FileKind::File)]
    );
    offer.ready();
    assert!(pair.giver.await_ready(Duration::from_secs(5)).await);
    assert!(!pair.giver.awaiting_ready());

    let tree = offer.list(&p(&["photos"]), true).await.unwrap();
    let paths: Vec<_> = tree.iter().map(|e| (e.path.join("/"), e.kind)).collect();
    assert_eq!(
        paths,
        [
            ("2024".to_string(), FileKind::Dir),
            ("big.bin".to_string(), FileKind::File),
            ("2024/a.txt".to_string(), FileKind::File),
            ("2024/empty".to_string(), FileKind::Dir),
            ("2024/zero".to_string(), FileKind::File),
        ]
    );
    let one = offer.list(&p(&["photos", "2024"]), false).await.unwrap();
    assert_eq!(one.len(), 3);

    for e in tree.iter().filter(|e| e.kind == FileKind::File) {
        let mut path = p(&["photos"]);
        path.extend(e.path.iter().cloned());
        let mut f = offer.open(path.clone(), e.size, e.mtime);
        let got = read_all(&mut f).await.unwrap();
        let want = std::fs::read(dir.join(e.path.join("/"))).unwrap();
        assert_eq!(got.len(), want.len(), "{path:?}");
        assert!(got == want, "{path:?}");
    }
    // 跳着读：从中间开始，再跳回前面
    let size = big.len() as u64;
    let mut f = offer.open(p(&["photos", "big.bin"]), size, None);
    f.seek(size - 10);
    let mut buf = [0u8; 64];
    let n = f.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], &big[big.len() - 10..]);
    assert_eq!(f.read(&mut buf).await.unwrap(), 0);
    f.seek(5);
    let n = f.read(&mut buf).await.unwrap();
    assert!(n > 0);
    assert_eq!(&buf[..n], &big[5..5 + n]);
    drop(f);
    // 最上层的文件
    let note = &offer.items()[1];
    let mut f = offer.open(note.path.clone(), note.size, note.mtime);
    assert_eq!(read_all(&mut f).await.unwrap(), content(1000, 2));
}

/// 没有直连时一次粘贴（一个公告）经中转的总量不能超过上限：超过了给的一方回答太大，取的一方读不了，
/// 两边都告诉用户；没超过的照样传
#[tokio::test]
async fn too_much_for_the_relay_is_refused() {
    let t = Temp::new("limit");
    let dir = t.0.join("d");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a"), content(600, 3)).unwrap();
    std::fs::write(dir.join("b"), content(600, 4)).unwrap();
    std::fs::write(t.0.join("small"), content(600, 5)).unwrap();
    let mut pair = pair(Some(1000)).await;
    let mut giver_notices = pair.giver.notices();
    let mut taker_notices = pair.taker.notices();

    // 文件夹一共 1200 字节：哪个文件都取不了（虽然每个都不到上限）
    pair.giver
        .offer(Arc::new(LocalFs::new(std::slice::from_ref(&dir))));
    let offer = next_offer(&mut pair).await;
    let tree = offer.list(&p(&["d"]), true).await.unwrap();
    let a = &tree[0];
    let mut f = offer.open(p(&["d", "a"]), a.size, a.mtime);
    assert_eq!(read_all(&mut f).await, Err(FileError::TooLarge));
    let n = giver_notices.recv().await.unwrap();
    assert_eq!((n.name.as_str(), n.error), ("a", FileError::TooLarge));
    let n = taker_notices.recv().await.unwrap();
    assert_eq!((n.name.as_str(), n.error), ("a", FileError::TooLarge));

    // 只有 600 字节的：照样传
    pair.giver
        .offer(Arc::new(LocalFs::new(&[t.0.join("small")])));
    let offer = next_offer(&mut pair).await;
    let small = &offer.items()[0];
    let mut f = offer.open(small.path.clone(), small.size, small.mtime);
    assert_eq!(read_all(&mut f).await.unwrap(), content(600, 5));
}

/// 复制之后文件变了：给的一方不给（大小对不上）；公告外面的、过期的公告、取用编号不递增的都不给
#[tokio::test]
async fn changed_missing_and_replayed_requests_fail() {
    let t = Temp::new("changed");
    std::fs::write(t.0.join("f"), content(100, 6)).unwrap();
    std::fs::write(t.0.join("g"), content(100, 7)).unwrap();
    let mut pair = pair(None).await;
    pair.giver.offer(Arc::new(LocalFs::new(&[t.0.join("f")])));
    let offer = next_offer(&mut pair).await;
    let item = offer.items()[0].clone();
    std::fs::write(t.0.join("f"), content(150, 6)).unwrap();
    let mut f = offer.open(item.path.clone(), item.size, item.mtime);
    assert_eq!(read_all(&mut f).await, Err(FileError::Changed));
    let mut f = offer.open(p(&["g"]), 100, None);
    assert_eq!(read_all(&mut f).await, Err(FileError::NotFound));
    let mut f = offer.open(p(&["f", "..", "g"]), 100, None);
    assert_eq!(read_all(&mut f).await, Err(FileError::Invalid));

    // 之后又公告了两次：最早的那个过期了
    pair.giver.offer(Arc::new(LocalFs::new(&[t.0.join("g")])));
    let second = next_offer(&mut pair).await;
    assert!(!offer.is_current() && second.is_current());
    pair.giver.offer(Arc::new(LocalFs::new(&[t.0.join("g")])));
    let _third = next_offer(&mut pair).await;
    let mut f = offer.open(p(&["f"]), 150, None);
    assert_eq!(read_all(&mut f).await, Err(FileError::Expired));
    // 还留着上一个：正在从它复制的照样复制得完
    let mut f = second.open(p(&["g"]), 100, None);
    assert_eq!(read_all(&mut f).await.unwrap(), content(100, 7));
    // 对方的剪贴板换成了文字
    pair.taker.remote_cleared();
    assert!(!_third.is_current());

    // 编号不递增的取用（同一把密钥不能加密两份内容）
    let (tx, mut rx) = mpsc::unbounded_channel();
    let spy = Files::start(
        1,
        Paths::new(pair._conns.0.clone()),
        crate::secure::FileKeys::test_pair().0,
        None,
        ChanPeer(tx),
        mpsc::unbounded_channel().1,
    )
    .0;
    let clip = spy.offer(Arc::new(LocalFs::new(&[t.0.join("g")]))).unwrap();
    let _ = rx.recv().await;
    let fetch = |fetch| FileMsg::Fetch {
        fetch,
        clip,
        path: p(&["g"]),
        offset: 0,
        size: 100,
        mtime: None,
        until: WINDOW,
        direct: false,
    };
    spy.handle(fetch(5));
    spy.handle(FileMsg::Cancel { fetch: 5 });
    spy.handle(fetch(5));
    let failed = loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
        {
            Some(FileMsg::Failed { fetch: 5, error }) => break error,
            Some(_) => continue,
            None => panic!(),
        }
    };
    assert_eq!(failed, FileError::Invalid);
}

/// 读到一半不要了（本机程序取消了粘贴）：给的一方停下，不再占着名额；会话结束了读的都是 Closed
#[tokio::test]
async fn cancelling_stops_the_giver() {
    let t = Temp::new("cancel");
    std::fs::write(t.0.join("big"), content(4 * WINDOW as usize, 8)).unwrap();
    let mut pair = pair(None).await;
    pair.giver.offer(Arc::new(LocalFs::new(&[t.0.join("big")])));
    let offer = next_offer(&mut pair).await;
    let item: FileEntry = offer.items()[0].clone();
    for _ in 0..(MAX_SERVING + 2) {
        let mut f = offer.open(item.path.clone(), item.size, item.mtime);
        let mut buf = [0u8; 1000];
        assert_eq!(f.read(&mut buf).await.unwrap(), 1000);
        drop(f);
    }
    // 取消了的都不再占着名额：再取一个照样取得到
    let mut f = offer.open(item.path.clone(), item.size, item.mtime);
    assert_eq!(read_all(&mut f).await.unwrap().len(), item.size as usize);
    let serving = || serve::serving(&pair.giver.0);
    for _ in 0..100 {
        if serving() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(serving(), 0);

    let mut f = offer.open(item.path.clone(), item.size, item.mtime);
    pair.taker.close();
    assert!(pair.taker.0.transport.lock().unwrap().is_none());
    assert_eq!(read_all(&mut f).await, Err(FileError::Closed));
}

#[tokio::test]
async fn cancelling_the_session_releases_transport_even_with_cached_offers() {
    let mut pair = pair(None).await;
    let offer = pair
        .taker
        .handle(FileMsg::Offer {
            clip: 1,
            items: vec![],
            png: false,
        })
        .unwrap();
    let task = &mut pair._tasks[1];
    task.abort();
    let _ = (&mut task.0).await;
    assert!(pair.taker.0.transport.lock().unwrap().is_none());
    assert!(!offer.is_current());
}

/// 平台的回调线程上用阻塞的读法（会话的运行时在测试的线程上照常跑）
#[tokio::test]
async fn blocking_reads_from_a_platform_thread() {
    let t = Temp::new("blocking");
    let data = content(WINDOW as usize + 77, 9);
    std::fs::write(t.0.join("x"), &data).unwrap();
    let mut pair = pair(None).await;
    pair.giver.offer(Arc::new(LocalFs::new(&[t.0.join("x")])));
    let offer = next_offer(&mut pair).await;
    let (done, got) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let tree = offer.list_blocking(&p(&["x"]), false);
        // 文件不能列
        assert_eq!(tree.err(), Some(FileError::NotFound));
        let item = offer.items()[0].clone();
        let mut f = offer.open(item.path, item.size, item.mtime);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 4096];
        loop {
            let n = f.read_blocking(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let _ = done.send(out);
    });
    let got = tokio::time::timeout(Duration::from_secs(20), got)
        .await
        .unwrap()
        .unwrap();
    assert!(got == data);
}

#[tokio::test]
async fn manager_filters_hidden_entries_before_announcement_and_quota() {
    let temp = Temp::new("manager-visibility");
    let folder = temp.0.join("project");
    std::fs::create_dir_all(folder.join(".git")).unwrap();
    std::fs::write(folder.join(".git/private"), b"history").unwrap();
    std::fs::write(folder.join(".env"), b"private").unwrap();
    std::fs::write(folder.join("readme"), b"ok").unwrap();
    let mut pair = pair(Some(2)).await;
    assert!(pair.giver.manager().is_none());
    pair.giver.enable_manager();
    let channel = pair.giver.manager().unwrap();
    let grant = channel.offer(&[folder], || true).unwrap();
    let offer = next_offer(&mut pair).await;
    assert_eq!(grant.skipped(), 2);
    assert_eq!(grant.progress().total, Some(2));
    let listed = offer.list(&p(&["project"]), true).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name(), "readme");
    let mut reader = offer.open(p(&["project", "readme"]), 2, None);
    assert_eq!(read_all(&mut reader).await.unwrap(), b"ok");
    let mut reader = offer.open(p(&["project", ".env"]), 7, None);
    assert!(read_all(&mut reader).await.is_err());
}

#[tokio::test]
async fn picked_files_wait_for_paste_and_count_only_unique_content() {
    let temp = Temp::new("selected");
    let dir = temp.0.join("文档");
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    std::fs::write(dir.join("nested/a"), b"abc").unwrap();
    std::fs::write(temp.0.join("b"), b"12345").unwrap();
    let mut pair = pair(None).await;
    let send = Selection::prepare(&[dir.clone(), temp.0.join("b")], || true)
        .unwrap()
        .publish(&pair.giver)
        .unwrap();
    let offer = next_offer(&mut pair).await;
    offer.ready();
    assert!(pair.giver.await_ready(Duration::from_secs(5)).await);
    assert_eq!(
        send.progress(),
        SendProgress {
            bytes: 0,
            total: Some(8),
            state: SendState::Waiting,
        }
    );

    // Late additions are neither listed nor part of the read grant.
    std::fs::write(dir.join("new"), b"private").unwrap();
    assert_eq!(offer.list(&p(&["文档"]), true).await.unwrap().len(), 2);
    let read_a = || offer.open(p(&["文档", "nested", "a"]), 3, None);
    for _ in 0..2 {
        assert_eq!(read_all(&mut read_a()).await.unwrap(), b"abc");
        assert_eq!(send.progress().bytes, 3);
        assert_ne!(send.progress().state, SendState::Sent);
    }
    let mut tail = offer.open(p(&["b"]), 5, None);
    tail.seek(3);
    assert_eq!(read_all(&mut tail).await.unwrap(), b"45");
    assert_ne!(send.progress().state, SendState::Sent);
    assert_eq!(
        read_all(&mut offer.open(p(&["b"]), 5, None)).await.unwrap(),
        b"12345"
    );
    assert_eq!(
        send.progress(),
        SendProgress {
            bytes: 8,
            total: Some(8),
            state: SendState::Sent
        }
    );
    drop(send);
    assert_eq!(read_all(&mut read_a()).await, Err(FileError::Expired));
}

#[tokio::test]
async fn cancel_picked_files_stops_their_streams_but_not_a_later_copy() {
    let temp = Temp::new("selected-cancel");
    let path = temp.0.join("large");
    std::fs::write(&path, vec![1; 3 * WINDOW as usize]).unwrap();
    let mut pair = pair(None).await;
    let send = Selection::prepare(&[path], || true)
        .unwrap()
        .publish(&pair.giver)
        .unwrap();
    let offer = next_offer(&mut pair).await;
    let mut file = offer.open(p(&["large"]), 3 * WINDOW, None);
    assert_eq!(file.read(&mut [0]).await.unwrap(), 1);
    assert_eq!(send.progress().state, SendState::Sending);
    send.cancel();
    assert_eq!(serve::serving(&pair.giver.0), 0);
    assert!(!pair.giver.awaiting_ready());
    assert_eq!(send.progress().state, SendState::Cancelled);
    assert!(read_all(&mut file).await.is_err());

    pair.giver
        .offer_image(bytes::Bytes::from_static(b"later"))
        .unwrap();
    let other = next_offer(&mut pair).await;
    drop(send);
    assert!(pair.giver.awaiting_ready());
    assert_eq!(
        read_all(&mut other.image().unwrap()).await.unwrap(),
        b"later"
    );
}

#[tokio::test]
async fn picked_files_obey_lease_limits_and_snapshot_metadata() {
    let temp = Temp::new("selected-permission");
    let path = temp.0.join("file");
    std::fs::write(&path, b"1234").unwrap();
    let prepare = || Selection::prepare(std::slice::from_ref(&path), || true).unwrap();
    assert!(matches!(
        Selection::prepare(std::slice::from_ref(&path), || false),
        Err(FileError::Expired)
    ));
    let mut pair = pair(Some(3)).await;
    pair.giver.set_paused(true);
    assert!(matches!(
        prepare().publish(&pair.giver),
        Err(FileError::Closed)
    ));
    pair.giver.set_paused(false);
    let send = prepare().publish(&pair.giver).unwrap();
    let offer = next_offer(&mut pair).await;
    assert_eq!(
        read_all(&mut offer.open(p(&["file"]), 4, None)).await,
        Err(FileError::TooLarge)
    );
    assert_eq!(
        send.progress().state,
        SendState::Failed(FileError::TooLarge)
    );
    std::fs::write(&path, b"12").unwrap();
    assert_eq!(
        read_all(&mut offer.open(p(&["file"]), 2, None)).await,
        Err(FileError::Changed)
    );

    let next = prepare().publish(&pair.giver).unwrap();
    let next_offer = next_offer(&mut pair).await;
    drop(send);
    pair.giver.set_clipboard_enabled(false);
    pair.giver.set_clipboard_enabled(true);
    assert_eq!(next.progress().state, SendState::Cancelled);
    assert_eq!(
        read_all(&mut next_offer.open(p(&["file"]), 2, None)).await,
        Err(FileError::Expired)
    );
}

#[tokio::test]
async fn remote_clipboard_changes_retire_only_a_waiting_manual_send() {
    let temp = Temp::new("selected-replaced");
    let path = temp.0.join("file");
    std::fs::write(&path, b"abc").unwrap();
    let mut pair = pair(None).await;
    for text in [true, false] {
        let send = Selection::prepare(std::slice::from_ref(&path), || true)
            .unwrap()
            .publish(&pair.giver)
            .unwrap();
        let outgoing = next_offer(&mut pair).await;
        outgoing.ready();
        if text {
            pair.giver.remote_cleared();
        } else {
            let incoming = pair
                .giver
                .handle(FileMsg::Offer {
                    clip: 3,
                    items: outgoing.items().to_vec(),
                    png: false,
                })
                .unwrap();
            assert!(incoming.is_current());
        }
        assert_eq!(send.progress().state, SendState::Cancelled);
        assert_eq!(
            read_all(&mut outgoing.open(p(&["file"]), 3, None)).await,
            Err(FileError::Expired)
        );
    }
    // Preserve the existing lazy clipboard semantics for other offers.
    pair.giver.offer(Arc::new(LocalFs::new(&[path])));
    let ordinary = next_offer(&mut pair).await;
    pair.giver.remote_cleared();
    assert_eq!(
        read_all(&mut ordinary.open(p(&["file"]), 3, None))
            .await
            .unwrap(),
        b"abc"
    );
}
