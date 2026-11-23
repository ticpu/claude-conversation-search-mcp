//! MCP server state and tool dispatch.
//!
//! The server answers from the first request: indexing never runs before the
//! stdin loop. A background task brings the index up to date while an
//! existing index is searched as it stands; only with no index yet do the
//! search tools answer with a retry message carrying the progress. A failure
//! of the background task is kept for the life of the process, so it is seen
//! rather than leaving searches silently stale: while an index is open, every
//! later search, session, messages and summarize answer ends with a line
//! naming it, and only when no index could be opened is it the tool error by
//! itself. The engine lives
//! in an arc-swap snapshot shared with that task, which swaps in a fresh one
//! when it finishes.
//!
//! While the index service holds indexer.lock this server is a pure reader:
//! the background pass finds the writer lock busy and stops at once, the
//! reindex tool is left out of tools/list and refused if called, and the
//! staleness note is not shown, since the service indexes changes within
//! seconds. Whether the service runs is probed on every request and compared
//! with what tools/list last advertised; a change sends
//! notifications/tools/list_changed before the response, so the client
//! re-lists.
//!
//! Lease: `start` connects to the index service's socket under the runtime
//! dir at once. A connect only proves systemd queued it, so the background
//! task then waits up to `ACK_TIMEOUT` for the service's acknowledgement
//! byte. Acknowledged, the stream is kept as a lease, which keeps the service
//! running, and the inline pass is skipped. No socket, a refused connect, or
//! no acknowledgement runs the inline pass as if there were no service. A
//! connection still unanswered at the timeout is kept as the lease all the
//! same: the service may be waiting for merges before an idle exit with it
//! queued, and that queued connection is what starts the service again;
//! dropping it would leave this session with no service and its inline pass
//! skipped on the busy index.lock. Each request, between background runs,
//! polls the lease without blocking; EOF means the service went away (a
//! crash, a restart on a new binary), and the background task reconnects
//! once, running the inline pass once if that fails too. The lease
//! only decides whether this server indexes inline: indexer.lock stays the
//! only source of truth for tools/list, reindex and the staleness note, since
//! a service started some other way holds it without any lease.
//!
//! Service notice, decided once in `start`: it applies on Linux when a user
//! manager exists (`systemd/` under the runtime dir), the socket could not be
//! connected, indexer.lock is not held (a service started at login without a
//! socket must not trigger it), and nothing opts out: neither
//! `<index dir>/service-notice-off`, which `install --standalone` writes, nor
//! `index.service_notice: false`. The first time ever, with
//! `<index dir>/service-notice-shown` absent, the initialize result carries
//! short instructions, so Claude tells the user, and both that marker and the
//! runtime one are written. Otherwise the first tool result of each login,
//! error results included, gets one reminder line appended: its marker,
//! `claude-conversation-search/service-notice` under the runtime dir, is
//! created with create_new, so of parallel sessions one shows it. A JSON-RPC
//! error consumes nothing. Claude Code truncates long server instructions, so
//! both texts stay short. A marker that cannot be written is logged with its
//! path and the response goes out regardless. `service-notice-shown` is
//! wiped with the index, so a `cache clear` or a schema rebuild shows the
//! instructions once more; `service-notice-off` is kept.
//!
//! The engine's per-session message counts are a snapshot of
//! cache-metadata.json; it is reopened when that file's mtime changes, which
//! is every commit by whichever process writes the index.

use anyhow::Result;
use arc_swap::ArcSwapOption;
use serde_json::Value;
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};
use tracing::{debug, error};

use super::protocol::{CallToolRequest, tool_err};
use crate::shared::{
    self, IndexProgress, LEASE_ACK, SearchEngine, auto_index, get_cache_dir, get_config,
    service_notice_off_path, service_running, service_socket_path,
};

/// An open engine and the metadata mtime its session counts were read at.
pub(crate) struct LoadedEngine {
    pub(crate) engine: SearchEngine,
    metadata_mtime: Option<SystemTime>,
}

impl LoadedEngine {
    fn open(cache_dir: &Path) -> Result<Self> {
        let metadata_mtime = metadata_mtime(cache_dir);
        let (_cache, engine) = shared::open_search_engine(cache_dir)?;
        Ok(Self {
            engine,
            metadata_mtime,
        })
    }
}

/// The background indexing task as tool calls see it.
#[derive(Default)]
pub(crate) struct Indexing {
    running: AtomicBool,
    files_done: AtomicUsize,
    files_total: AtomicUsize,
    failure: ArcSwapOption<anyhow::Error>,
}

