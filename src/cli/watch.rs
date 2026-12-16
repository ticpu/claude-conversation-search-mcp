//! `index watch`: the sole writer of the search index while any MCP server
//! uses it.
//!
//! Tantivy only lands a merge while the IndexWriter that scheduled it is
//! alive; dropping the writer kills its segment updater. A writer opened per
//! command therefore never merges, and segments pile up until every search
//! pays for them. This loop keeps one writer open for the life of the process
//! so merges complete in the background.
//!
//! It holds index.lock (exclusive) and indexer.lock for its whole life. Other
//! processes see indexer.lock held and act as readers: the CLI skips its
//! inline auto-index, the MCP server hides its reindex tool. Both locks are
//! retried with backoff for a few seconds at startup, so a restart racing a
//! short-lived inline writer does not fail.
//!
//! Activation: claude-conversation-search-index.socket starts the unit when
//! an MCP server connects, and passes its listening AF_UNIX socket as the one
//! LISTEN_FDS descriptor. Each MCP server keeps its connection open as a
//! lease. Once both locks are held, every accepted connection gets one
//! `LEASE_ACK` byte: a bare connect only proves systemd queued it, the byte
//! proves a writer really runs, and a client that never gets it indexes
//! inline instead. The accept thread starts before the startup full pass, so
//! a long pass does not time a client out. A reader thread per lease holds
//! it until EOF and records the close time.
//!
//! Idle exit: once no lease was open for `IDLE_GRACE`, counted from the last
//! close or from startup (an activation whose client vanished still idles
//! out), `step` pauses the accept thread, so new connections wait in the
//! kernel's queue, flushes what is pending, and re-checks the leases: one
//! accepted before the pause resumes the loop. Otherwise it returns
//! `IdleExit`; `run` tells systemd it is stopping, waits for the merges and
//! exits 0 with the locks still held. Restart=on-failure ignores exit 0, and a
//! connection still queued activates the service again through the socket.
//! `IDLE_GRACE_ENV` can only shorten the grace; it exists for the process
//! tests. Started without descriptors (a unit enabled at login while no
//! socket is active, or a foreground run) there are no leases and it never
//! idles out.
//!
//! Configuration errors, which a restart cannot fix, exit with `EXIT_CONFIG`,
//! listed in the unit's RestartPreventExitStatus so they do not loop every
//! RestartSec: `locking.enabled: false` (nothing would keep a second writer
//! out), indexer.lock held by another `index watch` (two units sharing an
//! index dir), and more than one passed descriptor.
//!
//! Batching: the active session's transcript is appended on every turn, so
//! flushing per event would commit several times a minute. Changed paths
//! collect in a pending set, flushed 2 s after the last event or 30 s after
//! the oldest pending one, whichever comes first.
//!
//! A new directory reports no events for files already inside it, so a
//! directory creation or rename queues a scan of its `**/*.jsonl`. A watcher
//! rescan request triggers a full pass, as does an hourly timer, as a safety
//! net for events the kernel dropped. A full pass covers the discovered files
//! plus every file the metadata knows, so deleted transcripts are purged.
//!
//! There is no shutdown handling: SIGTERM kills the process mid-anything.
//! That is safe because tantivy writes meta.json by temp file, fsync and
//! rename, and cache-metadata.json is written the same way; a kill loses at
//! most the uncommitted chunk, which the next startup pass redoes.
//!
//! Every other failure ends the process with a non-zero status so systemd's
//! Restart=on-failure starts it clean: a failed flush (the in-memory metadata
//! may already claim the files that failed), a watcher error such as an
//! exhausted inotify watch limit, or a failed accept. `IdleExit` is the only
//! way out of the loop that is not an error, and it ends in an explicit
//! exit 0 after the merges, never by returning from `run`.
//!
//! The binary at /proc/self/exe being replaced or deleted, as an upgrade
//! does, is not a failure: it exits with `EXIT_BINARY_REPLACED`, which the
//! unit lists in both SuccessExitStatus and RestartForceExitStatus, so
//! systemd restarts it on the new binary without recording a failure.

