//! A file-only session owns its two directories and queue. Neither panel uses
//! the system clipboard or forwards desktop input.
use std::{collections::BTreeSet, path::PathBuf, time::Instant};

use airhand_link::files::FileChannel;
use airhand_proto::files::{FileEntry, FileKind, valid_name};
use gpui_kit::{
    component::{
        Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        scroll::Scrollbar,
    },
    prelude::*,
    *,
};

use crate::{
    file_manager::{self, Action, Client, Event},
    ui::*,
};
mod queue;
mod view;
use queue::{Queue, Transfer};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Local,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Folder {
    Local(PathBuf),
    Remote(Vec<String>),
}

impl Folder {
    fn side(&self) -> Side {
        match self {
            Self::Local(_) => Side::Local,
            Self::Remote(_) => Side::Remote,
        }
    }

    fn display(&self) -> String {
        match self {
            Self::Local(path) => path.display().to_string(),
            Self::Remote(dir) if dir.is_empty() => tr("常用文件夹", "Shared folders").into(),
            Self::Remote(dir) => format!("~/{}", dir.join("/")),
        }
    }

    fn parent(&self) -> Option<Self> {
        match self {
            Self::Local(path) => Some(Self::Local(path.parent()?.to_owned())),
            Self::Remote(path) => Some(Self::Remote(path.split_last()?.1.to_vec())),
        }
    }

    fn child(&self, name: &str) -> Self {
        match self {
            Self::Local(path) => Self::Local(path.join(name)),
            Self::Remote(path) => {
                let mut child = path.clone();
                child.push(name.to_owned());
                Self::Remote(child)
            }
        }
    }

    // The remote root is a list of shares, not the host's real home directory.
    fn writable(&self) -> bool {
        !matches!(self, Self::Remote(path) if path.is_empty())
    }
}

#[derive(Default)]
struct Selection {
    rows: BTreeSet<usize>,
    anchor: Option<usize>,
    cursor: Option<usize>,
}

impl Selection {
    fn click(&mut self, index: usize, toggle: bool, range: bool) {
        self.cursor = Some(index);
        if range && let Some(anchor) = self.anchor {
            if !toggle {
                self.rows.clear();
            }
            self.rows.extend(anchor.min(index)..=anchor.max(index));
        } else {
            if !toggle {
                self.rows.clear();
            }
            if !self.rows.insert(index) {
                self.rows.remove(&index);
            }
            self.anchor = Some(index);
        }
    }

    fn toggle_all(&mut self, count: usize) {
        self.anchor = None;
        self.cursor = None;
        if self.rows.len() == count {
            self.rows.clear();
        } else {
            self.rows = (0..count).collect();
        }
    }

    fn single(&self) -> Option<usize> {
        (self.rows.len() == 1).then(|| *self.rows.first().unwrap())
    }

    fn step(&mut self, count: usize, down: bool, range: bool) -> Option<usize> {
        let last = count.checked_sub(1)?;
        let next = match (self.cursor, down) {
            (Some(i), true) => (i + 1).min(last),
            (Some(i), false) => i.saturating_sub(1),
            (None, true) => 0,
            (None, false) => last,
        };
        self.click(next, false, range);
        Some(next)
    }
}

struct Pane {
    dir: Folder,
    rows: Vec<FileEntry>,
    selected: Selection,
    scroll: UniformListScrollHandle,
    // A click or internal drag from a past listing must never act on the
    // same row number in a replacement listing.
    generation: u64,
    pending: Option<(u64, Folder)>,
    refresh_after_queue: bool,
    error: Option<String>,
}

impl Pane {
    fn new(dir: Folder) -> Self {
        Self {
            dir,
            rows: vec![],
            selected: Default::default(),
            scroll: UniformListScrollHandle::new(),
            generation: 0,
            pending: None,
            refresh_after_queue: false,
            error: None,
        }
    }