impl Indexing {
    pub(crate) fn report(&self, progress: IndexProgress) {
        self.files_total
            .store(progress.files_total, Ordering::Relaxed);
        self.files_done
            .store(progress.files_done, Ordering::Relaxed);
    }
}

/// Without unix sockets every connect fails, so no lease is ever held.
#[cfg(not(unix))]
struct UnixStream(std::convert::Infallible);

#[cfg(not(unix))]
impl UnixStream {
    fn connect(_: &Path) -> std::io::Result<Self> {
        Err(ErrorKind::Unsupported.into())
    }

    fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
        match self.0 {}
    }

    fn set_nonblocking(&self, _: bool) -> std::io::Result<()> {
        match self.0 {}
    }
}

#[cfg(not(unix))]
impl Read for &UnixStream {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        match self.0 {}
    }
}

/// How long the background task waits for the index service's acknowledgement.
const ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// The inline indexing pass, run in the background when no service holds a lease.
pub(crate) type Job = Arc<dyn Fn(&Indexing) -> Result<()> + Send + Sync>;

/// Where the index service listens and how long its acknowledgement may take.
#[derive(Clone)]
pub(crate) struct ServiceEndpoint {
    pub(crate) socket: PathBuf,
    pub(crate) ack_timeout: Duration,
}

impl ServiceEndpoint {
    /// The connection, queued by systemd or accepted by the service, if any.
    fn connect(&self) -> Option<UnixStream> {
        match UnixStream::connect(&self.socket) {
            Ok(stream) => Some(stream),
            Err(e) => {
                debug!(
                    "No index service at {}: {e}",
                    self.socket
                        .display()
                );
                None
            }
        }
    }

    /// Wait up to `ack_timeout` for the service to acknowledge `stream`.
    fn answer(&self, stream: UnixStream) -> Answer {
        let mut ack = [0u8];
        let acknowledged = match stream
            .set_read_timeout(Some(self.ack_timeout))
            .and_then(|()| (&stream).read_exact(&mut ack))
        {
            Ok(()) if ack[0] == LEASE_ACK => Ok(true),
            Ok(()) => Err(std::io::Error::other(format!(
                "unexpected byte {:#04x}",
                ack[0]
            ))),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(false),
            Err(e) => Err(e),
        }
        .and_then(|acknowledged| {
            stream
                .set_nonblocking(true)
                .map(|()| acknowledged)
        });
        match acknowledged {
            Ok(true) => Answer::Acknowledged(stream),
            Ok(false) => {
                error!(
                    "The index service at {} did not acknowledge within {:?}, indexing inline \
                     and keeping the connection",
                    self.socket
                        .display(),
                    self.ack_timeout
                );
                Answer::Pending(stream)
            }
            Err(e) => {
                error!(
                    "The index service at {} refused the lease, indexing inline: {e}",
                    self.socket
                        .display()
                );
                Answer::Refused
            }
        }
    }
}

/// What became of a connection to the index service.
enum Answer {
    /// The service holds the index locks: the stream is the lease.
    Acknowledged(UnixStream),
    /// Still unanswered after the timeout, as while the service waits for
    /// merges before an idle exit: kept, since it starts the service again.
    Pending(UnixStream),
    Refused,
}

/// What the background task needs, cloned into each run.
#[derive(Clone)]
struct Background {
    cache_dir: PathBuf,
    engine: Arc<ArcSwapOption<LoadedEngine>>,
    indexing: Arc<Indexing>,
    lease: Arc<ArcSwapOption<UnixStream>>,
    endpoint: Option<ServiceEndpoint>,
    job: Job,
}

impl Background {
    /// On a blocking thread, keep `connected` as the lease unless the service
    /// refuses it, run the job unless it acknowledged; then reopen the engine.
    fn spawn(&self, connected: impl FnOnce() -> Option<UnixStream> + Send + 'static) {
        self.indexing
            .running
            .store(true, Ordering::SeqCst);
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let answer = match (connected(), &this.endpoint) {
                (Some(stream), Some(endpoint)) => endpoint.answer(stream),
                _ => Answer::Refused,
            };
            let result = match answer {
                Answer::Acknowledged(stream) => {
                    this.lease
                        .store(Some(Arc::new(stream)));
                    Ok(())
                }
                Answer::Pending(stream) => {
                    this.lease
                        .store(Some(Arc::new(stream)));
                    (this.job)(&this.indexing)
                }
                Answer::Refused => (this.job)(&this.indexing),
            }
            .and_then(|()| {
                if index_exists(&this.cache_dir) {
                    this.engine
                        .store(Some(Arc::new(LoadedEngine::open(&this.cache_dir)?)));
                }
                Ok(())
            });
            if let Err(e) = result {
                error!("Background indexing failed: {e:#}");
                this.indexing
                    .failure
                    .store(Some(Arc::new(e)));
            }
            this.indexing
                .running
                .store(false, Ordering::SeqCst);
        });
    }

    /// Whether the held lease, if any, reached EOF or failed; it is dropped then.
    fn lease_lost(&self) -> bool {
        let Some(stream) = self
            .lease
            .load_full()
        else {
            return false;
        };
        let mut buf = [0u8; 16];
        let lost = match (&*stream).read(&mut buf) {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) if e.kind() == ErrorKind::WouldBlock => false,
            Err(e) => {
                error!("The lease on the index service failed: {e}");
                true
            }
        };
        if lost {
            self.lease
                .store(None);
        }
        lost
    }
}

