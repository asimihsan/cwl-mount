/*
 * Copyright Kitten Cat LLC. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0.
 */

use chrono::prelude::*;
use chrono::Duration;

// See:
//
// - https://github.com/cberner/fuser/blob/c05bea58/examples/simple.rs

use clap::ArgGroup;
use clap::SubCommand;
use clap::{crate_version, App, Arg};
use cwl_lib::CachePolicy;
use cwl_lib::CloudWatchLogsActorHandle;
use cwl_lib::CloudWatchLogsError;
use cwl_lib::CloudWatchLogsImpl;
use cwl_lib::LogGroupSelectionError;
use format_cwl_log_event::FilteredLogEvent;
use fuse::create_file_tree_for_time_range;
use fuse::LineBuffer;
use fuser::consts::{FOPEN_DIRECT_IO, FOPEN_NONSEEKABLE};
use fuser::ReplyEmpty;
use fuser::ReplyOpen;
use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, Request,
};
use libc::ENOENT;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tracing::Level;
use tracing::{debug, error, info, warn};
use tracing_subscriber::FmtSubscriber;

const TTL: std::time::Duration = std::time::Duration::from_secs(1); // 1 second
const FMODE_EXEC: i32 = 0x20;
const EMPTY_BUFFER: [u8; 0] = [];

/// File handles for live tail sessions start here so they never collide with the fixed handle (10) that
/// time range files use.
const FIRST_TAIL_FH: u64 = 1000;

/// File handles for opens of time range files start here so they never collide with tail handles (which
/// start at `FIRST_TAIL_FH` and count up) or the legacy fixed handle (10).
const FIRST_FILE_FH: u64 = 1 << 32;

/// Maximum number of events moved from the channel to the line buffer per wakeup of a reader.
const MAX_EVENTS_PER_WAKEUP: usize = 1024;

/// Capacity of the channel between the live tail task and readers.
const TAIL_CHANNEL_CAPACITY: usize = 256;

/// How often a blocked tail read checks whether its reader was killed.
const TAIL_KILL_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// How many consecutive checks (one `TAIL_KILL_CHECK_INTERVAL` apart) must see SIGKILL pending, on the same
/// process identity, before a blocked read is answered with EINTR.
const KILL_CONFIRMATIONS: u32 = 2;

/// Maximum time a tail handle may sit unread after `open` before it is considered orphaned. fuser 0.9.1
/// only logs a failed `reply.opened`, so an open the kernel abandoned (killed opener) is never released.
const TAIL_ORPHAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Default for `--max-tail-sessions`.
const DEFAULT_MAX_TAIL_SESSIONS: usize = 8;

/// Whether a /proc/<tid>/status text has SIGKILL pending (thread or process wide).
fn status_has_sigkill_pending(status: &str) -> bool {
    let sigkill_bit = 1u64 << (libc::SIGKILL - 1);
    status.lines().any(|line| {
        let mask = line
            .strip_prefix("SigPnd:")
            .or_else(|| line.strip_prefix("ShdPnd:"));
        mask.and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
            .map_or(false, |m| m & sigkill_bit != 0)
    })
}

/// The `Name:` and `Tgid:` lines of a /proc status text; used to notice that two reads of the same /proc
/// path did not describe the same process.
fn status_identity(status: &str) -> (Option<&str>, Option<&str>) {
    let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).map(|v| v.trim());
    (field("Name:"), field("Tgid:"))
}

/// Decides when a blocked tail reader has been killed. fuser 0.9 does not support FUSE_INTERRUPT, and the
/// kernel waits uninterruptibly for an answer to a read already sent to us, so a killed reader (e.g. ctrl-c
/// on `tail -f`) would hang until the next log event unless we notice and reply ourselves.
///
/// Caveat: `req.pid()` is a pid in the namespace of the reader, while /proc is that of this daemon. If they
/// differ (container with its own pid namespace, or a /proc mounted from another namespace) the tid may
/// name an unrelated process. A missing entry is treated as alive. To limit false positives, SIGKILL must be
/// pending on the same `Name`/`Tgid` in `KILL_CONFIRMATIONS` consecutive checks one interval apart; an
/// unrelated process that just happens to be dying is unlikely to line up, but this is not a proof.
#[derive(Debug, Default)]
struct KillWatch {
    streak: u32,
    identity: Option<(String, String)>,
}

impl KillWatch {
    /// Feed one observation (`None` when the status could not be read). True when the reader is deemed killed.
    fn observe(&mut self, status: Option<&str>) -> bool {
        let status = match status {
            Some(status) if status_has_sigkill_pending(status) => status,
            _ => {
                self.streak = 0;
                self.identity = None;
                return false;
            }
        };
        let (name, tgid) = status_identity(status);
        let identity = (name.unwrap_or("").to_string(), tgid.unwrap_or("").to_string());
        if self.identity.as_ref() == Some(&identity) {
            self.streak += 1;
        } else {
            self.streak = 1;
            self.identity = Some(identity);
        }
        self.streak >= KILL_CONFIRMATIONS
    }
}

fn read_proc_status(tid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{}/status", tid)).ok()
}

/// Whether a session has been read from, and whether the orphan reaper took it. Both transitions go
/// through `&mut self`, and the session map lock is held for each, so the claim/reap decision is atomic:
/// either a read claims the session first (the reaper then skips it) or the reaper wins and the read finds
/// the session unusable (`EBADF`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionClaim {
    Unclaimed,
    /// A read has started (a blocked read counts as a read).
    Claimed,
    /// The reaper decided to close the session.
    Reaped,
}

impl SessionClaim {
    /// Called by a read. False if the reaper already took the session.
    fn try_claim(&mut self) -> bool {
        match self {
            SessionClaim::Reaped => false,
            _ => {
                *self = SessionClaim::Claimed;
                true
            }
        }
    }

    /// Called by the reaper. True if the session was never read from and `age` since open reached `timeout`.
    fn try_reap(&mut self, age: std::time::Duration, timeout: std::time::Duration) -> bool {
        if *self == SessionClaim::Unclaimed && age >= timeout {
            *self = SessionClaim::Reaped;
            true
        } else {
            false
        }
    }
}

/// Accounting for concurrent tail sessions.
#[derive(Debug)]
struct TailSlots {
    max: usize,
    used: usize,
}

impl TailSlots {
    fn new(max: usize) -> Self {
        Self { max, used: 0 }
    }

    fn try_acquire(&mut self) -> bool {
        if self.used < self.max {
            self.used += 1;
            true
        } else {
            false
        }
    }

    fn release(&mut self) {
        self.used = self.used.saturating_sub(1);
    }
}

/// A held tail slot, freed on drop so no error path or abort can leak it.
struct SlotPermit(Arc<std::sync::Mutex<TailSlots>>);

impl SlotPermit {
    fn acquire(slots: &Arc<std::sync::Mutex<TailSlots>>) -> Option<Self> {
        let mut guard = slots.lock().unwrap_or_else(|p| p.into_inner());
        if guard.try_acquire() {
            Some(Self(Arc::clone(slots)))
        } else {
            None
        }
    }
}

impl Drop for SlotPermit {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).release();
    }
}

/// Build the attributes for a file in the file tree.
/// `ino` is the inode exposed to FUSE, which differs from `file.inode` for files under `nocache`.
fn file_attr(file: &fuse::File, ino: u64, uid: u32, gid: u32) -> FileAttr {
    let (size, blocks, kind, perm, nlink, mtime) = match file.file_type {
        fuse::FileType::Directory => (0, 0, FileType::Directory, 0o777, 2, UNIX_EPOCH),
        fuse::FileType::File(_) => (i32::MAX as u64, 1, FileType::RegularFile, 0o777, 1, UNIX_EPOCH),
        // The tail file is an endless stream, so it has no size and is read only.
        fuse::FileType::Tail => (0, 0, FileType::RegularFile, 0o444, 1, SystemTime::now()),
    };
    FileAttr {
        ino,
        size,
        blocks,
        atime: UNIX_EPOCH, // 1970-01-01 00:00:00
        mtime,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind,
        perm,
        nlink,
        uid,
        gid,
        rdev: 0,
        flags: 0,
        blksize: 512,
    }
}