    fn ready(&self) -> bool {
        self.pending.is_none() && self.generation != 0
    }

    fn select_dragged(&mut self, generation: u64, index: usize) -> bool {
        if !self.ready() || self.generation != generation || index >= self.rows.len() {
            return false;
        }
        if !self.selected.rows.contains(&index) {
            self.selected.click(index, false, false);
        }
        true
    }

    fn complete(&mut self, id: u64, result: Result<Vec<FileEntry>, String>) {
        if !self.pending.as_ref().is_some_and(|(n, _)| *n == id) {
            return;
        }
        let (_, dir) = self.pending.take().unwrap();
        match result {
            Err(message) => self.error = Some(message),
            Ok(mut rows) => {
                rows.retain(|e| {
                    e.path.len() == 1
                        && valid_name(e.name())
                        && matches!(e.kind, FileKind::Dir | FileKind::File)
                });
                rows.sort_by_cached_key(|e| (e.kind != FileKind::Dir, e.name().to_lowercase()));
                if self.dir != dir {
                    self.scroll = UniformListScrollHandle::new();
                }
                self.selected = Selection::default();
                self.dir = dir;
                self.rows = rows;
                self.generation = id;
                self.refresh_after_queue = false;
                self.error = None;
            }
        }
    }
}

struct Edit {
    side: Side,
    generation: u64,
    original: Option<String>,
    input: Entity<InputState>,
}

/// Owned only by the window's automatic reconnect. Directory edits and
/// selections are intentionally absent: rows are re-read from both sides.
pub(super) struct Resume {
    host_key: String,
    local: Folder,
    remote: Folder,
    queue: Queue,
    next: u64,
}

impl Resume {
    pub(super) fn matches(&self, key: &str) -> bool {
        !key.is_empty() && key == self.host_key
    }

    pub(super) fn notice(&self) -> Option<String> {
        self.queue.busy().then(|| {
            tr(
                "正在重新连接。确认设备、登录用户和续传支持后，将重试未完成的传输。",
                "Reconnecting. Transfers will resume after device, account and capability checks.",
            )
            .to_owned()
        })
    }
}

pub(super) struct Manager {
    client: Client,
    events: async_channel::Receiver<Event>,
    focus: FocusHandle,
    active: Side,
    local: Pane,
    remote: Pane,
    edit: Option<Edit>,
    queue: Queue,
    next: u64,
}