pub struct McpServer {
    pub(crate) cache_dir: PathBuf,
    engine: Arc<ArcSwapOption<LoadedEngine>>,
    indexing: Arc<Indexing>,
    background: Background,
    /// Whether the service ran when tools/list last answered; None before any.
    advertised_service: Option<bool>,
    notice: Option<PendingNotice>,
}

fn metadata_mtime(cache_dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(cache_dir.join("cache-metadata.json"))
        .and_then(|m| m.modified())
        .ok()
}

fn index_exists(cache_dir: &Path) -> bool {
    cache_dir
        .join("meta.json")
        .exists()
}

/// The not-ready answer; `total` stays 0 until discovery has counted the files.
fn building_message(done: usize, total: usize) -> String {
    if total == 0 {
        return "the index is being built, retry shortly".to_string();
    }
    format!("the index is being built ({done}/{total} files), retry shortly")
}

const NOTICE_INSTRUCTIONS: &str = "The claude-conversation-search index service is not \
running, so the search index is only updated when a session starts or on reindex, and \
searches miss what was said since. Tell the user once: `claude-conversation-search install` \
sets the service up; where a package installed its units, `systemctl --user enable --now \
claude-conversation-search-index.socket` is enough, and `systemctl --user status \
claude-conversation-search-index.socket` shows its state. `claude-conversation-search install \
--standalone`, or `index.service_notice: false` in config.yaml, turns this notice off.";

const NOTICE_REMINDER: &str = "claude-conversation-search: the index service is not running; \
`claude-conversation-search install` enables it. `install --standalone` or \
`index.service_notice: false` in config.yaml silences this.";

/// The service notice still to show, decided in `start`.
struct PendingNotice {
    runtime_dir: PathBuf,
    /// No `service-notice-shown` yet: initialize carries the instructions.
    first_ever: bool,
}

impl PendingNotice {
    /// The notice due for the index at `cache_dir`, if any.
    fn due(runtime_dir: PathBuf, cache_dir: &Path, connected: bool) -> Option<Self> {
        let applies = runtime_dir
            .join("systemd")
            .is_dir()
            && !connected
            && !service_running(cache_dir)
            && !service_notice_off_path(cache_dir).exists();
        applies.then(|| Self {
            first_ever: !notice_shown_path(cache_dir).exists(),
            runtime_dir,
        })
    }

    fn login_marker(&self) -> PathBuf {
        self.runtime_dir
            .join("claude-conversation-search/service-notice")
    }
}

fn notice_shown_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("service-notice-shown")
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Create the marker at `path`; false when it already existed. A marker that
/// cannot be written is logged and reads as created, so the notice still shows.
fn claim_marker(path: &Path) -> bool {
    let created = path
        .parent()
        .map_or(Ok(()), create_private_dir)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(drop)
        });
    match created {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
        Err(e) => {
            error!("Writing the service notice marker {}: {e}", path.display());
            true
        }
    }
}

impl McpServer {
    /// Serve the configured index, updating it in the background.
    pub fn new() -> Result<Self> {
        let cache_dir = get_cache_dir()?;
        let job_dir = cache_dir.clone();
        let runtime_dir = dirs::runtime_dir();
        let endpoint = runtime_dir
            .as_ref()
            .map(|runtime| ServiceEndpoint {
                socket: service_socket_path(runtime),
                ack_timeout: ACK_TIMEOUT,
            });
        let notice_runtime_dir = runtime_dir.filter(|_| {
            cfg!(target_os = "linux")
                && get_config()
                    .index
                    .service_notice
        });
        Ok(Self::start(
            cache_dir,
            endpoint,
            notice_runtime_dir,
            Arc::new(move |indexing: &Indexing| {
                auto_index(&job_dir, &mut |progress| {
                    indexing.report(progress);
                    Ok(())
                })
            }),
        ))
    }