/// Files reached through the `nocache` directory bypass the logs display cache.
fn cache_policy_for(nocache: bool) -> CachePolicy {
    if nocache {
        CachePolicy::Bypass
    } else {
        CachePolicy::UseCache
    }
}

/// The entries of a directory listing: `.`, `..`, then the children in tree order. Both `.` and `..` carry
/// the inode of the parent in the view (`.` has always done so).
fn readdir_entries(
    file_tree: &fuse::FileTree,
    directory: &fuse::FileWithFileKey,
) -> Vec<(u64, FileType, String)> {
    let parent_inode = file_tree.get_parent_in_view(directory).inode();
    let mut entries = vec![
        (parent_inode, FileType::Directory, ".".to_string()),
        (parent_inode, FileType::Directory, "..".to_string()),
    ];
    entries.extend(file_tree.list_children(directory).into_iter().map(|file| {
        (
            file.inode(),
            fuse_kind(&file.file().file_type),
            file.file().name.clone(),
        )
    }));
    entries
}

/// The bytes of `data` that a read of `size` bytes at `offset` returns. Empty at or past the end, or for a
/// negative offset.
fn slice_for_read(data: &[u8], offset: i64, size: u32) -> &[u8] {
    let start = match usize::try_from(offset) {
        Ok(start) if start < data.len() => start,
        _ => return &EMPTY_BUFFER,
    };
    let end = start.saturating_add(size as usize).min(data.len());
    &data[start..end]
}

/// The fetched result of each open handle of a time range file. A handle's slot is filled by the first
/// read and then serves every later read of the handle, so one open costs one fetch and shows one
/// consistent snapshot. Slots are never shared between handles.
struct HandleResults<T> {
    slots: std::sync::Mutex<HashMap<u64, Arc<tokio::sync::OnceCell<T>>>>,
}