impl Manager {
    pub(super) fn new(
        channel: FileChannel,
        resume: Option<Resume>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (client, events) = Client::start(channel);
        let (home, shares, queue, next) = match resume {
            Some(resume) => (resume.local, resume.remote, resume.queue, resume.next),
            None => (
                Folder::Local(file_manager::home()),
                Folder::Remote(Vec::new()),
                Queue::default(),
                0,
            ),
        };
        let mut this = Self {
            client,
            events: events.clone(),
            focus: cx.focus_handle(),
            active: Side::Local,
            local: Pane::new(home.clone()),
            remote: Pane::new(shares.clone()),
            edit: None,
            queue,
            next,
        };
        this.list(home, cx);
        this.list(shares, cx);
        window.focus(&this.focus, cx);
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this.update(cx, |this, cx| this.event(event, cx)).is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                let error = tr("文件连接已断开。", "File connection closed.").to_string();
                this.remote.pending = None;
                this.remote.generation = 0;
                this.remote.error = Some(error);
                this.queue.closed();
                this.edit = None;
                cx.notify();
            });
        })
        .detach();
        this
    }

    pub(super) fn suspend(&mut self, host_key: String) -> Resume {
        // A final acknowledgement can be waiting in the UI inbox when the
        // session reports EOF. Never resubmit a job already known to be saved.
        while let Ok(event) = self.events.try_recv() {
            self.queue.update(event);
        }
        self.queue.suspend();
        Resume {
            host_key,
            local: self.local.dir.clone(),
            remote: self.remote.dir.clone(),
            queue: std::mem::take(&mut self.queue),
            next: self.next,
        }
    }

    fn pane(&self, side: Side) -> &Pane {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }

    fn pane_mut(&mut self, side: Side) -> &mut Pane {
        match side {
            Side::Local => &mut self.local,
            Side::Remote => &mut self.remote,
        }
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn list(&mut self, dir: Folder, cx: &mut Context<Self>) {
        let side = dir.side();
        if self.pane(side).pending.is_some() {
            return;
        }
        let id = self.id();
        let pane = self.pane_mut(side);
        pane.error = None;
        pane.pending = Some((id, dir.clone()));
        match dir {
            Folder::Local(path) => {
                let read = cx.background_spawn(async move { file_manager::local_list(&path) });
                cx.spawn(async move |this, cx| {
                    let result = read.await;
                    let _ = this.update(cx, |this, cx| {
                        this.local.complete(id, result);
                        cx.notify();
                    });
                })
                .detach();
            }
            Folder::Remote(dir) => {
                if !self.client.submit(id, Action::List { dir }) {
                    self.remote.complete(id, Err(busy()));
                }
            }
        }
        cx.notify();
    }

    fn event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Listed { id, entries }
                if self.remote.pending.as_ref().is_some_and(|p| p.0 == id) =>
            {
                self.remote.complete(id, Ok(entries));
                self.restore_transfers(true);
            }
            Event::Finished { id, .. }
                if self.remote.pending.as_ref().is_some_and(|p| p.0 == id) =>
            {
                self.remote.pending = None;
                self.list(self.remote.dir.clone(), cx);
            }
            Event::Failed { id, reason }
                if self.remote.pending.as_ref().is_some_and(|p| p.0 == id) =>
            {
                self.remote.complete(id, Err(reason));
                self.restore_transfers(false);
            }
            Event::Cancelled { id } if self.remote.pending.as_ref().is_some_and(|p| p.0 == id) => {
                self.remote.pending = None;
            }
            event => {
                if let Some(dest) = self.queue.update(event)
                    && self.pane(dest.side()).dir == dest
                {
                    self.pane_mut(dest.side()).refresh_after_queue = true;
                }
                self.refresh_destinations(cx);
            }
        }
        cx.notify();
    }

    fn restore_transfers(&mut self, listed: bool) {
        let client = &self.client;
        self.queue.restore(listed, &mut self.next, |id, action| {
            client.submit(id, action)
        });
    }

    // A remote List is a FIFO request too. Putting one behind every upload
    // would block new selections for the duration of the whole queue.
    fn refresh_destinations(&mut self, cx: &mut Context<Self>) {
        if self.queue.busy() {
            return;
        }
        for side in [Side::Local, Side::Remote] {
            let pane = self.pane(side);
            if pane.refresh_after_queue
                && pane.ready()
                && !self.edit.as_ref().is_some_and(|e| e.side == side)
            {
                let dest = pane.dir.clone();
                self.pane_mut(side).refresh_after_queue = false;
                self.list(dest, cx);
            }
        }
    }

    fn choose_local(&mut self, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr("选择本机文件夹", "Choose local folder").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picker.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(Ok(Some(paths))) if paths.len() == 1 => {
                    this.list(Folder::Local(paths[0].clone()), cx)
                }
                Ok(Ok(_)) => {}
                _ => {
                    this.local.error = Some(
                        tr(
                            "无法打开文件夹选择器。",
                            "Could not open the folder picker.",
                        )
                        .into(),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn begin_edit(&mut self, side: Side, rename: bool, w: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane(side);
        if !pane.ready() || !pane.dir.writable() || self.edit.is_some() {
            return;
        }
        let original = if rename {
            let Some(i) = pane.selected.single() else {
                return;
            };
            Some(pane.rows[i].name().to_owned())
        } else {
            None
        };
        let input = field(
            tr("文件夹名称", "Folder name"),
            original.clone().unwrap_or_default(),
            w,
            cx,
        );
        cx.subscribe_in(&input, w, |this, field, event: &InputEvent, w, cx| {
            if matches!(event, InputEvent::PressEnter { .. })
                && this.edit.as_ref().is_some_and(|e| &e.input == field)
            {
                this.save_edit(w, cx);
            }
        })
        .detach();
        self.edit = Some(Edit {
            side,
            generation: pane.generation,
            original,
            input: input.clone(),
        });
        self.pane_mut(side).error = None;
        cx.focus_view(&input, w);
        input.update(cx, |field, cx| field.select_all(w, cx));
        cx.notify();
    }

    fn save_edit(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = &self.edit else { return };
        let side = edit.side;
        let name = edit.input.read(cx).value().to_string();
        let pane = self.pane(side);
        if !pane.ready() || pane.generation != edit.generation {
            return;
        }
        if name.trim().is_empty() || !valid_name(&name) {
            self.pane_mut(side).error = Some(
                tr(
                    "请输入不含路径分隔符的有效名称。",
                    "Enter a valid name without path separators.",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let dir = pane.dir.clone();
        let edit = self.edit.take().unwrap();
        w.focus(&self.focus, cx);
        if edit.original.as_ref() == Some(&name) {
            cx.notify();
            return;
        }
        let id = self.id();
        let pane = self.pane_mut(side);
        pane.pending = Some((id, dir.clone()));
        pane.error = None;
        match dir {
            Folder::Local(path) => {
                let change = cx.background_spawn(async move {
                    if let Some(old) = edit.original {
                        file_manager::local_rename(&path, &old, &name)
                    } else {
                        file_manager::local_create(&path, &name)
                    }
                });
                cx.spawn(async move |this, cx| {
                    let result = change.await;
                    let _ = this.update(cx, |this, cx| {
                        if let Err(reason) = result {
                            this.local.complete(id, Err(reason));
                        } else {
                            this.local.pending = None;
                            this.list(this.local.dir.clone(), cx);
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Folder::Remote(dir) => {
                let action = match edit.original {
                    Some(old) => Action::Rename {
                        dir,
                        name: old,
                        new_name: name,
                    },
                    None => Action::Create { dir, name },
                };
                if !self.client.submit(id, action) {
                    self.remote.complete(id, Err(busy()));
                }
            }
        }
        cx.notify();
    }

    fn enqueue(&mut self, source: Side, drop: Option<Vec<PathBuf>>, cx: &mut Context<Self>) {
        let external = drop.is_some();
        if !self.remote.ready()
            || !self.remote.dir.writable()
            || (!external && !self.local.ready())
            || self.edit.is_some()
        {
            return;
        }
        let (Folder::Local(local), Folder::Remote(remote)) = (&self.local.dir, &self.remote.dir)
        else {
            return;
        };
        let item_names = |pane: &Pane| {
            pane.selected
                .rows
                .iter()
                .map(|&i| pane.rows[i].name().to_owned())
                .collect::<Vec<_>>()
        };
        let action = match source {
            Side::Local => {
                let paths = drop.unwrap_or_else(|| {
                    item_names(&self.local)
                        .iter()
                        .map(|name| local.join(name))
                        .collect()
                });
                Action::Upload {
                    token: file_manager::transfer_token(),
                    dir: remote.clone(),
                    paths,
                }
            }
            Side::Remote => Action::Download {
                token: file_manager::transfer_token(),
                dir: remote.clone(),
                names: item_names(&self.remote),
                dest: local.clone(),
            },
        };
        let id = self.id();
        let Some(transfer) = Transfer::new(id, &action) else {
            return;
        };
        if self.client.submit(id, action) {
            self.queue.push(transfer);
            if !external {
                self.pane_mut(source).selected = Selection::default();
            }
        } else {
            self.pane_mut(source).error = Some(busy());
        }
        cx.notify();
    }
}

fn busy() -> String {
    tr(
        "当前无法加入队列，请稍后重试。",
        "Unable to queue this request. Please try again shortly.",
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::{FileEntry, FileKind, Folder, Pane, Resume, Selection};

    #[test]
    fn resume_is_scoped_to_one_authenticated_host() {
        let resume = Resume {
            host_key: "computer-a".into(),
            local: Folder::Local("local".into()),
            remote: Folder::Remote(vec!["Downloads".into()]),
            queue: Default::default(),
            next: 42,
        };
        assert!(resume.matches("computer-a"));
        assert!(!resume.matches("computer-b"));
        assert!(!resume.matches(""));
        assert!(resume.notice().is_none());
    }

    #[test]
    fn ranges_and_toggles_stay_in_the_current_listing() {
        let mut s = Selection::default();
        s.click(3, false, false);
        s.click(1, false, true);
        assert_eq!(s.rows, [1, 2, 3].into());
        s.click(2, true, false);
        assert_eq!(s.rows, [1, 3].into());
        s.click(4, true, true);
        assert_eq!(s.rows, [1, 2, 3, 4].into());
        s.toggle_all(5);
        assert_eq!(s.rows.len(), 5);
        s.toggle_all(5);
        assert_eq!(s.anchor, None);
        assert_eq!(s.single(), None);
        s.click(4, false, true);
        assert_eq!(s.single(), Some(4));
        assert_eq!(s.step(5, true, false), Some(4));
        assert_eq!(s.step(5, false, true), Some(3));
        assert_eq!(s.step(5, false, true), Some(2));
        assert_eq!(s.rows, [2, 3, 4].into());
        assert_eq!(s.step(5, true, true), Some(3));
        assert_eq!(s.rows, [3, 4].into());
        assert_eq!(s.step(0, true, true), None);
    }

    #[test]
    fn shares_are_read_only_and_stale_directory_replies_are_discarded() {
        let root = Folder::Remote(vec![]);
        assert!(!root.writable());
        assert!(root.parent().is_none());
        let folder = root.child("Downloads");
        assert_eq!(folder.parent().as_ref(), Some(&root));
        let mut pane = Pane::new(root.clone());
        pane.pending = Some((2, folder.clone()));
        pane.complete(1, Ok(vec![]));
        assert_eq!(pane.dir, root);
        assert!(!pane.ready());
        let entry = |name: &str, kind| FileEntry {
            path: vec![name.into()],
            kind,
            size: 0,
            mtime: None,
            target: None,
        };
        pane.complete(
            2,
            Ok(vec![
                entry("z.txt", FileKind::File),
                entry("B.txt", FileKind::File),
                entry("文档", FileKind::Dir),
                entry("..", FileKind::Dir),
                entry("link", FileKind::Link),
            ]),
        );
        assert_eq!(pane.dir, folder);
        assert!(pane.dir.writable());
        assert_eq!(
            pane.rows.iter().map(FileEntry::name).collect::<Vec<_>>(),
            ["文档", "B.txt", "z.txt"]
        );
        pane.selected.click(0, false, false);
        pane.selected.click(2, true, false);
        assert!(pane.select_dragged(2, 0));
        assert_eq!(pane.selected.rows, [0, 2].into());
        assert!(!pane.select_dragged(1, 1));
        assert!(pane.select_dragged(2, 1));
        assert_eq!(pane.selected.single(), Some(1));
        pane.pending = Some((3, root));
        assert!(!pane.select_dragged(2, 2));
        pane.complete(3, Err("denied".into()));
        assert_eq!(pane.dir, folder);
        assert_eq!(pane.selected.single(), Some(1));
        pane.pending = Some((4, folder));
        pane.complete(4, Ok(vec![]));
        assert!(pane.selected.rows.is_empty());
    }
}