    /// Serve the index at `cache_dir`, opening it now if it exists, while the
    /// background task leases the service at `endpoint` or runs `job`. The
    /// service notice is considered only with `notice_runtime_dir`. Must be
    /// called within a tokio runtime.
    pub(crate) fn start(
        cache_dir: PathBuf,
        endpoint: Option<ServiceEndpoint>,
        notice_runtime_dir: Option<PathBuf>,
        job: Job,
    ) -> Self {
        let engine = Arc::new(ArcSwapOption::empty());
        if index_exists(&cache_dir) {
            match LoadedEngine::open(&cache_dir) {
                Ok(loaded) => engine.store(Some(Arc::new(loaded))),
                Err(e) => error!(
                    "Opening {} at startup, waiting for the background pass: {e:#}",
                    cache_dir.display()
                ),
            }
        }
        let indexing = Arc::new(Indexing::default());
        let connected = endpoint
            .as_ref()
            .and_then(ServiceEndpoint::connect);
        let notice = notice_runtime_dir.and_then(|runtime_dir| {
            PendingNotice::due(runtime_dir, &cache_dir, connected.is_some())
        });
        let background = Background {
            cache_dir: cache_dir.clone(),
            engine: engine.clone(),
            indexing: indexing.clone(),
            lease: Arc::new(ArcSwapOption::empty()),
            endpoint,
            job,
        };
        background.spawn(move || connected);

        Self {
            cache_dir,
            engine,
            indexing,
            background,
            advertised_service: None,
            notice,
        }
    }