use anyhow::{Context, Result, anyhow, bail};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use notify::event::{EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::convert::Infallible;
use std::io::{ErrorKind, Read, Write};
use std::ops::ControlFlow;
use std::os::fd::{AsFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tantivy::merge_policy::LogMergePolicy;
use tracing::{debug, error};

use crate::shared::{
    CacheManager, ExclusiveIndexAccess, IndexerLock, LEASE_ACK, SearchIndexer, WriterThreads,
    discover_jsonl_files_under, get_config, indexer_lock_held, is_index_busy,
    open_or_create_indexer,
};

/// Deleted documents a segment may carry before a merge rewrites it. Every
/// full reindex of a transcript deletes all of its earlier documents.
const DEL_DOCS_RATIO_BEFORE_MERGE: f32 = 0.3;

/// Indexing threads of the service's writer. A flush carries a few changed
/// files, and each thread holding documents at commit writes its own segment.
const INDEXING_THREADS: usize = 2;

/// Backoff between attempts to take the locks at startup, about 5 s in total.
const LOCK_RETRY_DELAYS_MS: [u64; 6] = [100, 200, 400, 800, 1600, 2000];

/// How long the service outlives its last lease.
const IDLE_GRACE: Duration = Duration::from_secs(300);

/// Milliseconds replacing `IDLE_GRACE` when shorter; a longer value is ignored.
pub const IDLE_GRACE_ENV: &str = "CLAUDE_CONVERSATION_SEARCH_IDLE_GRACE_MS";

/// Longest the accept thread sleeps between looks at the listener.
const ACCEPT_POLL: PollTimeout = PollTimeout::MAX;

/// The accept thread's sleep while paused, with a connection waiting.
const PAUSED_POLL: Duration = Duration::from_millis(20);

/// The batching and polling periods.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Flush once no event arrived for this long.
    pub quiet: Duration,
    /// Flush once the oldest pending change is this old, even amid events.
    pub max_delay: Duration,
    /// Period of the safety-net full pass.
    pub full_pass_every: Duration,
    /// Longest wait for an event before the timers and the binary are checked.
    pub tick: Duration,
    /// Exit once no lease was open for this long.
    pub idle_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            quiet: Duration::from_secs(2),
            max_delay: Duration::from_secs(30),
            full_pass_every: Duration::from_secs(3600),
            tick: Duration::from_secs(1),
            idle_grace: IDLE_GRACE,
        }
    }
}

impl Timing {
    /// The defaults, with the grace shortened by `IDLE_GRACE_ENV` if set.
    fn from_env() -> Result<Self> {
        let mut timing = Self::default();
        if let Some(value) = std::env::var_os(IDLE_GRACE_ENV) {
            let ms: u64 = value
                .to_str()
                .and_then(|v| {
                    v.parse()
                        .ok()
                })
                .ok_or_else(|| {
                    anyhow!("{IDLE_GRACE_ENV}={value:?} is not a number of milliseconds")
                })
                .context(ConfigError)?;
            timing.idle_grace = timing
                .idle_grace
                .min(Duration::from_millis(ms));
        }
        Ok(timing)
    }
}

/// Exit status after `BinaryReplaced` (EX_TEMPFAIL), named in the unit file.
pub const EXIT_BINARY_REPLACED: i32 = 75;

/// Exit status after a `ConfigError` (EX_CONFIG), named in the unit file.
pub const EXIT_CONFIG: i32 = 78;

/// Context marking a failure a restart cannot fix.
#[derive(Debug)]
pub struct ConfigError;

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "configuration error, not restarting")
    }
}

/// No lease was open for the grace: the loop is over.
#[derive(Debug)]
pub struct IdleExit;

/// Run the service on `projects` and the index at `index_path`. The process
/// ends with exit 0 once idle, `EXIT_BINARY_REPLACED` on `BinaryReplaced`,
/// `EXIT_CONFIG` on a `ConfigError`, and returns any other failure.
pub fn run(projects: &Path, index_path: &Path) -> Result<Infallible> {
    let listener = match passed_listener() {
        Ok(listener) => listener,
        Err(err) => return exit_on(err),
    };
    let queue = listener
        .as_ref()
        .map(UnixListener::try_clone)
        .transpose()
        .context("duplicating the passed socket")?;
    let started = Timing::from_env()
        .and_then(|timing| IndexWatch::start(projects, index_path, timing, listener));
    let mut watch = match started {
        Ok(watch) => watch,
        Err(err) => {
            if let Some(queue) = queue
                && err
                    .downcast_ref::<ConfigError>()
                    .is_some()
            {
                refuse_queued(&queue);
            }
            return exit_on(err);
        }
    };
    drop(queue);
    loop {
        match watch.step() {
            Ok(ControlFlow::Continue(())) => {}
            Ok(ControlFlow::Break(IdleExit)) => match watch.exit_idle()? {},
            Err(err) => return exit_on(err),
        }
    }
}

/// End the process with the status the unit gives `err` a meaning for, or
/// hand it back.
fn exit_on(err: anyhow::Error) -> Result<Infallible> {
    let status = if err
        .downcast_ref::<BinaryReplaced>()
        .is_some()
    {
        EXIT_BINARY_REPLACED
    } else if err
        .downcast_ref::<ConfigError>()
        .is_some()
    {
        EXIT_CONFIG
    } else {
        return Err(err);
    };
    eprintln!("{err:#}");
    std::process::exit(status);
}