impl<T: Clone> HandleResults<T> {
    fn new() -> Self {
        Self {
            slots: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<tokio::sync::OnceCell<T>>>> {
        self.slots.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Register an empty slot for a newly opened handle.
    fn register(&self, fh: u64) {
        self.lock().insert(fh, Arc::new(tokio::sync::OnceCell::new()));
    }

    /// Drop the slot of a released handle. True if there was one.
    fn release(&self, fh: u64) -> bool {
        self.lock().remove(&fh).is_some()
    }

    fn clear(&self) {
        self.lock().clear();
    }

    /// The result for `fh`, calling `fetch` if no read of this handle has succeeded yet. Concurrent reads
    /// of one handle share one fetch only on success: the others wait for it and get the same result. If
    /// the fetch fails, nothing is stored and the cell stays empty; the error goes only to the reader that
    /// ran the fetch, and the next waiter runs its own fetch (serial retries, not a shared error). `None`
    /// if `fh` is not registered.
    async fn get_or_fetch<E, F, Fut>(&self, fh: u64, fetch: F) -> Option<Result<T, E>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        let slot = self.lock().get(&fh).map(Arc::clone)?;
        Some(slot.get_or_try_init(fetch).await.map(|v| v.clone()))
    }
}

fn fuse_kind(file_type: &fuse::FileType) -> FileType {
    match file_type {
        fuse::FileType::Directory => FileType::Directory,
        fuse::FileType::File(_) | fuse::FileType::Tail => FileType::RegularFile,
    }
}

/// errno to reply with when the log groups cannot be live tailed.
fn errno_for_selection_error(err: &LogGroupSelectionError) -> i32 {
    match err {
        LogGroupSelectionError::NoneMatched => libc::ENOENT,
        LogGroupSelectionError::TooMany(_) => libc::E2BIG,
    }
}

/// Why opening the tail file failed.
enum TailOpenError {
    Selection(LogGroupSelectionError),
    Aws(String),
}

/// Resolve the `(name, arn)` pairs to live tail. An exact name uses a server side prefix lookup instead of
/// listing the account; a filter is an unanchored regular expression matched against every log group name.
async fn resolve_log_groups(
    cwl: &CloudWatchLogsImpl,
    log_group_name: Option<&str>,
    log_group_filter: Option<&str>,
) -> Result<Vec<(String, String)>, TailOpenError> {
    let groups = match (log_group_name, log_group_filter) {
        (Some(name), _) => cwl.get_log_groups_by_exact_name(name).await,
        (None, Some(filter)) => {
            let matcher = regexes::LogGroupNameMatcher::new(filter);
            cwl.get_log_groups().await.map(|groups| {
                groups
                    .into_iter()
                    .filter(|(name, _)| matcher.is_match(name))
                    .collect()
            })
        }
        (None, None) => Ok(vec![]),
    }
    .map_err(|e| TailOpenError::Aws(cwl_lib::error_chain(&e)))?;
    cwl_lib::check_log_group_count(groups.len()).map_err(TailOpenError::Selection)?;
    Ok(groups)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TailEnd {
    Eof,
    Error,
}

/// How the tail task ended, shared between the task and readers. It is only ever set, never taken, so
/// every later read still sees it.
type SharedTailEnd = Arc<std::sync::Mutex<Option<TailEnd>>>;

fn read_end(end: &SharedTailEnd) -> Option<TailEnd> {
    *end.lock().unwrap_or_else(|p| p.into_inner())
}

fn tail_end_for_result(res: &Result<(), CloudWatchLogsError>) -> TailEnd {
    match res {
        Ok(()) => TailEnd::Eof,
        Err(_) => TailEnd::Error,
    }
}

/// Records how the tail task ended before its channel sender is dropped, so a reader that sees the channel
/// close always finds the end state. Dropping it unfinished means the task was aborted (`Eof`) or panicked
/// (`Error`).
struct TailEndGuard {
    end: SharedTailEnd,
    finished: bool,
    _tx: mpsc::Sender<FilteredLogEvent>,
}

impl TailEndGuard {
    fn set(&mut self, end: TailEnd) {
        *self.end.lock().unwrap_or_else(|p| p.into_inner()) = Some(end);
        self.finished = true;
    }
}

impl Drop for TailEndGuard {
    fn drop(&mut self) {
        if !self.finished {
            let end = if std::thread::panicking() {
                error!("live tail task panicked");
                TailEnd::Error
            } else {
                debug!("live tail task cancelled");
                TailEnd::Eof
            };
            *self.end.lock().unwrap_or_else(|p| p.into_inner()) = Some(end);
        }
    }
}

/// Run the tail future, recording its outcome in `end` before `tx` is released.
async fn run_tail_task<F>(fut: F, end: SharedTailEnd, tx: mpsc::Sender<FilteredLogEvent>)
where
    F: std::future::Future<Output = Result<(), CloudWatchLogsError>>,
{
    let mut guard = TailEndGuard {
        end,
        finished: false,
        _tx: tx,
    };
    let res = fut.await;
    if let Err(err) = &res {
        error!("live tail failed: {}", cwl_lib::error_chain(err));
    }
    guard.set(tail_end_for_result(&res));
}

struct TailSessionState {
    rx: mpsc::Receiver<FilteredLogEvent>,
    buffer: LineBuffer,
    end: SharedTailEnd,
}

/// One open file handle of the tail file. Dropping it stops the live tail stream and its reaper timer and
/// frees its slot.
struct TailSession {
    state: Arc<tokio::sync::Mutex<TailSessionState>>,
    abort: AbortHandle,
    /// The pending orphan reaper task, cancelled when the session goes away.
    reaper_abort: AbortHandle,
    /// Changed only while holding the session map lock. A session never read from is reaped after
    /// `TAIL_ORPHAN_TIMEOUT`.
    claim: SessionClaim,
    _permit: SlotPermit,
}

impl Drop for TailSession {
    fn drop(&mut self) {
        self.abort.abort();
        self.reaper_abort.abort();
    }
}

type TailSessions = Arc<std::sync::Mutex<HashMap<u64, TailSession>>>;

fn lock_sessions(sessions: &TailSessions) -> std::sync::MutexGuard<'_, HashMap<u64, TailSession>> {
    sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Wait until at least one formatted line is available and return as many whole lines as fit in `size`.
/// Returns an empty vector only at end of stream; `Err` is an errno. Reads on one handle are serialized
/// by the state mutex. Cancel safe up to the point it returns: lines are moved from the channel into the
/// session buffer, and the only awaits are the lock and `recv`. A caller that cannot deliver the returned
/// bytes should put them back with `LineBuffer::restore`.
async fn read_tail(
    state: Arc<tokio::sync::Mutex<TailSessionState>>,
    formatter: format_cwl_log_event::LogFormatter,
    size: usize,
) -> Result<Vec<u8>, i32> {
    let mut guard = state.lock().await;
    let st = &mut *guard;
    loop {
        if !st.buffer.is_empty() {
            return Ok(st.buffer.take_chunk(size));
        }
        match st.rx.recv().await {
            Some(event) => {
                st.buffer.push_line(&formatter.format(event));
                for _ in 0..MAX_EVENTS_PER_WAKEUP {
                    match st.rx.try_recv() {
                        Ok(event) => st.buffer.push_line(&formatter.format(event)),
                        Err(_) => break,
                    }
                }
            }
            // The channel is closed, which happens only after the task recorded how it ended.
            None => {
                return match read_end(&st.end) {
                    Some(TailEnd::Error) => Err(libc::EIO),
                    _ => Ok(vec![]),
                }
            }
        }
    }
}

pub async fn prepare_file_tree(_cwl: &CloudWatchLogsImpl) -> fuse::FileTree {
    let end_time = Utc::now();
    let default_start_time = end_time - Duration::days(365);
    let start_time = default_start_time;

    // TODO use CloudWatch actor to get this start time
    // let start_time = cwl
    //     .get_first_event_time_for_log_group(log_group_name.into())
    //     .await
    //     .unwrap_or(Some(default_start_time))
    //     .unwrap_or(default_start_time);

    create_file_tree_for_time_range(start_time, end_time)
}

struct HelloFS {
    handle: Arc<Handle>,
    cwl_actor_handle: Arc<CloudWatchLogsActorHandle>,
    cwl: CloudWatchLogsImpl,
    tail_filter_pattern: Option<String>,
    tail_sessions: TailSessions,
    next_tail_fh: Arc<AtomicU64>,
    next_file_fh: AtomicU64,
    file_results: Arc<HandleResults<bytes::Bytes>>,
    tail_slots: Arc<std::sync::Mutex<TailSlots>>,

    // Must use direct I/O for open files because we do not know how large files are before we do a network call,
    // and we don't want to have to know the file size before opening a file. This bypasses the OS page cache.
    // See: [1].
    // [1] https://stackoverflow.com/questions/46267972/fuse-avoid-calculating-size-in-getattr
    direct_io: bool,

    log_group_name: Option<String>,
    log_group_filter: Option<String>,
    file_tree: Arc<fuse::FileTree>,
    formatter: format_cwl_log_event::LogFormatter,
}

impl HelloFS {
    pub fn new(
        handle: Handle,
        cwl: CloudWatchLogsImpl,
        log_group_name: Option<&str>,
        log_group_filter: Option<&str>,
        file_tree: Arc<fuse::FileTree>,
        formatter: format_cwl_log_event::LogFormatter,
        tail_filter_pattern: Option<&str>,
        max_tail_sessions: usize,
        cache_ttl: std::time::Duration,
    ) -> Self {
        let direct_io = true;
        let cwl_actor_handle = Arc::new(CloudWatchLogsActorHandle::new(cwl.clone(), cache_ttl));

        Self {
            handle: Arc::new(handle),
            cwl_actor_handle,
            cwl,
            tail_filter_pattern: tail_filter_pattern.map(|s| s.to_string()),
            tail_sessions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_tail_fh: Arc::new(AtomicU64::new(FIRST_TAIL_FH)),
            next_file_fh: AtomicU64::new(FIRST_FILE_FH),
            file_results: Arc::new(HandleResults::new()),
            tail_slots: Arc::new(std::sync::Mutex::new(TailSlots::new(max_tail_sessions))),
            direct_io,
            log_group_name: log_group_name.map(|s| s.to_string()),
            log_group_filter: log_group_filter.map(|s| s.to_string()),
            file_tree,
            formatter,
        }
    }
}

impl HelloFS {
    /// Open the tail file: resolve log groups and start a live tail session without blocking the FUSE thread.
    fn open_tail(&self, reply: ReplyOpen) {
        let permit = match SlotPermit::acquire(&self.tail_slots) {
            Some(permit) => permit,
            None => {
                error!(
                    "live tail: refusing to open `tail`, the limit of {} concurrent tail sessions (--max-tail-sessions) is reached",
                    self.tail_slots.lock().unwrap_or_else(|p| p.into_inner()).max
                );
                reply.error(libc::EBUSY);
                return;
            }
        };
        let cwl = self.cwl.clone();
        let log_group_name = self.log_group_name.clone();
        let log_group_filter = self.log_group_filter.clone();
        let filter_pattern = self.tail_filter_pattern.clone();
        let sessions = Arc::clone(&self.tail_sessions);
        let fh = self.next_tail_fh.fetch_add(1, Ordering::SeqCst);
        self.handle.spawn(async move {
            let groups =
                match resolve_log_groups(&cwl, log_group_name.as_deref(), log_group_filter.as_deref()).await {
                    Ok(groups) => groups,
                    Err(TailOpenError::Selection(err)) => {
                        match err {
                            LogGroupSelectionError::NoneMatched => {
                                error!("live tail: no log groups match the --log-group-name/--log-group-filter")
                            }
                            LogGroupSelectionError::TooMany(n) => error!(
                                "live tail: {} log groups match but live tail supports at most {}; narrow the filter",
                                n,
                                cwl_lib::MAX_LIVE_TAIL_LOG_GROUPS
                            ),
                        }
                        reply.error(errno_for_selection_error(&err));
                        return;
                    }
                    Err(TailOpenError::Aws(msg)) => {
                        error!("live tail: failed to look up log groups: {}", msg);
                        reply.error(libc::EIO);
                        return;
                    }
                };
            info!(
                "starting live tail (fh {}) for log groups: {:?}",
                fh,
                groups.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>()
            );
            let (tx, rx) = mpsc::channel(TAIL_CHANNEL_CAPACITY);
            let end: SharedTailEnd = Arc::new(std::sync::Mutex::new(None));
            let task = tokio::spawn(run_tail_task(
                {
                    let tx = tx.clone();
                    async move { cwl.tail_log_events(groups, filter_pattern, tx).await }
                },
                Arc::clone(&end),
                tx,
            ));
            let abort = task.abort_handle();
            let state = Arc::new(tokio::sync::Mutex::new(TailSessionState {
                rx,
                buffer: LineBuffer::new(),
                end,
            }));
            // fuser 0.9.1 ignores a failed `reply.opened` (opener killed), so no release would ever
            // arrive. Reap the session if nothing reads from it in time. The decision is made under the
            // session map lock, the same lock `read` claims under. The timer is cancelled with the session.
            let opened_at = std::time::Instant::now();
            let reaper = {
                let sessions = Arc::clone(&sessions);
                tokio::spawn(async move {
                    tokio::time::sleep(TAIL_ORPHAN_TIMEOUT).await;
                    let mut map = lock_sessions(&sessions);
                    let reap = map
                        .get_mut(&fh)
                        .map_or(false, |s| s.claim.try_reap(opened_at.elapsed(), TAIL_ORPHAN_TIMEOUT));
                    if reap {
                        warn!("tail session {} was never read from; closing it", fh);
                        map.remove(&fh);
                    }
                })
            };
            lock_sessions(&sessions).insert(
                fh,
                TailSession {
                    state,
                    abort,
                    reaper_abort: reaper.abort_handle(),
                    claim: SessionClaim::Unclaimed,
                    _permit: permit,
                },
            );
            reply.opened(fh, FOPEN_DIRECT_IO | FOPEN_NONSEEKABLE);
        });
    }
}

impl Filesystem for HelloFS {
    fn lookup(&mut self, req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let filename = name.to_string_lossy().to_string();
        debug!("lookup call. parent: {}, name: {}", parent, filename);
        let child = self.file_tree.get_child_for_inode(parent, filename);
        if child.is_none() {
            reply.error(ENOENT);
            return;
        }
        let child = child.unwrap();
        reply.entry(
            &TTL,
            &file_attr(child.file(), child.inode(), req.uid(), req.gid()),
            0,
        );
    }

    fn getattr(&mut self, req: &Request, ino: u64, reply: ReplyAttr) {
        debug!("getattr call. ino: {}", ino);
        let file = self.file_tree.get_file_by_inode(ino);
        if file.is_none() {
            reply.error(ENOENT);
            return;
        }
        let file = file.unwrap();
        match &file.file().file_type {
            fuse::FileType::Directory | fuse::FileType::Tail => {}
            fuse::FileType::File(_info) => {
                debug!("file: {:?}", file.file());
            }
        }
        reply.attr(&TTL, &file_attr(file.file(), file.inode(), req.uid(), req.gid()))
    }

    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyData,
    ) {
        debug!("ino: {}, offset: {}, size: {}", ino, offset, size);
        let file_tree = Arc::clone(&self.file_tree);
        let file = file_tree.get_file_by_inode(ino);
        if file.is_none() {
            reply.error(ENOENT);
            return;
        }
        let file = file.unwrap().clone();
        match file.file().file_type {
            fuse::FileType::Directory => {
                reply.error(ENOENT);
                return;
            }
            fuse::FileType::Tail => {
                // Never block the single FUSE thread: reply from a task once data is available.
                // Claim under the map lock, the same lock the reaper decides under: either this read claims
                // first and the reaper skips the session, or the session is gone and the read gets EBADF.
                let state = lock_sessions(&self.tail_sessions)
                    .get_mut(&fh)
                    .and_then(|s| s.claim.try_claim().then(|| Arc::clone(&s.state)));
                let state = match state {
                    Some(state) => state,
                    None => {
                        reply.error(libc::EBADF);
                        return;
                    }
                };
                let formatter = self.formatter.clone();
                let tid = _req.pid();
                self.handle.spawn(async move {
                    // Run the read in its own task so a panic is reported instead of dropping the reply.
                    let mut read = tokio::spawn(read_tail(Arc::clone(&state), formatter, size as usize));
                    let mut ticker = tokio::time::interval(TAIL_KILL_CHECK_INTERVAL);
                    let mut watch = KillWatch::default();
                    let read = loop {
                        tokio::select! {
                            biased;
                            r = &mut read => break r,
                            _ = ticker.tick() => {
                                if watch.observe(read_proc_status(tid).as_deref()) {
                                    debug!("tail reader {} was killed; abandoning read", tid);
                                    read.abort();
                                    // The read may have completed just before the abort; put its lines back
                                    // so they are not lost.
                                    if let Ok(Ok(data)) = read.await {
                                        state.lock().await.buffer.restore(data);
                                    }
                                    reply.error(libc::EINTR);
                                    return;
                                }
                            }
                        }
                    };
                    match read {
                        Ok(Ok(data)) => reply.data(&data),
                        Ok(Err(errno)) => reply.error(errno),
                        Err(join_err) => {
                            error!("tail read task failed: {}", join_err);
                            reply.error(libc::EIO);
                        }
                    }
                });
            }
            fuse::FileType::File(time_bounds) => {
                let log_group_name = self.log_group_name.clone();
                let log_group_filter = self.log_group_filter.clone();
                let cwl_actor_handle = Arc::clone(&self.cwl_actor_handle);
                let formatter = self.formatter.clone();
                let cache_policy = cache_policy_for(file.nocache());
                let results = Arc::clone(&self.file_results);
                // Never block the single FUSE thread on a network call: reply from a task.
                self.handle.spawn(async move {
                    let fetch = move || {
                        let cwl_actor_handle = Arc::clone(&cwl_actor_handle);
                        let log_group_name = log_group_name.clone();
                        let log_group_filter = log_group_filter.clone();
                        let formatter = formatter.clone();
                        async move {
                            cwl_actor_handle
                                .get_logs_to_display(
                                    log_group_name,
                                    log_group_filter,
                                    time_bounds.start_time,
                                    time_bounds.end_time,
                                    formatter,
                                    cache_policy,
                                )
                                .await
                        }
                    };
                    // Run in its own task so a panic is reported as EIO instead of dropping the reply.
                    let task = tokio::spawn(async move {
                        match results.get_or_fetch(fh, &fetch).await {
                            Some(res) => res,
                            // Unknown handle (legacy fh 10, or after destroy): fetch for this read only.
                            None => {
                                warn!(
                                    "read of ino {} with unknown fh {}: not registered, so this read does its own fetch (one fetch per read)",
                                    ino, fh
                                );
                                fetch().await
                            }
                        }
                    });
                    match task.await {
                        Ok(Ok(data)) => {
                            debug!("logs to display: {} bytes", data.len());
                            reply.data(slice_for_read(&data, offset, size));
                        }
                        Ok(Err(err)) => {
                            error!("failed to get logs to display: {}", cwl_lib::error_chain(&err));
                            reply.error(libc::EIO);
                        }
                        Err(join_err) => {
                            error!("logs read task failed: {}", join_err);
                            reply.error(libc::EIO);
                        }
                    }
                });
            }
        }
    }

    fn open(&mut self, _req: &Request, inode: u64, flags: i32, reply: ReplyOpen) {
        debug!("open() called for {:?}", inode);
        let (_access_mask, _read, _write) = match flags & libc::O_ACCMODE {
            libc::O_RDONLY => {
                // Behavior is undefined, but most filesystems return EACCES
                if flags & libc::O_TRUNC != 0 {
                    reply.error(libc::EACCES);
                    return;
                }
                if flags & FMODE_EXEC != 0 {
                    // Open is from internal exec syscall
                    (libc::X_OK, true, false)
                } else {
                    (libc::R_OK, true, false)
                }
            }
            libc::O_WRONLY => (libc::W_OK, false, true),
            libc::O_RDWR => (libc::R_OK | libc::W_OK, true, true),
            // Exactly one access mode flag must be specified
            _ => {
                reply.error(libc::EINVAL);
                return;
            }
        };

        let file_tree = Arc::clone(&self.file_tree);
        match file_tree.get_file_by_inode(inode) {
            Some(file) => match file.file().file_type {
                fuse::FileType::Directory => {}
                fuse::FileType::File(_) => {
                    let open_flags = if self.direct_io { FOPEN_DIRECT_IO } else { 0 };
                    let fh = self.next_file_fh.fetch_add(1, Ordering::SeqCst);
                    self.file_results.register(fh);
                    reply.opened(fh, open_flags);
                    return;
                }
                fuse::FileType::Tail => {
                    if _write {
                        reply.error(libc::EACCES);
                        return;
                    }
                    self.open_tail(reply);
                    return;
                }
            },
            None => {}
        }
        reply.error(libc::EACCES);
    }

    fn release(
        &mut self,
        _req: &Request,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(session) = lock_sessions(&self.tail_sessions).remove(&fh) {
            debug!("releasing tail session {}", fh);
            drop(session); // aborts the tail task and the reaper timer
        }
        self.file_results.release(fh);
        reply.ok();
    }

    fn destroy(&mut self) {
        self.file_results.clear();
        // Dropping each session aborts its tail task and reaper timer.
        lock_sessions(&self.tail_sessions).clear();
    }

    fn readdir(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        debug!("readdir, ino: {}, offset: {}", ino, offset);
        let directory = self.file_tree.get_file_by_inode(ino);
        if directory.is_none() {
            reply.error(ENOENT);
            return;
        }
        let directory = directory.unwrap();
        let entries = readdir_entries(&self.file_tree, &directory);

        for (i, entry) in entries.into_iter().enumerate().skip(offset as usize) {
            // i + 1 means the index of the next entry
            debug!("readdir add entry: {:?}", entry);
            if reply.add(entry.0, (i + 1) as i64, entry.1, entry.2) {
                break;
            }
        }
        reply.ok();
    }
}

/// Valid cache time to live, see `cwl_lib::parse_cache_ttl`.
pub fn is_valid_cache_ttl(v: String) -> Result<(), String> {
    cwl_lib::parse_cache_ttl(&v).map(|_| ())
}

/// Valid transactions per second (TPS) value fits in usize and is not zero.
pub fn is_valid_tps(v: String) -> Result<(), String> {
    match v.parse::<usize>() {
        Ok(value) => match value {
            0 => Err("Zero is not a valid transactions per second value".to_string()),
            _ => Ok(()),
        },
        Err(_) => Err(format!(
            "{} isn't a valid transactions per second value because not a positive integer",
            &*v
        )),
    }
}

/// Max tail sessions fits in usize and is at least 1.
pub fn is_valid_max_tail_sessions(v: String) -> Result<(), String> {
    match v.parse::<usize>() {
        Ok(0) => Err("--max-tail-sessions must be at least 1".to_string()),
        Ok(_) => Ok(()),
        Err(_) => Err(format!("{} isn't a valid number of tail sessions", v)),
    }
}

#[tokio::main]
async fn main() {
    let matches = App::new("cwl-mount")
        .setting(clap::AppSettings::SubcommandRequiredElseHelp)
        .version(crate_version!())
        .subcommands(vec![
            SubCommand::with_name("list-log-groups").about("List AWS CloudWatch Logs log groups then quit."),
            SubCommand::with_name("mount")
                .about("Mount AWS CloudWatch Logs to a directory.")
                .arg(
                    Arg::with_name("mount-point")
                        .index(1)
                        .required(true)
                        .takes_value(true)
                        .help("Mount the AWS CloudWatch logs at the given directory"),
                )
                .arg(
                    Arg::with_name("log-group-name")
                        .long("log-group-name")
                        .takes_value(true)
                        .validator(regexes::clap_validate_cwl_log_group_name)
                        .help("CloudWatch Logs log group name"),
                )
                .arg(
                    Arg::with_name("log-group-filter")
                        .long("log-group-filter")
                        .takes_value(true)
                        .validator(regexes::validate_regex)
                        .help("CloudWatch Logs log group filter, a regular expression"),
                )
                .arg(
                    Arg::with_name("tail-filter-pattern")
                        .long("tail-filter-pattern")
                        .takes_value(true)
                        .help("CloudWatch Logs filter pattern applied to the live tail file `<mount>/tail`"),
                )
                .arg(
                    Arg::with_name("max-tail-sessions")
                        .long("max-tail-sessions")
                        .takes_value(true)
                        .validator(is_valid_max_tail_sessions)
                        .default_value("8")
                        .help("Maximum number of concurrently open `<mount>/tail` handles; each is one StartLiveTail session. Further opens fail with EBUSY."),
                )
                .arg(
                    Arg::with_name("cache-ttl")
                        .long("cache-ttl")
                        .takes_value(true)
                        .validator(is_valid_cache_ttl)
                        .default_value("15m")
                        .help("How long a cached minute range is used before it is fetched again: seconds or a number with a suffix s, m, h or d (e.g. 900, 30s, 15m, 2h, 1d). 0 disables the cache. Reading through `<mount>/nocache` always bypasses the cache."),
                )
                .arg(
                    Arg::with_name("allow-root")
                        .long("allow-root")
                        .help("Allow root user to access filesystem"),
                )
                .arg(
                    Arg::with_name("output-format")
                        .long("output-format")
                        .takes_value(true)
                        .default_value("[${log_stream_name}] ${message}")
                        .validator(format_cwl_log_event::clap_validate_output_format)
                        .help("Output format string. Valid parameters to use are [log_group_name, event_id, ingestion_time, log_stream_name, message, timestamp]."),
                )
                .group(
                    ArgGroup::with_name("log-group-specifiers")
                        .args(&["log-group-name", "log-group-filter"])
                        .required(true)
                        .multiple(false),
                ),
        ])
        .arg(
            Arg::with_name("verbose")
                .long("verbose")
                .short("v")
                .multiple(true)
                .help("Verbose output. Set three times for maximum verbosity."),
        )
        .arg(
            Arg::with_name("region")
                .long("region")
                .required(true)
                .takes_value(true)
                .help("AWS region, e.g. 'us-west-2'"),
        )
        .arg(
            Arg::with_name("tps")
                .long("tps")
                .takes_value(true)
                .validator(is_valid_tps)
                .default_value("5")
                .help("Transactions per second (TPS) at which to call AWS CloudWatch Logs."),
        )
        .get_matches();

    let region = matches.value_of("region");
    let tps = matches.value_of("tps").unwrap().parse::<usize>().unwrap();
    let tracing_level = match matches.occurrences_of("verbose") {
        0 => Level::WARN,
        1 => Level::INFO,
        2 => Level::DEBUG,
        _ => Level::TRACE,
    };
    let subscriber = FmtSubscriber::builder().with_max_level(tracing_level).finish();
    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");
    let cwl = CloudWatchLogsImpl::new(tps, region).await;

    match matches.subcommand() {
        ("list-log-groups", _matches) => {
            info!("listing log groups...");
            match cwl.get_log_group_names().await {
                Ok(log_group_names) => print!("{}", log_group_names.join("\n")),
                Err(err) => {
                    error!("Failed to list log groups: {:?}", err);
                }
            }
        }
        (_, matches) => {
            info!("mounting...");
            let matches = matches.unwrap();
            let log_group_name = matches.value_of("log-group-name");
            let log_group_filter = matches.value_of("log-group-filter");
            let output_format = matches.value_of("output-format").unwrap();
            let formatter = format_cwl_log_event::LogFormatter::new(output_format).unwrap();
            let tail_filter_pattern = matches.value_of("tail-filter-pattern");
            let max_tail_sessions = matches
                .value_of("max-tail-sessions")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(DEFAULT_MAX_TAIL_SESSIONS);
            // The clap validator already rejects bad values, so this only fails if it and the parser drift
            // apart. Never fall back to a default silently.
            let cache_ttl = match matches.value_of("cache-ttl") {
                None => cwl_lib::DEFAULT_CACHE_TTL,
                Some(v) => match cwl_lib::parse_cache_ttl(v) {
                    Ok(ttl) => ttl,
                    Err(err) => {
                        eprintln!("error: invalid value for --cache-ttl: {}", err);
                        std::process::exit(2);
                    }
                },
            };
            let mountpoint = matches.value_of("mount-point").unwrap();
            let mut options = vec![MountOption::RO, MountOption::FSName("hello".to_string())];
            if matches.is_present("allow-root") {
                options.push(MountOption::AllowRoot);
            }

            let file_tree = Arc::new(prepare_file_tree(&cwl).await);
            let hello_fs = HelloFS::new(
                Handle::current(),
                cwl,
                log_group_name,
                log_group_filter,
                file_tree,
                formatter,
                tail_filter_pattern,
                max_tail_sessions,
                cache_ttl,
            );

            // See: https://github.com/cberner/fuser/issues/179
            let (send, recv) = std::sync::mpsc::channel();
            ctrlc::set_handler(move || {
                info!("CTRL-C pressed");
                let _ = send.send(());
            })
            .unwrap();
            info!("starting...");
            let _guard = fuser::spawn_mount(hello_fs, mountpoint, &vec![]).unwrap();
            let () = recv.recv().unwrap();
        }
    }

    info!("finishing.");
}

#[cfg(test)]
mod tests {
    use super::*;

    const PENDING: &str = "Name:\tcat\nTgid:\t42\nSigPnd:\t0000000000000100\nShdPnd:\t0000000000000000\n";
    const SHARED_PENDING: &str =
        "Name:\tcat\nTgid:\t42\nSigPnd:\t0000000000000000\nShdPnd:\t0000000000000100\n";
    const NOT_PENDING: &str = "Name:\tcat\nTgid:\t42\nSigPnd:\t0000000000004000\nShdPnd:\t0000000000000000\n";

    #[test]
    fn sigkill_pending_parsing() {
        assert!(status_has_sigkill_pending(PENDING));
        assert!(status_has_sigkill_pending(SHARED_PENDING));
        assert!(!status_has_sigkill_pending(NOT_PENDING));
        // SIGTERM (bit 15) is not SIGKILL (bit 9).
        assert!(!status_has_sigkill_pending("SigPnd:\t0000000000004000\n"));
        assert!(!status_has_sigkill_pending(""));
        assert!(!status_has_sigkill_pending("SigPnd:\tzzzz\n"));
        assert!(!status_has_sigkill_pending("SigBlk:\t0000000000000100\n"));
    }

    #[test]
    fn proc_status_is_not_killed_for_live_and_unknown_threads() {
        let own = read_proc_status(std::process::id()).unwrap();
        assert!(!status_has_sigkill_pending(&own));
        assert!(read_proc_status(u32::MAX).is_none());
    }

    #[test]
    fn kill_watch_needs_consecutive_confirmations() {
        let mut w = KillWatch::default();
        assert!(!w.observe(Some(PENDING)));
        assert!(w.observe(Some(PENDING)));
        // A clean or unreadable observation resets the streak.
        let mut w = KillWatch::default();
        assert!(!w.observe(Some(PENDING)));
        assert!(!w.observe(Some(NOT_PENDING)));
        assert!(!w.observe(Some(PENDING)));
        assert!(!w.observe(None));
        assert!(!w.observe(Some(PENDING)));
        assert!(!w.observe(None));
        assert!(!KillWatch::default().observe(None));
    }

    #[test]
    fn kill_watch_rejects_changing_identity() {
        let other = PENDING.replace("Tgid:\t42", "Tgid:\t77");
        let mut w = KillWatch::default();
        assert!(!w.observe(Some(PENDING)));
        assert!(!w.observe(Some(&other)));
        assert!(w.observe(Some(&other)));
    }

    #[test]
    fn session_claim_read_first_then_reaper_skips() {
        let t = TAIL_ORPHAN_TIMEOUT;
        let m = std::sync::Mutex::new(SessionClaim::Unclaimed);
        assert!(m.lock().unwrap().try_claim());
        assert!(!m.lock().unwrap().try_reap(t * 2, t));
        // Still claimed afterwards, and further reads keep working.
        assert!(m.lock().unwrap().try_claim());
        assert_eq!(*m.lock().unwrap(), SessionClaim::Claimed);
    }

    #[test]
    fn session_claim_reaper_first_then_read_fails() {
        let t = TAIL_ORPHAN_TIMEOUT;
        let m = std::sync::Mutex::new(SessionClaim::Unclaimed);
        assert!(m.lock().unwrap().try_reap(t, t));
        assert!(!m.lock().unwrap().try_claim());
        assert!(!m.lock().unwrap().try_claim());
        // Reaping is decided once.
        assert!(!m.lock().unwrap().try_reap(t * 2, t));
    }

    #[test]
    fn session_claim_reaper_waits_for_timeout() {
        let t = TAIL_ORPHAN_TIMEOUT;
        let mut c = SessionClaim::Unclaimed;
        assert!(!c.try_reap(t / 2, t));
        assert!(c.try_claim());
    }

    #[test]
    fn session_claim_concurrent_exactly_one_wins() {
        let t = TAIL_ORPHAN_TIMEOUT;
        for _ in 0..200 {
            let m = Arc::new(std::sync::Mutex::new(SessionClaim::Unclaimed));
            let (m1, m2) = (Arc::clone(&m), Arc::clone(&m));
            let reader = std::thread::spawn(move || m1.lock().unwrap().try_claim());
            let reaper = std::thread::spawn(move || m2.lock().unwrap().try_reap(t, t));
            assert_ne!(reader.join().unwrap(), reaper.join().unwrap());
        }
    }

    #[tokio::test]
    async fn dropping_session_cancels_reaper_timer() {
        let slots = Arc::new(std::sync::Mutex::new(TailSlots::new(1)));
        let tail = tokio::spawn(std::future::pending::<()>());
        let reaper = tokio::spawn(tokio::time::sleep(TAIL_ORPHAN_TIMEOUT));
        let (_tx, rx) = mpsc::channel(1);
        let session = TailSession {
            state: test_state(rx, Arc::new(std::sync::Mutex::new(None))),
            abort: tail.abort_handle(),
            reaper_abort: reaper.abort_handle(),
            claim: SessionClaim::Unclaimed,
            _permit: SlotPermit::acquire(&slots).unwrap(),
        };
        drop(session);
        assert!(tail.await.unwrap_err().is_cancelled());
        assert!(reaper.await.unwrap_err().is_cancelled());
        assert!(SlotPermit::acquire(&slots).is_some());
    }

    #[test]
    fn tail_open_is_refused_at_capacity() {
        // `open_tail` replies EBUSY when `SlotPermit::acquire` returns None.
        let slots = Arc::new(std::sync::Mutex::new(TailSlots::new(2)));
        let a = SlotPermit::acquire(&slots).unwrap();
        let _b = SlotPermit::acquire(&slots).unwrap();
        assert!(SlotPermit::acquire(&slots).is_none());
        assert!(!slots.lock().unwrap().try_acquire());
        drop(a);
        assert!(SlotPermit::acquire(&slots).is_some());
    }

    #[test]
    fn tail_slot_accounting() {
        let mut s = TailSlots::new(2);
        assert!(s.try_acquire());
        assert!(s.try_acquire());
        assert!(!s.try_acquire());
        s.release();
        assert!(s.try_acquire());
        s.release();
        s.release();
        s.release(); // extra release does not underflow
        assert_eq!(s.used, 0);
        assert!(s.try_acquire());
    }

    #[test]
    fn slot_permit_frees_on_drop() {
        let slots = Arc::new(std::sync::Mutex::new(TailSlots::new(1)));
        let p = SlotPermit::acquire(&slots).unwrap();
        assert!(SlotPermit::acquire(&slots).is_none());
        drop(p);
        assert!(SlotPermit::acquire(&slots).is_some());
    }

    #[test]
    fn max_tail_sessions_validator() {
        assert!(is_valid_max_tail_sessions("1".to_string()).is_ok());
        assert!(is_valid_max_tail_sessions("8".to_string()).is_ok());
        assert!(is_valid_max_tail_sessions("0".to_string()).is_err());
        assert!(is_valid_max_tail_sessions("-1".to_string()).is_err());
        assert!(is_valid_max_tail_sessions("x".to_string()).is_err());
    }

    #[test]
    fn cache_ttl_validator() {
        for ok in [
            "0", "00", "0s", "0d", "900", "30s", "15m", "2h", "1d", "365d", "3650d",
        ] {
            assert!(is_valid_cache_ttl(ok.to_string()).is_ok(), "{}", ok);
        }
        for bad in [
            "",
            "-1",
            "-5",
            "15M",
            "10M",
            "1w",
            "1.5h",
            "never",
            "3651d",
            "99999999999d",
            " 15m",
            " 5",
        ] {
            assert!(is_valid_cache_ttl(bad.to_string()).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn selection_errors_map_to_errno() {
        assert_eq!(
            errno_for_selection_error(&LogGroupSelectionError::NoneMatched),
            libc::ENOENT
        );
        assert_eq!(
            errno_for_selection_error(&LogGroupSelectionError::TooMany(11)),
            libc::E2BIG
        );
    }

    #[test]
    fn tail_file_attr_is_read_only_empty_regular_file() {
        let file = fuse::File::new(5, "tail", fuse::FileType::Tail);
        let attr = file_attr(&file, 5, 1, 2);
        assert_eq!(
            (attr.kind, attr.perm, attr.size),
            (FileType::RegularFile, 0o444, 0)
        );
    }

    fn minute_file(tree: &fuse::FileTree, path: &[&str]) -> (u64, bool, fuse::File) {
        let mut current = tree.get_file_by_inode(1).unwrap();
        for name in path {
            current = tree.get_child_for_inode(current.inode(), *name).unwrap();
        }
        (current.inode(), current.nocache(), current.file().clone())
    }

    #[test]
    fn nocache_files_bypass_cache_and_have_same_attrs() {
        use chrono::TimeZone;
        let start = Utc.ymd(2020, 1, 1).and_hms(0, 0, 0);
        let tree = create_file_tree_for_time_range(start, start + Duration::days(1));
        let (n_ino, n_flag, n_file) = minute_file(&tree, &["2020", "01", "01", "10-30"]);
        let (c_ino, c_flag, c_file) = minute_file(&tree, &["nocache", "2020", "01", "01", "10-30"]);
        assert_eq!(cache_policy_for(n_flag), CachePolicy::UseCache);
        assert_eq!(cache_policy_for(c_flag), CachePolicy::Bypass);
        // getattr by inode resolves to the same policy as lookup did.
        assert_eq!(
            cache_policy_for(tree.get_file_by_inode(c_ino).unwrap().nocache()),
            CachePolicy::Bypass
        );
        assert_eq!(
            cache_policy_for(tree.get_file_by_inode(n_ino).unwrap().nocache()),
            CachePolicy::UseCache
        );
        let (a, b) = (file_attr(&n_file, n_ino, 1, 2), file_attr(&c_file, c_ino, 1, 2));
        assert_ne!(a.ino, b.ino);
        assert_eq!(
            (a.size, a.blocks, a.kind, a.perm, a.nlink),
            (b.size, b.blocks, b.kind, b.perm, b.nlink)
        );
    }

    fn test_state(
        rx: mpsc::Receiver<FilteredLogEvent>,
        end: SharedTailEnd,
    ) -> Arc<tokio::sync::Mutex<TailSessionState>> {
        Arc::new(tokio::sync::Mutex::new(TailSessionState {
            rx,
            buffer: LineBuffer::new(),
            end,
        }))
    }

    fn ev(m: &str) -> FilteredLogEvent {
        FilteredLogEvent::new("g", "", Utc::now(), "s", m, Utc::now())
    }

    #[tokio::test]
    async fn read_tail_returns_lines_then_persistent_error() {
        let formatter = format_cwl_log_event::LogFormatter::new("${message}").unwrap();
        let (tx, rx) = mpsc::channel(8);
        let end: SharedTailEnd = Arc::new(std::sync::Mutex::new(None));
        let txc = tx.clone();
        tokio::spawn(run_tail_task(
            async move {
                txc.send(ev("hello")).await.unwrap();
                txc.send(ev("world")).await.unwrap();
                Err(CloudWatchLogsError::LiveTailStreamError("boom".to_string()))
            },
            Arc::clone(&end),
            tx,
        ));
        let state = test_state(rx, end);
        assert_eq!(
            read_tail(Arc::clone(&state), formatter.clone(), 6).await.unwrap(),
            b"hello\n"
        );
        assert_eq!(
            read_tail(Arc::clone(&state), formatter.clone(), 100)
                .await
                .unwrap(),
            b"world\n"
        );
        // The error is reported on every later read, not just the first.
        for _ in 0..3 {
            assert_eq!(
                read_tail(Arc::clone(&state), formatter.clone(), 100).await,
                Err(libc::EIO)
            );
        }
    }

    #[tokio::test]
    async fn read_tail_error_survives_an_aborted_read() {
        let formatter = format_cwl_log_event::LogFormatter::new("${message}").unwrap();
        let (tx, rx) = mpsc::channel(8);
        let end: SharedTailEnd = Arc::new(std::sync::Mutex::new(None));
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(run_tail_task(
            async move {
                let _ = wait.await;
                Err(CloudWatchLogsError::LiveTailStreamError("boom".to_string()))
            },
            Arc::clone(&end),
            tx,
        ));
        let state = test_state(rx, end);
        // A read blocked while the task is still running is aborted.
        let blocked = tokio::spawn(read_tail(Arc::clone(&state), formatter.clone(), 100));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        blocked.abort();
        let _ = blocked.await;
        go.send(()).unwrap();
        assert_eq!(read_tail(state, formatter, 100).await, Err(libc::EIO));
    }

    #[tokio::test]
    async fn read_tail_clean_end_is_eof_and_abort_is_eof_and_panic_is_error() {
        let formatter = format_cwl_log_event::LogFormatter::new("${message}").unwrap();
        for case in 0..3 {
            let (tx, rx) = mpsc::channel(8);
            let end: SharedTailEnd = Arc::new(std::sync::Mutex::new(None));
            let task = tokio::spawn(run_tail_task(
                async move {
                    match case {
                        0 => Ok(()),
                        1 => std::future::pending().await,
                        _ => panic!("test panic"),
                    }
                },
                Arc::clone(&end),
                tx,
            ));
            if case == 1 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                task.abort();
            }
            let _ = task.await;
            let state = test_state(rx, end);
            let want = if case == 2 { Err(libc::EIO) } else { Ok(vec![]) };
            assert_eq!(
                read_tail(state, formatter.clone(), 10).await,
                want,
                "case {}",
                case
            );
        }
    }

    #[tokio::test]
    async fn abandoned_read_chunk_can_be_restored() {
        let formatter = format_cwl_log_event::LogFormatter::new("${message}").unwrap();
        let (tx, rx) = mpsc::channel(8);
        let end: SharedTailEnd = Arc::new(std::sync::Mutex::new(None));
        tx.send(ev("one")).await.unwrap();
        tx.send(ev("two")).await.unwrap();
        drop(tx);
        *end.lock().unwrap() = Some(TailEnd::Eof);
        let state = test_state(rx, end);
        let chunk = read_tail(Arc::clone(&state), formatter.clone(), 100)
            .await
            .unwrap();
        assert_eq!(chunk, b"one\ntwo\n");
        state.lock().await.buffer.restore(chunk);
        assert_eq!(
            read_tail(Arc::clone(&state), formatter.clone(), 100)
                .await
                .unwrap(),
            b"one\ntwo\n"
        );
        assert_eq!(read_tail(state, formatter, 100).await, Ok(vec![]));
    }

    fn two_year_tree() -> fuse::FileTree {
        use chrono::TimeZone;
        create_file_tree_for_time_range(
            Utc.ymd(2019, 12, 31).and_hms(23, 0, 0),
            Utc.ymd(2020, 1, 1).and_hms(1, 0, 0),
        )
    }

    fn entry_names(entries: &[(u64, FileType, String)]) -> Vec<&str> {
        entries.iter().map(|e| e.2.as_str()).collect()
    }

    #[test]
    fn readdir_root_lists_dots_years_nocache_tail() {
        let tree = two_year_tree();
        let root = tree.get_file_by_inode(1).unwrap();
        let entries = readdir_entries(&tree, &root);
        assert_eq!(
            entry_names(&entries),
            vec![".", "..", "2019", "2020", "nocache", "tail"]
        );
        // The root is its own parent.
        assert_eq!((entries[0].0, entries[0].1), (1, FileType::Directory));
        assert_eq!((entries[1].0, entries[1].1), (1, FileType::Directory));
        assert_eq!(entries[2].1, FileType::Directory);
        assert_eq!(entries[4].1, FileType::Directory);
        assert_eq!(entries[5].1, FileType::RegularFile);
        // Entries carry the inodes FUSE lookups use, with no nocache bit in the normal view.
        for e in &entries[2..] {
            assert_eq!(e.0 & fuse::NOCACHE_INODE_BIT, 0, "{}", e.2);
            assert_eq!(tree.get_child_for_inode(1, e.2.clone()).unwrap().inode(), e.0);
        }
        // Stable across calls.
        assert_eq!(entries, readdir_entries(&tree, &root));
    }

    #[test]
    fn readdir_nocache_dir_lists_only_flagged_years() {
        let tree = two_year_tree();
        let nocache = tree.get_child_for_inode(1, "nocache").unwrap();
        let entries = readdir_entries(&tree, &nocache);
        assert_eq!(entry_names(&entries), vec![".", "..", "2019", "2020"]);
        // As implemented, `.` carries the parent's inode (the root, 1), like every other directory.
        assert_eq!(entries[0].0, 1);
        assert_eq!(entries[1].0, 1);
        for e in &entries[2..] {
            assert_eq!(e.1, FileType::Directory);
            assert_ne!(e.0 & fuse::NOCACHE_INODE_BIT, 0, "{}", e.2);
            assert_eq!(
                tree.get_child_for_inode(nocache.inode(), e.2.clone())
                    .unwrap()
                    .inode(),
                e.0
            );
        }
    }

    #[test]
    fn readdir_nocache_year_parent_is_nocache_dir() {
        let tree = two_year_tree();
        let nocache = tree.get_child_for_inode(1, "nocache").unwrap();
        let year = tree.get_child_for_inode(nocache.inode(), "2020").unwrap();
        let entries = readdir_entries(&tree, &year);
        assert_eq!(entries[1].2, "..");
        assert_eq!(entries[1].0, nocache.inode());
        assert_eq!(entries[0].0, nocache.inode());
        assert_eq!(entry_names(&entries)[2], "01");
        assert!(entries[2..].iter().all(|e| e.0 & fuse::NOCACHE_INODE_BIT != 0));
        // In the normal view the parent of a year is the root.
        let normal_year = tree.get_child_for_inode(1, "2020").unwrap();
        assert_eq!(readdir_entries(&tree, &normal_year)[1].0, 1);
    }

    #[test]
    fn readdir_offset_skips_returned_entries() {
        let tree = two_year_tree();
        let root = tree.get_file_by_inode(1).unwrap();
        let all = readdir_entries(&tree, &root);
        // The kernel resumes with the offset (i + 1) of the last entry it received.
        for offset in 0..=all.len() + 1 {
            let rest: Vec<_> = all
                .iter()
                .enumerate()
                .skip(offset)
                .map(|(_, e)| e.clone())
                .collect();
            assert_eq!(rest, all[offset.min(all.len())..].to_vec());
        }
        let after_nocache: Vec<_> = all.iter().skip(5).map(|e| e.2.as_str()).collect();
        assert_eq!(after_nocache, vec!["tail"]);
        assert!(all.iter().skip(all.len()).next().is_none());
    }

    #[test]
    fn slice_for_read_bounds() {
        let data = b"hello world";
        assert_eq!(slice_for_read(data, 0, 5), b"hello");
        assert_eq!(slice_for_read(data, 6, 100), b"world");
        assert_eq!(slice_for_read(data, 11, 10), b"");
        assert_eq!(slice_for_read(data, 500, 10), b"");
        assert_eq!(slice_for_read(data, -1, 10), b"");
        assert_eq!(slice_for_read(data, 3, 0), b"");
        assert_eq!(slice_for_read(data, i64::MAX, u32::MAX), b"");
        assert_eq!(slice_for_read(b"", 0, 10), b"");
    }

    fn counting_fetch(
        calls: &Arc<std::sync::atomic::AtomicUsize>,
        value: &'static str,
    ) -> impl std::future::Future<Output = Result<bytes::Bytes, String>> {
        let calls = Arc::clone(calls);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            // Let concurrent readers pile up behind the first fetch.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(bytes::Bytes::from(value))
        }
    }

    #[tokio::test]
    async fn handle_results_fetch_once_for_concurrent_reads() {
        let results = Arc::new(HandleResults::<bytes::Bytes>::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        results.register(7);
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let (results, calls) = (Arc::clone(&results), Arc::clone(&calls));
                tokio::spawn(async move { results.get_or_fetch(7, || counting_fetch(&calls, "data")).await })
            })
            .collect();
        for t in tasks {
            assert_eq!(t.await.unwrap().unwrap().unwrap(), "data");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Later reads keep using the snapshot.
        let again = results.get_or_fetch(7, || counting_fetch(&calls, "newer")).await;
        assert_eq!(again.unwrap().unwrap(), "data");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn handle_results_are_per_handle() {
        let results = HandleResults::<bytes::Bytes>::new();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        results.register(1);
        results.register(2);
        let a = results.get_or_fetch(1, || counting_fetch(&calls, "first")).await;
        let b = results.get_or_fetch(2, || counting_fetch(&calls, "second")).await;
        assert_eq!(a.unwrap().unwrap(), "first");
        assert_eq!(b.unwrap().unwrap(), "second");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // Release, then a new open (new handle) fetches fresh data.
        assert!(results.release(1));
        assert!(!results.release(1));
        results.register(3);
        let c = results.get_or_fetch(3, || counting_fetch(&calls, "third")).await;
        assert_eq!(c.unwrap().unwrap(), "third");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn handle_results_unknown_handle_is_none() {
        let results = HandleResults::<bytes::Bytes>::new();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(results
            .get_or_fetch(10, || counting_fetch(&calls, "x"))
            .await
            .is_none());
        results.register(5);
        assert!(results.release(5));
        assert!(results
            .get_or_fetch(5, || counting_fetch(&calls, "x"))
            .await
            .is_none());
        results.register(6);
        results.clear();
        assert!(results
            .get_or_fetch(6, || counting_fetch(&calls, "x"))
            .await
            .is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn handle_results_failed_fetch_is_not_stored() {
        let results = HandleResults::<bytes::Bytes>::new();
        results.register(1);
        let failed = results
            .get_or_fetch(1, || async { Err::<bytes::Bytes, _>("boom".to_string()) })
            .await;
        assert_eq!(failed.unwrap().unwrap_err(), "boom");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ok = results.get_or_fetch(1, || counting_fetch(&calls, "ok")).await;
        assert_eq!(ok.unwrap().unwrap(), "ok");
    }

    #[test]
    fn file_fhs_do_not_collide_with_tail_or_legacy_fh() {
        assert!(FIRST_FILE_FH > FIRST_TAIL_FH + (u32::MAX as u64) / 2);
        assert!(FIRST_FILE_FH > 10);
    }
}