    /// The initialize instructions, the first time ever the notice applies.
    pub(crate) fn take_notice_instructions(&mut self) -> Option<&'static str> {
        let notice = self
            .notice
            .take_if(|notice| notice.first_ever)?;
        claim_marker(&notice_shown_path(&self.cache_dir));
        claim_marker(&notice.login_marker());
        Some(NOTICE_INSTRUCTIONS)
    }

    /// `result` with the reminder appended when it is this login's first.
    fn with_notice_reminder(&mut self, mut result: Value) -> Value {
        let Some(notice) = self
            .notice
            .take_if(|notice| !notice.first_ever)
        else {
            return result;
        };
        if claim_marker(&notice.login_marker())
            && let Some(content) = result
                .get_mut("content")
                .and_then(Value::as_array_mut)
        {
            content.push(serde_json::json!({"type": "text", "text": NOTICE_REMINDER}));
        }
        result
    }

    /// On a lost lease, reconnect once in the background, falling back to
    /// the inline pass.
    pub(crate) fn renew_lost_lease(&self) {
        // Polled only between runs, so a loss never starts a second job beside one.
        if self
            .indexing
            .running
            .load(Ordering::SeqCst)
            || !self
                .background
                .lease_lost()
        {
            return;
        }
        let endpoint = self
            .background
            .endpoint
            .clone();
        self.background
            .spawn(move || endpoint.and_then(|endpoint| endpoint.connect()));
    }

    /// The engine to answer a tool call with, or the text of the tool error to
    /// answer instead: the background failure when no index could be opened,
    /// or that the index is not built yet.
    pub(crate) fn ready_engine(&self) -> Result<Arc<LoadedEngine>, String> {
        let failure = self
            .indexing
            .failure
            .load_full();
        let running = self
            .indexing
            .running
            .load(Ordering::SeqCst);
        let current = self
            .engine
            .load_full();
        let stale = match &current {
            Some(loaded) => loaded.metadata_mtime != metadata_mtime(&self.cache_dir),
            None => !running && index_exists(&self.cache_dir),
        };
        if stale {
            let loaded = Arc::new(LoadedEngine::open(&self.cache_dir).map_err(
                |e| match &failure {
                    Some(failure) => format!(
                        "indexing the conversations failed: {failure:#}; opening the index: {e:#}"
                    ),
                    None => format!("opening the index: {e:#}"),
                },
            )?);
            self.engine
                .store(Some(loaded.clone()));
            return Ok(loaded);
        }
        match (current, failure) {
            (Some(loaded), _) => Ok(loaded),
            (None, Some(failure)) => Err(format!("indexing the conversations failed: {failure:#}")),
            (None, None) => Err(building_message(
                self.indexing
                    .files_done
                    .load(Ordering::Relaxed),
                self.indexing
                    .files_total
                    .load(Ordering::Relaxed),
            )),
        }
    }

    /// `text` followed by the background failure line, when the pass failed.
    pub(crate) fn with_failure_note(&self, text: impl Into<String>) -> String {
        let mut text = text.into();
        if let Some(failure) = self
            .indexing
            .failure
            .load_full()
        {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!(
                "background indexing failed: {failure:#}; results may be stale"
            ));
        }
        text
    }

    /// Swap in an engine opened after this process committed.
    pub(crate) fn reload_engine(&self) -> Result<()> {
        self.engine
            .store(Some(Arc::new(LoadedEngine::open(&self.cache_dir)?)));
        Ok(())
    }

    pub(crate) fn service_running(&self) -> bool {
        service_running(&self.cache_dir)
    }

    /// Record what tools/list is about to advertise.
    pub(crate) fn advertise_tools(&mut self) -> bool {
        let running = self.service_running();
        self.advertised_service = Some(running);
        running
    }

    /// True once per change of the service state since tools/list last answered.
    pub(crate) fn take_tools_list_change(&mut self) -> bool {
        let Some(advertised) = self.advertised_service else {
            return false;
        };
        let running = self.service_running();
        self.advertised_service = Some(running);
        running != advertised
    }

    /// A tool result, error results included, carries the login's reminder;
    /// a JSON-RPC error does not.
    pub(crate) async fn handle_call_tool(&mut self, params: Value) -> Result<Value> {
        let result = self
            .dispatch_tool(params)
            .await?;
        Ok(self.with_notice_reminder(result))
    }

    async fn dispatch_tool(&mut self, params: Value) -> Result<Value> {
        let request: CallToolRequest = serde_json::from_value(params)?;
        debug!("Handling tool call: {}", request.name);

        let result = match request
            .name
            .as_str()
        {
            "search_conversations" => {
                self.tool_search_conversations(request.arguments)
                    .await?
            }
            "respawn_server" => {
                self.tool_respawn()
                    .await?
            }
            "reindex" => {
                self.tool_reindex(request.arguments)
                    .await?
            }
            "get_session_messages" => {
                self.tool_get_session_messages(request.arguments)
                    .await?
            }
            "summarize_session" => {
                self.tool_summarize_session(request.arguments)
                    .await?
            }
            "get_messages" => {
                self.tool_get_messages(request.arguments)
                    .await?
            }
            _ => {
                return tool_err(format!("Unknown tool: {}", request.name));
            }
        };

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, mpsc};
    use std::time::{Duration, Instant};

    #[test]
    fn building_message_omits_counts_until_the_files_are_counted() {
        assert_eq!(
            building_message(0, 0),
            "the index is being built, retry shortly"
        );
        assert_eq!(
            building_message(800, 6337),
            "the index is being built (800/6337 files), retry shortly"
        );
    }

    fn write_session(dir: &Path, session: &str) -> PathBuf {
        let path = dir.join(format!("{session}.jsonl"));
        std::fs::write(
            &path,
            format!(
                r#"{{"uuid":"{session}-u","sessionId":"{session}","type":"user","timestamp":"2025-12-28T10:00:00Z","message":{{"role":"user","content":"hello {session}"}}}}"#
            ) + "\n",
        )
        .unwrap();
        path
    }

    fn build_index(index: &Path, files: Vec<PathBuf>) -> Result<()> {
        let (mut indexer, mut cache) =
            shared::open_or_create_indexer(index, shared::WriterThreads::PerCore)?;
        cache.update_incremental(&mut indexer, files)?;
        Ok(())
    }

    /// The text and isError flag of a get_messages call for `id`.
    async fn get_message(server: &mut McpServer, id: &str) -> (String, bool) {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"get_messages","arguments":{{"ids":["{id}"]}}}}}}"#
        );
        let out = server
            .process_line(&line)
            .await
            .unwrap();
        let value: Value = serde_json::from_str(
            out.last()
                .unwrap(),
        )
        .unwrap();
        let result = &value["result"];
        (
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("no tool result in {value}"))
                .to_string(),
            result["isError"] == Value::Bool(true),
        )
    }

    async fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn answers_while_the_first_index_is_built() {
        let temp = tempfile::TempDir::new().unwrap();
        let index = temp
            .path()
            .join("idx");
        let transcript = write_session(temp.path(), "sess-a");
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let job_index = index.clone();
        let mut server = McpServer::start(
            index.clone(),
            None,
            None,
            Arc::new(move |indexing: &Indexing| {
                indexing.report(IndexProgress {
                    files_done: 3,
                    files_total: 10,
                });
                gate.lock()
                    .unwrap()
                    .recv()?;
                build_index(&job_index, vec![transcript.clone()])
            }),
        );

        let out = server
            .process_line(r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#)
            .await
            .unwrap();
        assert!(out[0].contains("serverInfo"), "{out:?}");

        let indexing = server
            .indexing
            .clone();
        wait_until(|| {
            indexing
                .files_total
                .load(Ordering::Relaxed)
                == 10
        })
        .await;
        let (text, is_error) = get_message(&mut server, "sess-a-u").await;
        assert!(is_error);
        assert_eq!(text, "the index is being built (3/10 files), retry shortly");

        release
            .send(())
            .unwrap();
        wait_until(|| {
            !indexing
                .running
                .load(Ordering::SeqCst)
        })
        .await;
        let (text, is_error) = get_message(&mut server, "sess-a-u").await;
        assert!(!is_error, "{text}");
        assert!(text.contains("hello sess-a"), "{text}");
    }

    #[tokio::test]
    async fn an_existing_index_is_searched_while_the_pass_runs() {
        let temp = tempfile::TempDir::new().unwrap();
        let index = temp
            .path()
            .join("idx");
        build_index(&index, vec![write_session(temp.path(), "sess-a")]).unwrap();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let mut server = McpServer::start(
            index,
            None,
            None,
            Arc::new(move |_: &Indexing| {
                Ok(gate
                    .lock()
                    .unwrap()
                    .recv()?)
            }),
        );

        let (text, is_error) = get_message(&mut server, "sess-a-u").await;
        assert!(!is_error, "{text}");
        assert!(text.contains("hello sess-a"), "{text}");
        release
            .send(())
            .unwrap();
    }

    /// A server whose background pass on `index` failed with a two-level chain.
    async fn server_after_failed_pass(index: PathBuf) -> McpServer {
        let server = McpServer::start(
            index,
            None,
            None,
            Arc::new(|_: &Indexing| {
                Err(anyhow::anyhow!("No space left on device").context("committing chunk"))
            }),
        );
        wait_idle(&server).await;
        server
    }

    async fn wait_idle(server: &McpServer) {
        let indexing = server
            .indexing
            .clone();
        wait_until(|| {
            !indexing
                .running
                .load(Ordering::SeqCst)
        })
        .await;
    }

    #[tokio::test]
    async fn a_background_failure_without_an_index_is_the_tool_error() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut server = server_after_failed_pass(
            temp.path()
                .join("idx"),
        )
        .await;

        for _ in 0..2 {
            let (text, is_error) = get_message(&mut server, "sess-a-u").await;
            assert!(is_error);
            assert_eq!(
                text,
                "indexing the conversations failed: committing chunk: No space left on device"
            );
        }
    }

    #[tokio::test]
    async fn a_background_failure_is_noted_on_answers_from_the_open_index() {
        let temp = tempfile::TempDir::new().unwrap();
        let index = temp
            .path()
            .join("idx");
        build_index(&index, vec![write_session(temp.path(), "sess-a")]).unwrap();
        let mut server = server_after_failed_pass(index).await;

        for _ in 0..2 {
            let (text, is_error) = get_message(&mut server, "sess-a-u").await;
            assert!(!is_error, "{text}");
            assert!(text.contains("hello sess-a"), "{text}");
            assert!(
                text.ends_with(
                    "\nbackground indexing failed: committing chunk: No space left on device; results may be stale"
                ),
                "{text}"
            );
        }
    }

    #[cfg(unix)]
    mod notice {
        use super::*;
        use crate::test_support::{relative, scratch_dir};
        use std::os::unix::net::UnixListener;
        use tempfile::TempDir;

        const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#;
        const GET_MESSAGES: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_messages","arguments":{"ids":["x"]}}}"#;
        const UNKNOWN_TOOL: &str =
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nope"}}"#;
        const BAD_PARAMS: &str =
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"arguments":{}}}"#;

        /// A runtime dir with a user manager and an empty index, in scratch.
        struct Login {
            temp: TempDir,
            runtime: PathBuf,
            index: PathBuf,
        }

        fn login(name: &str) -> Login {
            let temp = scratch_dir(name);
            let runtime = temp
                .path()
                .join("run");
            std::fs::create_dir_all(runtime.join("systemd")).unwrap();
            let index = temp
                .path()
                .join("idx");
            build_index(&index, Vec::new()).unwrap();
            Login {
                temp,
                runtime,
                index,
            }
        }

        impl Login {
            fn server(&self, endpoint: Option<ServiceEndpoint>) -> McpServer {
                McpServer::start(
                    self.index
                        .clone(),
                    endpoint,
                    Some(
                        self.runtime
                            .clone(),
                    ),
                    Arc::new(|_: &Indexing| Ok(())),
                )
            }

            fn login_marker(&self) -> PathBuf {
                self.runtime
                    .join("claude-conversation-search/service-notice")
            }

            fn new_login(&self) {
                std::fs::remove_file(self.login_marker()).unwrap();
            }
        }

        async fn send(server: &mut McpServer, line: &str) -> Value {
            let out = server
                .process_line(line)
                .await
                .unwrap();
            serde_json::from_str(
                out.last()
                    .unwrap(),
            )
            .unwrap()
        }

        fn reminders(response: &Value) -> usize {
            response["result"]["content"]
                .as_array()
                .unwrap_or_else(|| panic!("no tool result in {response}"))
                .iter()
                .filter(|item| item["text"] == NOTICE_REMINDER)
                .count()
        }

        /// Nothing in initialize, nothing on tool results, no marker written.
        async fn assert_quiet(login: &Login, server: &mut McpServer) {
            let init = send(server, INITIALIZE).await;
            assert!(init["result"]["instructions"].is_null(), "{init}");
            assert_eq!(reminders(&send(server, UNKNOWN_TOOL).await), 0);
            assert_eq!(reminders(&send(server, GET_MESSAGES).await), 0);
            assert!(!notice_shown_path(&login.index).exists());
            assert!(
                !login
                    .login_marker()
                    .exists()
            );
        }

        #[tokio::test]
        async fn the_first_time_initialize_carries_the_instructions_once() {
            let login = login("notice-first");
            let mut server = login.server(None);
            let init = send(&mut server, INITIALIZE).await;
            assert_eq!(init["result"]["instructions"], NOTICE_INSTRUCTIONS);
            assert!(notice_shown_path(&login.index).exists());
            assert!(
                login
                    .login_marker()
                    .exists()
            );
            assert_eq!(reminders(&send(&mut server, GET_MESSAGES).await), 0);

            // A second session of the same login says nothing.
            let mut second = login.server(None);
            let init = send(&mut second, INITIALIZE).await;
            assert!(init["result"]["instructions"].is_null(), "{init}");
            assert_eq!(reminders(&send(&mut second, UNKNOWN_TOOL).await), 0);
            assert_eq!(reminders(&send(&mut second, GET_MESSAGES).await), 0);
        }

        #[tokio::test]
        async fn a_new_login_gets_one_reminder_on_its_first_tool_result() {
            let login = login("notice-login");
            send(&mut login.server(None), INITIALIZE).await;
            login.new_login();

            let mut server = login.server(None);
            let init = send(&mut server, INITIALIZE).await;
            assert!(init["result"]["instructions"].is_null(), "{init}");
            let error = send(&mut server, BAD_PARAMS).await;
            assert!(error["error"].is_object(), "{error}");
            assert!(
                !login
                    .login_marker()
                    .exists(),
                "a JSON-RPC error consumes nothing"
            );
            let first = send(&mut server, UNKNOWN_TOOL).await;
            assert_eq!(first["result"]["isError"], true);
            assert_eq!(reminders(&first), 1);
            assert_eq!(reminders(&send(&mut server, GET_MESSAGES).await), 0);

            let mut second = login.server(None);
            send(&mut second, INITIALIZE).await;
            assert_eq!(reminders(&send(&mut second, GET_MESSAGES).await), 0);
        }

        #[tokio::test]
        async fn no_user_manager_no_notice() {
            let login = login("notice-nosystemd");
            std::fs::remove_dir(
                login
                    .runtime
                    .join("systemd"),
            )
            .unwrap();
            let mut server = login.server(None);
            assert_quiet(&login, &mut server).await;
        }

        #[tokio::test]
        async fn the_opt_out_marker_silences_it() {
            let login = login("notice-off");
            std::fs::write(service_notice_off_path(&login.index), "").unwrap();
            let mut server = login.server(None);
            assert_quiet(&login, &mut server).await;
        }

        #[tokio::test]
        async fn a_connectable_socket_silences_it() {
            let login = login("notice-socket");
            let socket = relative(
                &login
                    .temp
                    .path()
                    .join("index.sock"),
            );
            let _listener = UnixListener::bind(&socket).unwrap();
            let mut server = login.server(Some(ServiceEndpoint {
                socket,
                ack_timeout: Duration::from_millis(50),
            }));
            assert_quiet(&login, &mut server).await;
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_service_holding_the_index_silences_it() {
            let login = login("notice-held");
            let _service = shared::IndexerLock::try_acquire(&login.index).unwrap();
            let mut server = login.server(None);
            assert_quiet(&login, &mut server).await;
        }
    }

    #[cfg(unix)]
    mod lease {
        use super::*;
        use crate::test_support::{relative, scratch_dir};
        use std::io::Write;
        use std::os::unix::net::UnixListener;

        const PING: &str = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        /// A server on an empty index whose inline passes are counted, leasing
        /// at `socket` with a short acknowledgement timeout.
        fn counted_server(index: PathBuf, socket: PathBuf) -> (McpServer, Arc<AtomicUsize>) {
            let passes = Arc::new(AtomicUsize::new(0));
            let counter = passes.clone();
            let server = McpServer::start(
                index,
                Some(ServiceEndpoint {
                    socket,
                    ack_timeout: Duration::from_millis(200),
                }),
                None,
                Arc::new(move |_: &Indexing| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
            );
            (server, passes)
        }

        /// The next queued connection, acknowledged as the service does;
        /// panics when none arrives within a few seconds.
        fn acknowledge(listener: &UnixListener) -> UnixStream {
            listener
                .set_nonblocking(true)
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "no connection to acknowledge");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            stream
                .write_all(&[LEASE_ACK])
                .unwrap();
            stream
        }

        fn holds_lease(server: &McpServer) -> bool {
            server
                .background
                .lease
                .load()
                .is_some()
        }

        #[tokio::test]
        async fn without_a_socket_the_pass_runs_inline() {
            let temp = scratch_dir("lease-none");
            let socket = relative(
                &temp
                    .path()
                    .join("index.sock"),
            );
            let (server, passes) = counted_server(
                temp.path()
                    .join("idx"),
                socket,
            );
            wait_idle(&server).await;
            assert_eq!(passes.load(Ordering::SeqCst), 1);
            assert!(!holds_lease(&server));
        }

        #[tokio::test]
        async fn an_acknowledged_lease_skips_the_inline_pass() {
            let temp = scratch_dir("lease-ack");
            let socket = relative(
                &temp
                    .path()
                    .join("index.sock"),
            );
            let listener = UnixListener::bind(&socket).unwrap();
            let (mut server, passes) = counted_server(
                temp.path()
                    .join("idx"),
                socket,
            );
            let _service_side = acknowledge(&listener);
            wait_idle(&server).await;
            assert!(holds_lease(&server));

            server
                .process_line(PING)
                .await
                .unwrap();
            wait_idle(&server).await;
            assert_eq!(passes.load(Ordering::SeqCst), 0);
            assert!(holds_lease(&server), "a live lease is kept");
        }

        #[tokio::test]
        async fn an_unacknowledged_connection_indexes_inline_and_is_kept() {
            let temp = scratch_dir("lease-silent");
            let socket = relative(
                &temp
                    .path()
                    .join("index.sock"),
            );
            // Bound but never accepting: systemd queued it, the service is busy.
            let listener = UnixListener::bind(&socket).unwrap();
            let (mut server, passes) = counted_server(
                temp.path()
                    .join("idx"),
                socket,
            );
            wait_idle(&server).await;
            assert_eq!(passes.load(Ordering::SeqCst), 1);
            assert!(holds_lease(&server), "the queued connection is kept");

            // The service comes back and answers the queued connection late.
            let _service_side = acknowledge(&listener);
            server
                .process_line(PING)
                .await
                .unwrap();
            wait_idle(&server).await;
            assert_eq!(passes.load(Ordering::SeqCst), 1);
            assert!(holds_lease(&server));
        }

        #[tokio::test]
        async fn a_lease_lost_mid_session_reconnects_then_indexes_inline() {
            let temp = scratch_dir("lease-lost");
            let socket = relative(
                &temp
                    .path()
                    .join("index.sock"),
            );
            let listener = UnixListener::bind(&socket).unwrap();
            let (mut server, passes) = counted_server(
                temp.path()
                    .join("idx"),
                socket.clone(),
            );
            drop(acknowledge(&listener));
            wait_idle(&server).await;

            // The service restarted: the reconnect is acknowledged.
            server
                .process_line(PING)
                .await
                .unwrap();
            let service_side = acknowledge(&listener);
            wait_idle(&server).await;
            assert_eq!(passes.load(Ordering::SeqCst), 0);
            assert!(holds_lease(&server));

            // The service is gone for good: the reconnect fails, the pass runs.
            drop(service_side);
            drop(listener);
            std::fs::remove_file(&socket).unwrap();
            server
                .process_line(PING)
                .await
                .unwrap();
            wait_idle(&server).await;
            assert_eq!(passes.load(Ordering::SeqCst), 1);
            assert!(!holds_lease(&server));
        }
    }
}