/// Close every queued connection unanswered: one left in the queue makes the
/// socket unit start the service again, whatever status it exits with.
fn refuse_queued(listener: &UnixListener) {
    let refused = listener
        .set_nonblocking(true)
        .and_then(|()| {
            loop {
                match listener.accept() {
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        });
    if let Err(e) = refused {
        error!("Refusing the connections queued on the passed socket: {e}");
    }
}

/// The listening socket systemd passed, if any.
fn passed_listener() -> Result<Option<UnixListener>> {
    let mut fds = sd_notify::listen_fds()
        .context("reading LISTEN_FDS")
        .context(ConfigError)?;
    match (fds.len(), fds.next()) {
        (0, _) => Ok(None),
        // SAFETY: LISTEN_PID names this process, so the descriptor was passed to
        // it and nothing else in it owns the descriptor.
        (1, Some(fd)) => Ok(Some(unsafe { UnixListener::from_raw_fd(fd) })),
        (n, _) => {
            Err(anyhow!("{n} descriptors passed, expected the one socket")).context(ConfigError)
        }
    }
}

/// What the accept thread, the lease threads and `step` share.
struct LeaseState {
    open: usize,
    /// When the last lease closed, or the service started.
    last_close: Instant,
    paused: bool,
    failure: Option<std::io::Error>,
}

/// The leases held on the passed socket.
struct Leases {
    listener: UnixListener,
    state: Mutex<LeaseState>,
}

impl Leases {
    fn new(listener: UnixListener) -> Result<Arc<Self>> {
        listener
            .set_nonblocking(true)
            .context("making the passed socket non-blocking")?;
        Ok(Arc::new(Self {
            listener,
            state: Mutex::new(LeaseState {
                open: 0,
                last_close: Instant::now(),
                paused: false,
                failure: None,
            }),
        }))
    }

    /// Every update under the lock is a single field assignment, so a panic in
    /// another holder cannot leave the state half-written.
    fn state(&self) -> MutexGuard<'_, LeaseState> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Accept until the listener fails, acknowledging each connection on a
    /// thread that holds it until EOF.
    fn accept_loop(self: Arc<Self>) {
        loop {
            if let Err(e) = self.wait_for_connection(ACCEPT_POLL) {
                self.state()
                    .failure = Some(e);
                return;
            }
            let mut state = self.state();
            if state.paused {
                drop(state);
                std::thread::sleep(PAUSED_POLL);
                continue;
            }
            let stream = match self
                .listener
                .accept()
            {
                Ok((stream, _)) => stream,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    continue;
                }
                Err(e) => {
                    state.failure = Some(e);
                    return;
                }
            };
            state.open += 1;
            drop(state);
            let leases = self.clone();
            let spawned = std::thread::Builder::new()
                .name("lease".into())
                .spawn(move || leases.hold(stream));
            if let Err(e) = spawned {
                let mut state = self.state();
                state.open -= 1;
                state.failure = Some(e);
                return;
            }
        }
    }

    /// Whether a connection waits to be accepted, polled for up to `timeout`.
    fn wait_for_connection(&self, timeout: PollTimeout) -> std::io::Result<bool> {
        let mut fds = [PollFd::new(
            self.listener
                .as_fd(),
            PollFlags::POLLIN,
        )];
        match poll(&mut fds, timeout) {
            Ok(n) => Ok(n > 0),
            Err(nix::errno::Errno::EINTR) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Acknowledge `stream`, then hold it until the client closes it.
    fn hold(&self, mut stream: UnixStream) {
        let held = stream
            .set_nonblocking(false)
            .and_then(|()| stream.write_all(&[LEASE_ACK]))
            .and_then(|()| {
                let mut buf = [0u8; 64];
                while stream.read(&mut buf)? > 0 {}
                Ok(())
            });
        // A client going away, cleanly or not, is how every lease ends.
        if let Err(e) = held {
            debug!("lease ended with {e}");
        }
        let mut state = self.state();
        state.open -= 1;
        state.last_close = Instant::now();
    }

    /// How long no lease was open, zero while one is.
    fn idle_for(&self, now: Instant) -> Duration {
        let state = self.state();
        if state.open > 0 {
            return Duration::ZERO;
        }
        now.saturating_duration_since(state.last_close)
    }

    fn pause(&self) {
        self.state()
            .paused = true;
    }

    /// Resume accepting if a lease is open or a connection is queued, and say
    /// whether it did; otherwise stay paused for the exit.
    fn resume_if_wanted(&self) -> Result<bool> {
        let mut state = self.state();
        let queued = self
            .wait_for_connection(PollTimeout::ZERO)
            .context("polling the passed socket")?;
        if state.open == 0 && !queued {
            return Ok(false);
        }
        state.paused = false;
        Ok(true)
    }

    /// The accept thread's failure, once.
    fn take_failure(&self) -> Result<()> {
        match self
            .state()
            .failure
            .take()
        {
            Some(e) => Err(e).context("accepting on the passed socket"),
            None => Ok(()),
        }
    }
}

/// The running binary, identified by device and inode at startup.
struct RunningExe {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl RunningExe {
    fn current() -> Result<Self> {
        let path = std::fs::read_link("/proc/self/exe").context("reading /proc/self/exe")?;
        let meta = std::fs::metadata("/proc/self/exe").context("reading /proc/self/exe")?;
        Ok(Self {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    /// Fails once the path no longer names the binary this process runs.
    fn check(&self) -> Result<(), BinaryReplaced> {
        let gone = match std::fs::metadata(&self.path) {
            Ok(meta) if meta.dev() == self.dev && meta.ino() == self.ino => return Ok(()),
            Ok(_) => None,
            Err(e) => Some(e),
        };
        Err(BinaryReplaced {
            path: self
                .path
                .clone(),
            gone,
        })
    }
}

/// The binary this process runs was replaced or deleted, typically by an upgrade.
#[derive(Debug)]
pub struct BinaryReplaced {
    path: PathBuf,
    /// Why the path could not be read, when it is gone rather than replaced.
    gone: Option<std::io::Error>,
}

impl std::fmt::Display for BinaryReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self
            .path
            .display();
        match self.gone {
            None => write!(
                f,
                "{path} was replaced; exiting so the service restarts on the new binary"
            ),
            Some(_) => write!(
                f,
                "{path} is gone; exiting so the service restarts on its replacement"
            ),
        }
    }
}

impl std::error::Error for BinaryReplaced {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.gone
            .as_ref()
            .map(|e| e as _)
    }
}

pub struct IndexWatch {
    projects: PathBuf,
    indexer: SearchIndexer,
    cache: CacheManager,
    events: Receiver<notify::Result<Event>>,
    timing: Timing,
    exe: RunningExe,
    pending: HashSet<PathBuf>,
    oldest_pending: Option<Instant>,
    last_event: Instant,
    full_pass_requested: bool,
    last_full_pass: Instant,
    /// None when started without a passed socket: then it never idles out.
    leases: Option<Arc<Leases>>,
    // Dropped last: the locks outlive everything that writes under them.
    _watcher: RecommendedWatcher,
    _indexer_lock: IndexerLock,
    _index_lock: ExclusiveIndexAccess,
}

/// The batching policy: flush after `quiet` without an event, or once the
/// oldest pending change waited `max_delay`.
fn flush_due(
    timing: &Timing,
    last_event: Instant,
    oldest_pending: Option<Instant>,
    now: Instant,
) -> bool {
    oldest_pending.is_some_and(|oldest| {
        now.duration_since(last_event) >= timing.quiet
            || now.duration_since(oldest) >= timing.max_delay
    })
}

/// Whether the watcher only failed to read the paths `err` names.
fn is_unreadable_path(err: &notify::Error) -> bool {
    matches!(&err.kind, notify::ErrorKind::Io(e) if e.kind() == ErrorKind::PermissionDenied)
        && !err
            .paths
            .is_empty()
}

/// Contention that outlasted the retries is a `ConfigError` when another
/// `index watch` holds the index: a restart would only collide again.
fn another_service_is_a_config_error(err: anyhow::Error, index_path: &Path) -> anyhow::Error {
    if !is_index_busy(&err) {
        return err;
    }
    match indexer_lock_held(index_path) {
        Ok(true) => err
            .context("another index watch owns this index")
            .context(ConfigError),
        Ok(false) => err,
        Err(probe) => {
            error!("Probing indexer.lock for another index watch: {probe:#}");
            err
        }
    }
}

/// Take a lock, retrying on contention only, with `LOCK_RETRY_DELAYS_MS` backoff.
fn acquire_with_retry<T>(mut acquire: impl FnMut() -> Result<T>) -> Result<T> {
    for delay in LOCK_RETRY_DELAYS_MS {
        match acquire() {
            Err(e) if is_index_busy(&e) => std::thread::sleep(Duration::from_millis(delay)),
            other => return other,
        }
    }
    acquire()
}

impl IndexWatch {
    /// Take the locks, start accepting leases on `listener`, open the index,
    /// start watching, signal readiness, then bring the index up to date with
    /// a full pass.
    pub fn start(
        projects: &Path,
        index_path: &Path,
        timing: Timing,
        listener: Option<UnixListener>,
    ) -> Result<Self> {
        if !get_config()
            .locking
            .enabled
        {
            return Err(anyhow!(
                "index watch refuses to run with locking.enabled: false, nothing would keep a second writer out"
            ))
            .context(ConfigError);
        }
        let index_lock = acquire_with_retry(|| ExclusiveIndexAccess::acquire(index_path))
            .map_err(|e| another_service_is_a_config_error(e, index_path))?;
        let indexer_lock = acquire_with_retry(|| IndexerLock::try_acquire(index_path))
            .map_err(|e| another_service_is_a_config_error(e, index_path))?;
        let exe = RunningExe::current()?;
        let leases = listener
            .map(|listener| {
                let leases = Leases::new(listener)?;
                let acceptor = leases.clone();
                std::thread::Builder::new()
                    .name("accept".into())
                    .spawn(move || acceptor.accept_loop())
                    .context("starting the accept thread")?;
                Ok::<_, anyhow::Error>(leases)
            })
            .transpose()?;

        let (indexer, cache) =
            open_or_create_indexer(index_path, WriterThreads::Fixed(INDEXING_THREADS))?;
        let mut policy = LogMergePolicy::default();
        policy.set_del_docs_ratio_before_merge(DEL_DOCS_RATIO_BEFORE_MERGE);
        indexer.set_merge_policy(Box::new(policy));

        std::fs::create_dir_all(projects)
            .with_context(|| format!("creating {}", projects.display()))?;
        let (tx, events) = channel();
        let mut watcher = notify::recommended_watcher(tx).context("creating the file watcher")?;
        watcher
            .watch(projects, RecursiveMode::Recursive)
            .with_context(|| format!("watching {}", projects.display()))?;
        sd_notify::notify(&[sd_notify::NotifyState::Ready]).context("notifying systemd")?;
        eprintln!(
            "watching {} for the index at {}",
            projects.display(),
            index_path.display()
        );

        let now = Instant::now();
        let mut watch = Self {
            projects: projects.to_path_buf(),
            indexer,
            cache,
            events,
            timing,
            exe,
            pending: HashSet::new(),
            oldest_pending: None,
            last_event: now,
            full_pass_requested: false,
            last_full_pass: now,
            leases,
            _watcher: watcher,
            _indexer_lock: indexer_lock,
            _index_lock: index_lock,
        };
        watch.full_pass()?;
        // Merges are only considered on commit, and a pass with nothing to do
        // does not commit: this one lets an old backlog start merging.
        watch
            .indexer
            .commit()?;
        if let Some(notice) = watch
            .indexer
            .merge_notice()?
        {
            eprintln!("{notice}");
        }
        Ok(watch)
    }

    /// Wait up to one tick for events, flush or run a full pass if due, then
    /// break once idle past the grace.
    pub fn step(&mut self) -> Result<ControlFlow<IdleExit>> {
        self.follow()?;
        let Some(leases) = &self.leases else {
            return Ok(ControlFlow::Continue(()));
        };
        leases.take_failure()?;
        if leases.idle_for(Instant::now())
            < self
                .timing
                .idle_grace
        {
            return Ok(ControlFlow::Continue(()));
        }
        let leases = leases.clone();
        leases.pause();
        if !self
            .pending
            .is_empty()
        {
            self.flush()?;
        }
        if leases.resume_if_wanted()? {
            return Ok(ControlFlow::Continue(()));
        }
        Ok(ControlFlow::Break(IdleExit))
    }

    /// Tell systemd it is stopping, wait for the merges, and exit 0 with the
    /// locks still held.
    fn exit_idle(self) -> Result<Infallible> {
        let Self {
            indexer,
            timing,
            _indexer_lock,
            _index_lock,
            ..
        } = self;
        sd_notify::notify(&[sd_notify::NotifyState::Stopping]).context("notifying systemd")?;
        eprintln!(
            "no MCP server held a lease for {:?}; exiting once the merges land",
            timing.idle_grace
        );
        indexer
            .wait_merging()
            .context("waiting for the merges before the idle exit")?;
        std::process::exit(0);
    }

    /// Wait up to one tick for events, then flush or run a full pass if due.
    fn follow(&mut self) -> Result<()> {
        self.exe
            .check()?;
        match self
            .events
            .recv_timeout(
                self.timing
                    .tick,
            ) {
            Ok(event) => self.handle_event(event)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the file watcher stopped"),
        }
        while let Ok(event) = self
            .events
            .try_recv()
        {
            self.handle_event(event)?;
        }

        let now = Instant::now();
        if self.full_pass_requested
            || now.duration_since(self.last_full_pass)
                >= self
                    .timing
                    .full_pass_every
        {
            return self.full_pass();
        }
        if flush_due(&self.timing, self.last_event, self.oldest_pending, now) {
            self.flush()?;
        }
        Ok(())
    }

    fn handle_event(&mut self, event: notify::Result<Event>) -> Result<()> {
        let event = match event {
            Ok(event) => event,
            Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => {
                return Err(e).context(
                    "the inotify watch limit is exhausted (fs.inotify.max_user_watches); \
                     changes are no longer seen",
                );
            }
            // The watcher goes on without that directory, and a restart would hit it again.
            Err(e) if is_unreadable_path(&e) => {
                error!("Not watching an unreadable path: {e}");
                return Ok(());
            }
            Err(e) => return Err(e).context("the file watcher failed"),
        };
        if event.need_rescan() {
            debug!("watcher asked for a rescan");
            self.full_pass_requested = true;
            return Ok(());
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return Ok(());
        }
        let structural = matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        for path in event.paths {
            if path.extension() == Some("jsonl".as_ref()) {
                self.queue([path]);
            } else if structural && path.is_dir() {
                // Files already inside a directory moved or created here fire nothing.
                let found = discover_jsonl_files_under(&path)?;
                self.queue(found);
            } else if structural {
                let known = self
                    .cache
                    .indexed_paths_under(&path);
                self.queue(known);
            }
        }
        Ok(())
    }

    /// Add `paths` to the pending set; any path, even one already pending,
    /// counts as an event for the quiet period.
    fn queue(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut queued = false;
        for path in paths {
            self.pending
                .insert(path);
            queued = true;
        }
        if queued {
            let now = Instant::now();
            self.last_event = now;
            self.oldest_pending
                .get_or_insert(now);
        }
    }

    fn flush(&mut self) -> Result<()> {
        let files: Vec<PathBuf> = self
            .pending
            .drain()
            .collect();
        self.oldest_pending = None;
        debug!("flushing {} changed files", files.len());
        self.cache
            .update_incremental(&mut self.indexer, files)
            .context("indexing changed transcripts")?;
        Ok(())
    }

    fn full_pass(&mut self) -> Result<()> {
        self.pending
            .clear();
        self.oldest_pending = None;
        self.full_pass_requested = false;
        self.last_full_pass = Instant::now();
        let discovered = discover_jsonl_files_under(&self.projects)?;
        let summary = self
            .cache
            .update_full(&mut self.indexer, discovered, &mut |_| Ok(()))
            .context("full pass over the transcripts")?;
        if summary.commits > 0 {
            eprintln!("full pass: {summary}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::Flag;
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    use tempfile::TempDir;

    const FAST: Timing = Timing {
        quiet: Duration::from_millis(100),
        max_delay: Duration::from_secs(1),
        full_pass_every: Duration::from_secs(3600),
        tick: Duration::from_millis(50),
        idle_grace: Duration::from_millis(400),
    };

    struct Env {
        temp: TempDir,
        projects: PathBuf,
        watch: IndexWatch,
    }

    fn env() -> Env {
        env_in(TempDir::new().unwrap(), None)
    }

    fn env_in(temp: TempDir, listener: Option<UnixListener>) -> Env {
        let projects = temp
            .path()
            .join("projects");
        let watch = IndexWatch::start(
            &projects,
            &temp
                .path()
                .join("idx"),
            FAST,
            listener,
        )
        .unwrap();
        Env {
            temp,
            projects,
            watch,
        }
    }

    /// A service accepting leases on a socket in a scratch dir, and that
    /// socket's path relative to the crate root, short enough for sun_path.
    fn leased_env(name: &str) -> (Env, PathBuf) {
        let temp = crate::test_support::scratch_dir(name);
        let socket = crate::test_support::relative(
            &temp
                .path()
                .join("index.sock"),
        );
        let listener = UnixListener::bind(&socket).unwrap();
        (env_in(temp, Some(listener)), socket)
    }

    /// Connect a lease and wait for its acknowledgement.
    fn lease(socket: &Path) -> UnixStream {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut ack = [0u8];
        stream
            .read_exact(&mut ack)
            .unwrap();
        assert_eq!(ack[0], LEASE_ACK);
        stream
    }

    /// Step until the loop breaks, returning how long that took; fails after `limit`.
    fn step_until_idle(watch: &mut IndexWatch, limit: Duration) -> Duration {
        let started = Instant::now();
        loop {
            if watch
                .step()
                .unwrap()
                .is_break()
            {
                return started.elapsed();
            }
            assert!(started.elapsed() < limit, "still running after {limit:?}");
        }
    }

    /// Step for `period`, failing if the loop breaks.
    fn step_for(watch: &mut IndexWatch, period: Duration) {
        let started = Instant::now();
        while started.elapsed() < period {
            step(watch);
        }
    }

    #[test]
    fn a_held_lease_keeps_the_service_and_its_close_starts_the_grace() {
        let (mut env, socket) = leased_env("watch-lease");
        let held = lease(&socket);
        step_for(&mut env.watch, FAST.idle_grace * 2);

        drop(held);
        let took = step_until_idle(&mut env.watch, FAST.idle_grace * 3);
        assert!(took >= FAST.idle_grace, "exited {took:?} after the close");
    }

    #[test]
    fn started_without_a_client_it_still_idles_out() {
        let (mut env, _socket) = leased_env("watch-noclient");
        step_until_idle(&mut env.watch, FAST.idle_grace * 3);
    }

    #[test]
    fn without_a_passed_socket_it_never_idles_out() {
        let mut env = env();
        step_for(&mut env.watch, FAST.idle_grace * 2);
    }

    #[test]
    fn a_connection_queued_while_paused_resumes_and_is_acknowledged() {
        let (env, socket) = leased_env("watch-paused");
        let leases = env
            .watch
            .leases
            .clone()
            .unwrap();
        leases.pause();
        let mut queued = UnixStream::connect(&socket).unwrap();
        queued
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut ack = [0u8];
        assert!(
            queued
                .read_exact(&mut ack)
                .is_err(),
            "control: no acknowledgement while paused"
        );
        assert!(
            leases
                .resume_if_wanted()
                .unwrap()
        );
        queued
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        queued
            .read_exact(&mut ack)
            .unwrap();
        assert_eq!(ack[0], LEASE_ACK);

        drop(queued);
        let deadline = Instant::now() + Duration::from_secs(5);
        while leases.idle_for(Instant::now()) == Duration::ZERO {
            assert!(Instant::now() < deadline, "the lease never closed");
            std::thread::sleep(Duration::from_millis(10));
        }
        leases.pause();
        assert!(
            !leases
                .resume_if_wanted()
                .unwrap(),
            "nothing open or queued: stay paused for the exit"
        );
    }

    fn append_line(path: &Path, i: usize) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(
            file,
            r#"{{"uuid":"u-{i}","sessionId":"sess","type":"user","timestamp":"2025-12-28T10:00:00Z","message":{{"role":"user","content":"line {i}"}}}}"#
        )
        .unwrap();
    }

    /// Step until `path` has `expected` entries indexed, for at most 10 s.
    fn step_until(watch: &mut IndexWatch, path: &Path, expected: Option<usize>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while watch
            .cache
            .indexed_entries(path)
            != expected
        {
            assert!(
                Instant::now() < deadline,
                "{} still at {:?}, expected {:?}",
                path.display(),
                watch
                    .cache
                    .indexed_entries(path),
                expected
            );
            step(watch);
        }
    }

    /// One step that must not end the loop.
    fn step(watch: &mut IndexWatch) {
        assert!(
            watch
                .step()
                .unwrap()
                .is_continue(),
            "idled out"
        );
    }

    #[test]
    fn follows_create_append_and_delete() {
        let mut env = env();
        let project = env
            .projects
            .join("p");
        std::fs::create_dir(&project).unwrap();
        let transcript = project.join("s.jsonl");

        append_line(&transcript, 0);
        step_until(&mut env.watch, &transcript, Some(1));
        append_line(&transcript, 1);
        step_until(&mut env.watch, &transcript, Some(2));
        std::fs::remove_file(&transcript).unwrap();
        step_until(&mut env.watch, &transcript, None);
    }

    #[test]
    fn one_flush_writes_at_most_one_segment_per_indexing_thread() {
        let mut env = env();
        env.watch
            .indexer
            .set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
        let before = env
            .watch
            .indexer
            .searchable_segments()
            .unwrap();
        let transcript = env
            .projects
            .join("s.jsonl");
        let lines: String = (0..2000)
            .map(|i| {
                format!(
                    r#"{{"uuid":"u-{i}","sessionId":"sess","type":"user","timestamp":"2025-12-28T10:00:00Z","message":{{"role":"user","content":"line {i}"}}}}"#
                ) + "\n"
            })
            .collect();
        std::fs::write(&transcript, lines).unwrap();
        step_until(&mut env.watch, &transcript, Some(2000));

        let written = env
            .watch
            .indexer
            .searchable_segments()
            .unwrap()
            - before;
        assert!(written <= INDEXING_THREADS, "{written} segments");
    }

    #[test]
    fn finds_files_inside_a_directory_moved_in() {
        let mut env = env();
        let outside = env
            .temp
            .path()
            .join("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        append_line(&outside.join("sub/s.jsonl"), 0);

        let moved = env
            .projects
            .join("moved");
        std::fs::rename(&outside, &moved).unwrap();
        step_until(&mut env.watch, &moved.join("sub/s.jsonl"), Some(1));

        let gone = env
            .temp
            .path()
            .join("gone");
        std::fs::rename(&moved, &gone).unwrap();
        step_until(&mut env.watch, &moved.join("sub/s.jsonl"), None);
    }

    #[test]
    fn an_unreadable_directory_does_not_end_the_service() {
        let mut env = env();
        let locked = env
            .projects
            .join("locked");
        std::fs::DirBuilder::new()
            .mode(0o000)
            .create(&locked)
            .unwrap();
        step_for(&mut env.watch, Duration::from_millis(500));

        let transcript = env
            .projects
            .join("s.jsonl");
        append_line(&transcript, 0);
        step_until(&mut env.watch, &transcript, Some(1));
        std::fs::remove_dir(&locked).unwrap();
    }

    #[test]
    fn a_watcher_error_naming_no_path_ends_the_service() {
        let mut env = env();
        let denied = std::io::Error::from(ErrorKind::PermissionDenied);
        assert!(
            env.watch
                .handle_event(Err(notify::Error::io(denied)))
                .is_err()
        );
    }

    #[test]
    fn rescan_recovers_changes_whose_events_were_lost() {
        let mut env = env();
        let transcript = env
            .projects
            .join("s.jsonl");
        append_line(&transcript, 0);
        std::thread::sleep(Duration::from_millis(300));
        while env
            .watch
            .events
            .try_recv()
            .is_ok()
        {}
        for _ in 0..5 {
            step(&mut env.watch);
        }
        assert_eq!(
            env.watch
                .cache
                .indexed_entries(&transcript),
            None,
            "control: with its events dropped the file stays unseen"
        );

        env.watch
            .handle_event(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)))
            .unwrap();
        step(&mut env.watch);
        assert_eq!(
            env.watch
                .cache
                .indexed_entries(&transcript),
            Some(1)
        );
    }

    #[test]
    fn flush_waits_for_quiet_or_max_delay() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        assert!(!flush_due(&FAST, t0, None, at(5000)), "nothing pending");
        assert!(!flush_due(&FAST, at(0), Some(at(0)), at(50)), "still busy");
        assert!(
            flush_due(&FAST, at(0), Some(at(0)), at(100)),
            "quiet period over"
        );
        assert!(
            flush_due(&FAST, at(950), Some(at(0)), at(1000)),
            "events keep coming, the oldest waited max_delay"
        );
    }

    #[test]
    fn lock_retry_rides_out_a_short_contention() {
        let mut attempts = 0;
        let held = acquire_with_retry(|| {
            attempts += 1;
            if attempts < 3 {
                Err(anyhow::Error::new(crate::shared::IndexBusy {
                    lock_type: crate::shared::LockType::Exclusive,
                }))
            } else {
                Ok(attempts)
            }
        })
        .unwrap();
        assert_eq!(held, 3);

        let mut attempts = 0;
        let err = acquire_with_retry(|| -> Result<()> {
            attempts += 1;
            bail!("unusable lock file")
        })
        .unwrap_err();
        assert_eq!(attempts, 1, "only contention is retried: {err}");
    }

    #[test]
    fn a_second_service_cannot_start_on_the_same_index() {
        let env = env();
        let err = IndexWatch::start(
            &env.projects,
            &env.temp
                .path()
                .join("idx"),
            FAST,
            None,
        )
        .err()
        .unwrap();
        assert!(is_index_busy(&err), "{err:#}");
        assert!(
            err.downcast_ref::<ConfigError>()
                .is_some(),
            "a restart would collide again: {err:#}"
        );
    }

    #[test]
    fn contention_without_another_service_is_not_a_config_error() {
        let temp = TempDir::new().unwrap();
        let index = temp
            .path()
            .join("idx");
        let _inline_writer = ExclusiveIndexAccess::acquire(&index).unwrap();
        let err = ExclusiveIndexAccess::acquire(&index)
            .map_err(|e| another_service_is_a_config_error(e, &index))
            .err()
            .unwrap();
        assert!(is_index_busy(&err), "{err:#}");
        assert!(
            err.downcast_ref::<ConfigError>()
                .is_none(),
            "{err:#}"
        );
    }
}
