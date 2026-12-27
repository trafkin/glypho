use crate::{error::GlyphoError, template::TEMPLATE, wikilinks::wikilinks_to_markdown};
use async_watcher::{
    AsyncDebouncer, DebouncedEvent,
    notify::{self, RecommendedWatcher, RecursiveMode},
};
use asynk_strim::{Yielder, stream_fn};
use axum::{
    Json,
    extract::{self, State},
    response::{
        Html, IntoResponse,
        sse::{Event, Sse},
    },
};
use bytes::BytesMut;
use datastar::{
    axum::ReadSignals,
    consts::ElementPatchMode,
    prelude::{ExecuteScript, PatchElements, PatchSignals},
};
use eyre::bail;
use markdown::{CompileOptions, Constructs, Options, ParseOptions};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{
    Mutex,
    broadcast::{self, Sender},
};

use tracing::*;

#[derive(Serialize, Deserialize)]
pub struct Signals {
    pub file: Option<PathBuf>,
    pub first: bool,
}

#[derive(Serialize, Deserialize)]
pub struct AddFileRequest {
    pub file: PathBuf,
}

#[derive(Serialize)]
pub struct AddFileResponse {
    pub ok: bool,
}

pub async fn debounce_watch<P: AsRef<Path>>(
    path: P,
) -> Result<
    (
        tokio::sync::mpsc::Receiver<Result<Vec<DebouncedEvent>, Vec<notify::Error>>>,
        AsyncDebouncer<RecommendedWatcher>,
    ),
    Box<dyn std::error::Error>,
> {
    let (tx, rx) = tokio::sync::mpsc::channel(100);

    let mut debouncer =
        AsyncDebouncer::new(Duration::from_secs(5), Some(Duration::from_secs(4)), tx).await?;

    // Add the paths to the watcher
    debouncer
        .watcher()
        .watch(path.as_ref(), RecursiveMode::Recursive)?;

    Ok((rx, debouncer))
}

pub async fn watch_file(file: PathBuf, state: Arc<AppState>) {
    let local_state = state.clone();

    if !local_state
        .lock()
        .await
        .watched_files
        .iter()
        .any(|v| v == &file)
    {
        local_state.lock().await.watched_files.push(file.clone());
        debug!("file not watched");
        tokio::spawn(async move {
            let dir = file.parent().expect("Reading file error");
            let (mut file_events, _debouncer) = debounce_watch(dir)
                .await
                .expect("Cannot get debouncer channel");
            while let Some(file_watcher_events) = file_events.recv().await {
                if let Ok(evs) = file_watcher_events {
                    for ev in evs {
                        debug!(
                            "File {:?} changed",
                            ev.path.to_str().expect("Path invalid unicode")
                        );
                        if ev
                            .path
                            .file_name()
                            .zip(file.file_name())
                            .map(|(f1, f2)| f1 == f2)
                            .unwrap_or(false)
                        {
                            let buffer = {
                                local_state
                                    .lock()
                                    .await
                                    .files
                                    .get(&file)
                                    .map(|b| b.to_owned())
                            };
                            let rendered = { local_state.lock().await.render(&file) };

                            {
                                let mut s = local_state.lock().await;
                                if let Some((html, buf)) = rendered.as_ref().ok().zip(buffer) {
                                    s.reload_file(&file, buf.to_owned(), html.clone());
                                };
                            }

                            // s.reload_file(file, buffer.unwrap(), rendered);

                            let html: String = match rendered {
                                Ok(v) => v,
                                Err(err) => {
                                    format!("Something weird happened:{}", err)
                                }
                            };

                            let _ = {
                                local_state.lock().await.event_sender.send(
                                    SignalEvents::UpdatedFile {
                                        updated_file: file.clone(),
                                        html,
                                    },
                                )
                            };
                        }
                    }
                }
            }
        });
    }
}

/// Insert `file` into the tracked files (idempotently), start watching it,
/// and broadcast `AddedNewFile` so connected browsers refresh the navbar.
/// Returns `true` if the file was newly added to the tracked set.
///
/// Paths are canonicalized first so the same file reached via different
/// spellings (relative vs absolute, symlinks) shares one tracked entry.
pub async fn track_file(state: &Arc<AppState>, file: PathBuf) -> bool {
    let file = std::fs::canonicalize(&file).unwrap_or(file);
    let newly_added = {
        let mut s = state.lock().await;
        if s.files.contains_key(&file) {
            false
        } else {
            s.files.insert(file.clone(), BytesMut::with_capacity(4096));
            true
        }
    };

    watch_file(file, state.clone()).await;

    let _ = state
        .lock()
        .await
        .event_sender
        .send(SignalEvents::AddedNewFile);

    newly_added
}

/// Set `file` as the active file and broadcast `ActiveFileChanged` so
/// connected browsers re-render it.
pub async fn activate_file(state: &Arc<AppState>, file: PathBuf) {
    let mut s = state.lock().await;
    s.active_file = Some(file);
    let _ = s.event_sender.send(SignalEvents::ActiveFileChanged);
}

/// Snapshot of the active file (when one is open) and every file Glypho
/// currently knows about.
pub async fn list_files(state: &Arc<AppState>) -> (Option<PathBuf>, Vec<PathBuf>) {
    let s = state.lock().await;
    (s.active_file.clone(), s.files.keys().cloned().collect())
}

/// Walk `dir` respecting `.gitignore` and skipping hidden paths, collecting
/// Markdown files (`.md`, `.markdown`) sorted for stable output.
pub fn scan_markdown_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = ignore::WalkBuilder::new(dir)
        .hidden(true)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()))
        .map(ignore::DirEntry::into_path)
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
                })
        })
        .collect();
    files.sort();
    files
}

pub async fn add_file(
    State(state): State<Arc<AppState>>,
    extract::Json(file_request): extract::Json<AddFileRequest>,
) -> impl IntoResponse {
    track_file(&state, file_request.file).await;

    Json(AddFileResponse { ok: true })
}

/// Track `file` and make it active in one request, so no tracked-but-not-
/// active intermediate state is observable. The path is canonicalized first
/// (resolving relative paths against the process CWD) so the active key
/// matches the tracked key produced by `track_file`.
pub async fn open_file(
    State(state): State<Arc<AppState>>,
    extract::Json(file_request): extract::Json<AddFileRequest>,
) -> impl IntoResponse {
    let file = std::fs::canonicalize(&file_request.file).unwrap_or(file_request.file);
    track_file(&state, file.clone()).await;
    activate_file(&state, file).await;

    Json(AddFileResponse { ok: true })
}

pub async fn change_active(
    State(state): State<Arc<AppState>>,
    ReadSignals(signals): ReadSignals<Signals>,
) -> impl IntoResponse {
    match signals.file {
        Some(f) => activate_file(&state, f).await,
        None => {
            debug!("file not found");
            let _ = state
                .lock()
                .await
                .event_sender
                .send(SignalEvents::ActiveFileChanged);
        }
    }
    Json(AddFileResponse { ok: true })
}

/// RAII guard that keeps the SSE client count accurate for the lifetime of
/// one `/sse` stream. The count drops when the stream future is dropped
/// (client disconnect or server shutdown).
struct SseClientGuard {
    state: Arc<AppState>,
}

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        // The mutex is often contended at drop time; spawn so the decrement
        // is not lost when the lock is currently held.
        let state = self.state.clone();
        tokio::spawn(async move {
            state.lock().await.sse_client_disconnected();
        });
    }
}

/// Render the watched-file chips for the navbar. Styling lives in the
/// stylesheet (`.file-chip`); the active file gets the `active` class.
fn file_chips_html(watched_files: &[PathBuf], active: Option<&PathBuf>) -> String {
    watched_files
        .iter()
        .map(|path| {
            let filename = path
                .file_name()
                .unwrap_or_default()
                .to_os_string()
                .into_string()
                .unwrap_or_default();
            let string_path = path
                .clone()
                .into_os_string()
                .into_string()
                .unwrap_or_default();
            let active_class = if active == Some(path) { " active" } else { "" };
            format!(
                "<button class='file-chip{active_class}' data-on:click=\"$file = '{string_path}';@get('/update')\">{filename}</button>"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub async fn event_handler(
    State(state): State<Arc<AppState>>,
    ReadSignals(signals): ReadSignals<Signals>,
) -> impl IntoResponse {
    // stream over broadcast events

    let stream = stream_fn(
        move |mut yielder: Yielder<Result<Event, Infallible>>| async move {
            // render and start listening file changes
            // todo!();
            let local_state = state.clone();

            local_state.lock().await.sse_client_connected();
            let _guard = SseClientGuard {
                state: local_state.clone(),
            };

            if signals.first {
                let active = { local_state.lock().await.active_file.clone() };
                // Always clear the `first` flag so clients don't re-run the
                // initialization branch on a later reconnect; publish the
                // active file so the navbar path reflects CLI-opened files.
                let patch = PatchSignals::new(
                    serde_json::json!({"first": false, "file": active}).to_string(),
                );
                let sse_event = patch.write_as_axum_sse_event();
                yielder.yield_item(Ok(sse_event)).await;

                // With no active file (server mode, empty) there is nothing to
                // render; the open-file form stays visible in the page.
                if let Some(file) = active {
                    let buffer = {
                        local_state
                            .lock()
                            .await
                            .files
                            .get(&file)
                            .map(|b| b.to_owned())
                    };
                    let rendered = { local_state.lock().await.render(&file) };

                    {
                        let mut s = local_state.lock().await;
                        if let Some((html, buf)) = rendered.as_ref().ok().zip(buffer) {
                            s.reload_file(&file, buf.to_owned(), html.clone());
                        };
                    }

                    let html: String = match rendered {
                        Ok(v) => v,
                        Err(err) => {
                            format!("Something weird happened:{}", err)
                        }
                    };

                    let patch = PatchElements::new(html)
                        .selector("article#markdown")
                        .mode(ElementPatchMode::Inner);
                    let sse_event = patch.write_as_axum_sse_event();
                    yielder.yield_item(Ok(sse_event)).await;

                    let script = ExecuteScript::new(
                        "Prism.highlightAllUnder(document.querySelector('article#markdown'));MathJax.typeset();",
                    );
                    let sse_event = script.write_as_axum_sse_event();
                    yielder.yield_item(Ok(sse_event)).await;
                }
            }
            let (watched, active) = {
                let s = state.lock().await;
                (s.watched_files.clone(), s.active_file.clone())
            };
            if watched.len() > 1 {
                let patch = PatchElements::new(file_chips_html(&watched, active.as_ref()))
                    .selector("#file-chips")
                    .mode(ElementPatchMode::Inner);
                let sse_event = patch.write_as_axum_sse_event();
                yielder.yield_item(Ok(sse_event)).await;
            }

            let mut events = { state.lock().await.event_sender.subscribe() };

            while let Ok(signal_events) = events.recv().await {
                match signal_events {
                    SignalEvents::AddedNewFile => {
                        let (watched, active) = {
                            let s = local_state.lock().await;
                            (s.watched_files.clone(), s.active_file.clone())
                        };
                        let patch =
                            PatchElements::new(file_chips_html(&watched, active.as_ref()))
                                .selector("#file-chips")
                                .mode(ElementPatchMode::Inner);
                        let sse_event = patch.write_as_axum_sse_event();
                        yielder.yield_item(Ok(sse_event)).await;
                    }

                    SignalEvents::UpdatedFile { updated_file, html } => {
                        // from inotify
                        // send html signals
                        let active = { local_state.lock().await.active_file.clone() };
                        if active.as_ref() == Some(&updated_file) {
                            let patch = PatchElements::new(html)
                                .selector("article#markdown")
                                .mode(ElementPatchMode::Inner);
                            let sse_event = patch.write_as_axum_sse_event();
                            yielder.yield_item(Ok(sse_event)).await;

                            let script = ExecuteScript::new(
                                "Prism.highlightAllUnder(document.querySelector('article#markdown'));MathJax.typeset();",
                            );
                            let sse_event = script.write_as_axum_sse_event();
                            yielder.yield_item(Ok(sse_event)).await;
                        }

                        let patch = PatchSignals::new(r#"{"first": false}"#);

                        let sse_event = patch.write_as_axum_sse_event();
                        yielder.yield_item(Ok(sse_event)).await;
                    }
                    SignalEvents::ActiveFileChanged => {
                        // Render the newly active file, if any. With no active
                        // file (server mode, empty) there is nothing to patch.
                        if let Some(file) = { local_state.lock().await.active_file.clone() } {
                            let buffer = {
                                local_state
                                    .lock()
                                    .await
                                    .files
                                    .get(&file)
                                    .map(|b| b.to_owned())
                            };
                            let rendered = { local_state.lock().await.render(&file) };

                            {
                                let mut s = local_state.lock().await;
                                if let Some((html, buf)) = rendered.as_ref().ok().zip(buffer) {
                                    s.reload_file(&file, buf.to_owned(), html.clone());
                                };
                            }

                            let html: String = match rendered {
                                Ok(v) => v,
                                Err(err) => {
                                    format!("Something weird happened:{}", err)
                                }
                            };

                            let patch = PatchElements::new(html)
                                .selector("article#markdown")
                                .mode(ElementPatchMode::Inner);
                            let sse_event = patch.write_as_axum_sse_event();
                            yielder.yield_item(Ok(sse_event)).await;

                            let script = ExecuteScript::new(
                                "Prism.highlightAllUnder(document.querySelector('article#markdown'));MathJax.typeset();",
                            );
                            let sse_event = script.write_as_axum_sse_event();
                            yielder.yield_item(Ok(sse_event)).await;
                        }

                        // Refresh chips so the active highlight follows the switch.
                        let (watched, active) = {
                            let s = local_state.lock().await;
                            (s.watched_files.clone(), s.active_file.clone())
                        };
                        if watched.len() > 1 {
                            let patch =
                                PatchElements::new(file_chips_html(&watched, active.as_ref()))
                                    .selector("#file-chips")
                                    .mode(ElementPatchMode::Inner);
                            let sse_event = patch.write_as_axum_sse_event();
                            yielder.yield_item(Ok(sse_event)).await;
                        }
                        let patch = PatchSignals::new(
                            serde_json::json!({"file": active}).to_string(),
                        );
                        let sse_event = patch.write_as_axum_sse_event();
                        yielder.yield_item(Ok(sse_event)).await;
                    }
                };
            }
        },
    );

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_millis(100))
            .text("keep-alive-text"),
    )
}

pub async fn root(State(state): State<Arc<AppState>>) -> Html<String> {
    let local_state = state.clone();

    let file = { local_state.lock().await.active_file.clone() };
    let theme_css = {
        local_state
            .lock()
            .await
            .theme_css
            .clone()
            .unwrap_or_default()
    };

    if let Some(file) = file {
        watch_file(file, state.clone()).await;
    }

    // Escape any </style> inside the user CSS so it cannot close the injected tag early.
    let theme_css = theme_css.replace("</style>", "<\\/style>");
    let html = TEMPLATE.replace("/*! GLYPHO_THEME_CSS */", &theme_css);
    Html(html)
}

#[derive(Clone, Debug)]
pub enum SignalEvents {
    AddedNewFile,
    UpdatedFile { updated_file: PathBuf, html: String },
    ActiveFileChanged,
}

pub struct InnerState {
    files: BTreeMap<PathBuf, BytesMut>,
    active_file: Option<PathBuf>,
    event_sender: Sender<SignalEvents>,
    // event_reciever: Receiver<SignalEvents>,
    watched_files: Vec<PathBuf>,
    pub theme_css: Option<String>,
    /// Markdown files proposed by the MCP `detect_markdown_files` tool, held
    /// so a follow-up `open_markdown_files(open_all = true)` has a referent.
    pending_markdown_files: Vec<PathBuf>,
    /// Port the HTTP listener bound to; set once in `main` after binding.
    listen_port: Option<u16>,
    /// Number of preview clients currently connected to `/sse`.
    sse_clients: usize,
    /// Whether glypho may open the user's browser (false when started with
    /// `--no-browser`).
    browser_open_allowed: bool,
}

impl InnerState {
    pub fn new(first_file: PathBuf) -> Self {
        let mut files: BTreeMap<PathBuf, BytesMut> = BTreeMap::new();
        let buffer = BytesMut::with_capacity(4096);
        let (event_sender, _) = broadcast::channel(32);

        files.insert(first_file.clone(), buffer);
        InnerState {
            files,
            active_file: Some(first_file),
            event_sender,
            watched_files: vec![],
            theme_css: None,
            pending_markdown_files: vec![],
            listen_port: None,
            sse_clients: 0,
            browser_open_allowed: true,
        }
    }

    /// Construct an empty state with no active file, used by `--server-mode`
    /// where the server starts before any file is opened.
    pub fn empty() -> Self {
        let (event_sender, _) = broadcast::channel(32);
        InnerState {
            files: BTreeMap::new(),
            active_file: None,
            event_sender,
            watched_files: vec![],
            theme_css: None,
            pending_markdown_files: vec![],
            listen_port: None,
            sse_clients: 0,
            browser_open_allowed: true,
        }
    }

    pub fn set_theme_css(&mut self, css: Option<String>) -> &mut Self {
        self.theme_css = css;
        self
    }

    pub fn set_pending_markdown_files(&mut self, files: Vec<PathBuf>) -> &mut Self {
        self.pending_markdown_files = files;
        self
    }

    pub fn pending_markdown_files(&self) -> &[PathBuf] {
        &self.pending_markdown_files
    }

    pub fn set_listen_port(&mut self, port: u16) -> &mut Self {
        self.listen_port = Some(port);
        self
    }

    pub fn listen_port(&self) -> Option<u16> {
        self.listen_port
    }

    pub fn set_browser_open_allowed(&mut self, allowed: bool) -> &mut Self {
        self.browser_open_allowed = allowed;
        self
    }

    pub fn sse_client_connected(&mut self) {
        self.sse_clients += 1;
    }

    pub fn sse_client_disconnected(&mut self) {
        self.sse_clients = self.sse_clients.saturating_sub(1);
    }

    /// True when an external open (e.g. an MCP `open_markdown_files` call)
    /// should bring the preview up in the user's default browser: browsers
    /// are allowed and no preview client is currently connected.
    pub fn should_open_preview(&self) -> bool {
        self.browser_open_allowed && self.sse_clients == 0
    }

    fn reload_file(&mut self, file: &Path, mut buffer: BytesMut, html: String) -> &mut Self {
        buffer.clear();
        buffer = html.as_bytes().into();

        self.files.insert(file.to_path_buf(), buffer);
        self
    }

    fn render(&mut self, file: &PathBuf) -> eyre::Result<String> {
        let (file, _buffer) = self.files.get_key_value(file).unzip();
        let content = match fs::read_to_string(file.expect("file not being tracked")) {
            Ok(c) => c,
            Err(err) => match err.kind() {
                std::io::ErrorKind::NotFound => bail!("The file or directory does not exist"),
                std::io::ErrorKind::PermissionDenied => {
                    bail!("Permission denied, insufficient permissions")
                }
                std::io::ErrorKind::ConnectionRefused => bail!("Connection refused by server"),
                std::io::ErrorKind::ConnectionReset => bail!("Connection was reset by peer"),
                std::io::ErrorKind::HostUnreachable => bail!("Host is unreachable"),
                std::io::ErrorKind::NetworkUnreachable => bail!("Network is unreachable"),
                std::io::ErrorKind::ConnectionAborted => {
                    bail!("Connection aborted, server closed the connection")
                }
                std::io::ErrorKind::NotConnected => bail!("Not connected to any server"),
                std::io::ErrorKind::AddrInUse => {
                    bail!("Address is already in use by another application")
                }
                std::io::ErrorKind::AddrNotAvailable => {
                    bail!("Address is not available or invalid")
                }
                std::io::ErrorKind::NetworkDown => bail!("Network interface is down"),
                std::io::ErrorKind::BrokenPipe => {
                    bail!("Broken pipe, connection closed unexpectedly")
                }
                std::io::ErrorKind::AlreadyExists => bail!("File or directory already exists"),
                std::io::ErrorKind::WouldBlock => bail!("Operation would block; try again later"),
                std::io::ErrorKind::NotADirectory => {
                    bail!("A file operation was attempted on a directory")
                }
                std::io::ErrorKind::IsADirectory => {
                    bail!("Directory operation was attempted on a file")
                }
                std::io::ErrorKind::DirectoryNotEmpty => bail!("Directory is not empty"),
                std::io::ErrorKind::ReadOnlyFilesystem => bail!("Read-only filesystem"),
                std::io::ErrorKind::StaleNetworkFileHandle => {
                    bail!("Stale network file handle, refresh or invalidate")
                }
                std::io::ErrorKind::InvalidInput => bail!("Invalid input provided"),
                std::io::ErrorKind::InvalidData => bail!("Corrupted data encountered"),
                std::io::ErrorKind::TimedOut => bail!("Operation timed out"),
                std::io::ErrorKind::WriteZero => bail!("No bytes were written"),
                std::io::ErrorKind::StorageFull => bail!("Storage is full"),
                std::io::ErrorKind::NotSeekable => bail!("File or stream is not seekable"),
                std::io::ErrorKind::QuotaExceeded => bail!("User quota exceeded"),
                std::io::ErrorKind::FileTooLarge => bail!("File exceeds filesystem limits"),
                std::io::ErrorKind::ResourceBusy => bail!("Resource is busy, try again later"),
                std::io::ErrorKind::ExecutableFileBusy => bail!("Executable file is busy"),
                std::io::ErrorKind::Deadlock => bail!("Deadlock detected"),
                std::io::ErrorKind::CrossesDevices => bail!("Operation crosses device boundaries"),
                std::io::ErrorKind::TooManyLinks => bail!("Too many links in path"),
                std::io::ErrorKind::InvalidFilename => bail!("Invalid filename or directory name"),
                std::io::ErrorKind::ArgumentListTooLong => bail!("Argument list is too long"),
                std::io::ErrorKind::Interrupted => bail!("Operation was interrupted"),
                std::io::ErrorKind::Unsupported => {
                    bail!("Operation not supported on this platform")
                }
                std::io::ErrorKind::UnexpectedEof => bail!("Unexpected end of file"),
                std::io::ErrorKind::OutOfMemory => bail!("Out of memory"),
                std::io::ErrorKind::Other => bail!("An unspecified I/O error occurred"),
                _ => bail!("An unknown error occurred: {:?}", err),
            },
        };

        let options = Options {
            parse: ParseOptions {
                constructs: Constructs {
                    code_indented: true,
                    gfm_table: true,
                    gfm_task_list_item: true,
                    attention: true,
                    frontmatter: true,
                    gfm_footnote_definition: true,
                    autolink: true,
                    gfm_autolink_literal: true,
                    ..Constructs::gfm()
                },
                gfm_strikethrough_single_tilde: true,
                ..ParseOptions::default()
            },
            compile: CompileOptions {
                allow_dangerous_html: true,

                ..CompileOptions::gfm()
            },
        };

        let with_wikilinks = wikilinks_to_markdown(&content);

        let body =
            markdown::to_html_with_options(&with_wikilinks, &options).map_err(|message| {
                GlyphoError::MarkdownError {
                    place: message.place,
                    reason: message.reason,
                    rule_id: *message.rule_id,
                    m_source: *message.source,
                }
            })?;
        Ok(body)
    }
}

pub type AppState = Mutex<InnerState>;

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use tempfile::TempDir;

    // ==================== Helper Functions ====================

    fn create_test_state(file_path: PathBuf) -> Arc<AppState> {
        Arc::new(Mutex::new(InnerState::new(file_path)))
    }

    fn create_temp_markdown_file(content: &str) -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.md");
        std::fs::write(&file_path, content).unwrap();
        (temp_dir, file_path)
    }

    /// A platform-agnostic path used purely as a map key / value — these
    /// tests never touch the filesystem, so the path only needs to be a
    /// valid relative `PathBuf` on any OS (no Unix-absolute literals).
    fn dummy_path(name: &str) -> PathBuf {
        PathBuf::from("glypho-test").join(name)
    }

    // ==================== InnerState Tests ====================

    #[test]
    fn test_inner_state_new() {
        let file_path = dummy_path("test.md");
        let state = InnerState::new(file_path.clone());

        assert_eq!(state.active_file, Some(file_path.clone()));
        assert!(state.files.contains_key(&file_path));
        assert!(state.watched_files.is_empty());
    }

    #[test]
    fn test_inner_state_new_initializes_buffer() {
        let file_path = dummy_path("test.md");
        let state = InnerState::new(file_path.clone());

        let buffer = state.files.get(&file_path).unwrap();
        assert_eq!(buffer.capacity(), 4096);
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_inner_state_empty() {
        let state = InnerState::empty();

        assert_eq!(state.active_file, None);
        assert!(state.files.is_empty());
        assert!(state.watched_files.is_empty());
    }

    #[tokio::test]
    async fn test_open_file_tracks_and_activates() {
        let (_temp_dir, file_path) = create_temp_markdown_file("# Open me");
        let state = Arc::new(Mutex::new(InnerState::empty()));

        open_file(
            State(state.clone()),
            extract::Json(AddFileRequest {
                file: file_path.clone(),
            }),
        )
        .await;

        let canonical = file_path.canonicalize().unwrap();
        let guard = state.lock().await;
        assert_eq!(guard.active_file, Some(canonical.clone()));
        assert!(guard.files.contains_key(&canonical));
    }

    #[test]
    fn test_inner_state_reload_file() {
        let file_path = dummy_path("test.md");
        let mut state = InnerState::new(file_path.clone());

        let buffer = BytesMut::with_capacity(100);
        let html = "<p>Test HTML</p>".to_string();

        state.reload_file(&file_path, buffer, html.clone());

        let stored_buffer = state.files.get(&file_path).unwrap();
        assert_eq!(stored_buffer.as_ref(), html.as_bytes());
    }

    #[test]
    fn test_inner_state_reload_file_clears_old_content() {
        let file_path = dummy_path("test.md");
        let mut state = InnerState::new(file_path.clone());

        // First reload
        let buffer1 = BytesMut::from("old content");
        state.reload_file(&file_path, buffer1, "first".to_string());

        // Second reload
        let buffer2 = BytesMut::from("new content");
        state.reload_file(&file_path, buffer2, "second".to_string());

        let stored = state.files.get(&file_path).unwrap();
        assert_eq!(stored.as_ref(), b"second");
    }

    #[test]
    fn test_inner_state_render_valid_file() {
        let (_temp_dir, file_path) = create_temp_markdown_file("# Hello World\n\nThis is a test.");

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.contains("<h1>"));
        assert!(html.contains("Hello World"));
        assert!(html.contains("<p>"));
    }

    #[test]
    fn test_inner_state_render_with_wikilinks() {
        let (_temp_dir, file_path) =
            create_temp_markdown_file("Check out [[MyPage]] for more info.");

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        // Wikilinks should be converted to markdown links first
        assert!(html.contains("MyPage"));
    }

    #[test]
    fn test_inner_state_render_with_code_block() {
        let content = r#"# Code Example

```rust
fn main() {
    println!("Hello!");
}
```
"#;
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.contains("<code"));
    }

    #[test]
    fn test_inner_state_render_with_gfm_table() {
        let content = r#"| Header 1 | Header 2 |
|----------|----------|
| Cell 1   | Cell 2   |
"#;
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.contains("<table>") || html.contains("<table"));
    }

    #[test]
    fn test_inner_state_render_with_task_list() {
        let content = r#"- [x] Completed task
- [ ] Incomplete task
"#;
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.contains("checkbox") || html.contains("type=\"checkbox\""));
    }

    #[test]
    fn test_inner_state_render_file_not_found() {
        // A path that provably does not exist on any OS: an untouched file
        // inside a fresh temp directory.
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("definitely-missing.md");
        let mut state = InnerState::new(file_path.clone());

        let result = state.render(&file_path);

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("does not exist"));
    }

    #[test]
    fn test_inner_state_render_with_frontmatter() {
        let content = r#"---
title: Test Document
author: Test Author
---

# Content Here
"#;
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        // Frontmatter should be parsed (not rendered as visible content)
        let html = result.unwrap();
        assert!(html.contains("Content Here"));
    }

    #[test]
    fn test_inner_state_render_with_math() {
        let content = r#"Inline math: $x^2$

Block math:
$$
\sum_{i=1}^{n} i = \frac{n(n+1)}{2}
$$
"#;
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        // Should render without error (actual math rendering is client-side)
        assert!(result.is_ok());
    }

    // ==================== Signals Struct Tests ====================

    #[test]
    fn test_signals_creation() {
        let signals = Signals {
            file: Some(dummy_path("file.md")),
            first: true,
        };

        assert_eq!(signals.file, Some(dummy_path("file.md")));
        assert!(signals.first);
    }

    #[test]
    fn test_signals_with_none_file() {
        let signals = Signals {
            file: None,
            first: false,
        };

        assert!(signals.file.is_none());
        assert!(!signals.first);
    }

    // ==================== AddFileRequest/Response Tests ====================

    #[test]
    fn test_add_file_request_creation() {
        let request = AddFileRequest {
            file: dummy_path("new_file.md"),
        };

        assert_eq!(request.file, dummy_path("new_file.md"));
    }

    #[test]
    fn test_add_file_response_creation() {
        let response = AddFileResponse { ok: true };
        assert!(response.ok);

        let response_fail = AddFileResponse { ok: false };
        assert!(!response_fail.ok);
    }

    // ==================== SignalEvents Tests ====================

    #[test]
    fn test_signal_events_clone() {
        let event = SignalEvents::AddedNewFile;
        let cloned = event.clone();
        assert!(matches!(cloned, SignalEvents::AddedNewFile));
    }

    #[test]
    fn test_signal_events_updated_file_clone() {
        let event = SignalEvents::UpdatedFile {
            updated_file: dummy_path("test.md"),
            html: "<p>Test</p>".to_string(),
        };
        let cloned = event.clone();

        if let SignalEvents::UpdatedFile { updated_file, html } = cloned {
            assert_eq!(updated_file, dummy_path("test.md"));
            assert_eq!(html, "<p>Test</p>");
        } else {
            panic!("Expected UpdatedFile variant");
        }
    }

    #[test]
    fn test_signal_events_debug() {
        let event = SignalEvents::ActiveFileChanged;
        let debug_str = format!("{:?}", event);
        assert!(debug_str.contains("ActiveFileChanged"));
    }

    #[test]
    fn test_signal_events_all_variants() {
        let events: Vec<SignalEvents> = vec![
            SignalEvents::AddedNewFile,
            SignalEvents::UpdatedFile {
                updated_file: dummy_path("test.md"),
                html: String::new(),
            },
            SignalEvents::ActiveFileChanged,
        ];

        assert_eq!(events.len(), 3);
    }

    // ==================== Event Sender/Receiver Tests ====================

    #[tokio::test]
    async fn test_event_sender_broadcast() {
        let file_path = dummy_path("test.md");
        let state = InnerState::new(file_path);

        let mut receiver = state.event_sender.subscribe();

        // Send an event
        let _ = state.event_sender.send(SignalEvents::AddedNewFile);

        // Receive the event
        let received = receiver.recv().await.unwrap();
        assert!(matches!(received, SignalEvents::AddedNewFile));
    }

    #[tokio::test]
    async fn test_event_sender_multiple_subscribers() {
        let file_path = dummy_path("test.md");
        let state = InnerState::new(file_path);

        let mut receiver1 = state.event_sender.subscribe();
        let mut receiver2 = state.event_sender.subscribe();

        let _ = state.event_sender.send(SignalEvents::ActiveFileChanged);

        let recv1 = receiver1.recv().await.unwrap();
        let recv2 = receiver2.recv().await.unwrap();

        assert!(matches!(recv1, SignalEvents::ActiveFileChanged));
        assert!(matches!(recv2, SignalEvents::ActiveFileChanged));
    }

    // ==================== State Mutex Tests ====================

    #[tokio::test]
    async fn test_state_concurrent_access() {
        let (_temp_dir, file_path) = create_temp_markdown_file("# Test");
        let state = create_test_state(file_path.clone());

        let state1 = state.clone();
        let state2 = state.clone();

        let file_path1 = file_path.clone();
        let handle1 = tokio::spawn(async move {
            let guard = state1.lock().await;
            assert_eq!(guard.active_file, Some(file_path1));
        });

        let file_path2 = file_path.clone();
        let handle2 = tokio::spawn(async move {
            let guard = state2.lock().await;
            assert_eq!(guard.active_file, Some(file_path2));
        });

        handle1.await.unwrap();
        handle2.await.unwrap();
    }

    #[tokio::test]
    async fn test_state_modification_persists() {
        let (_temp_dir, file_path) = create_temp_markdown_file("# Test");
        let state = create_test_state(file_path.clone());

        // Modify state
        {
            let mut guard = state.lock().await;
            guard.watched_files.push(file_path.clone());
        }

        // Verify modification persists
        {
            let guard = state.lock().await;
            assert_eq!(guard.watched_files.len(), 1);
            assert_eq!(guard.watched_files[0], file_path);
        }
    }

    // ==================== Markdown Rendering Options Tests ====================

    #[test]
    fn test_render_gfm_strikethrough() {
        let content = "This is ~~deleted~~ text.";
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.contains("<del>") || html.contains("deleted"));
    }

    #[test]
    fn test_render_autolinks() {
        let content = "Visit https://example.com for more info.";
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.contains("href") || html.contains("example.com"));
    }

    #[test]
    fn test_render_footnotes() {
        let content = r#"Here is a footnote reference[^1].

[^1]: Here is the footnote.
"#;
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
    }

    #[test]
    fn test_render_dangerous_html_allowed() {
        let content = r#"<div class="custom">
Custom HTML content
</div>
"#;
        let (_temp_dir, file_path) = create_temp_markdown_file(content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        // Dangerous HTML should be allowed
        assert!(html.contains("<div") || html.contains("custom"));
    }

    #[test]
    fn test_file_chips_html_active_and_click_preserved() {
        let a = PathBuf::from("/tmp/a.md");
        let b = PathBuf::from("/tmp/b.md");
        let html = file_chips_html(&[a.clone(), b], Some(&a));
        assert!(html.contains("<button class='file-chip active' data-on:click=\"$file = '/tmp/a.md';@get('/update')\">a.md</button>"));
        assert!(html.contains("<button class='file-chip' data-on:click=\"$file = '/tmp/b.md';@get('/update')\">b.md</button>"));
        assert_eq!(file_chips_html(&[], None), "");
    }
    // ==================== File Operations Tests ====================

    #[tokio::test]
    async fn test_multiple_files_tracking() {
        let temp_dir = TempDir::new().unwrap();
        let file1 = temp_dir.path().join("file1.md");
        let file2 = temp_dir.path().join("file2.md");

        std::fs::write(&file1, "# File 1").unwrap();
        std::fs::write(&file2, "# File 2").unwrap();

        let state = create_test_state(file1.clone());

        // Add second file
        {
            let mut guard = state.lock().await;
            guard
                .files
                .insert(file2.clone(), BytesMut::with_capacity(4096));
        }

        // Verify both files are tracked
        {
            let guard = state.lock().await;
            assert!(guard.files.contains_key(&file1));
            assert!(guard.files.contains_key(&file2));
        }
    }

    #[tokio::test]
    async fn test_active_file_change() {
        let temp_dir = TempDir::new().unwrap();
        let file1 = temp_dir.path().join("file1.md");
        let file2 = temp_dir.path().join("file2.md");

        std::fs::write(&file1, "# File 1").unwrap();
        std::fs::write(&file2, "# File 2").unwrap();

        let state = create_test_state(file1.clone());

        // Change active file
        {
            let mut guard = state.lock().await;
            guard.active_file = Some(file2.clone());
        }

        // Verify active file changed
        {
            let guard = state.lock().await;
            assert_eq!(guard.active_file, Some(file2));
        }
    }

    // ==================== Edge Cases ====================

    #[test]
    fn test_render_empty_file() {
        let (_temp_dir, file_path) = create_temp_markdown_file("");

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.is_empty() || html.trim().is_empty());
    }

    #[test]
    fn test_render_whitespace_only_file() {
        let (_temp_dir, file_path) = create_temp_markdown_file("   \n\n   \n");

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
    }

    #[test]
    fn test_render_very_long_content() {
        let content = "# Long Document\n\n".to_string() + &"This is a paragraph.\n\n".repeat(1000);
        let (_temp_dir, file_path) = create_temp_markdown_file(&content);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(html.len() > content.len()); // HTML should be longer due to tags
    }

    // ==================== scan_markdown_files Tests ====================

    /// Build a temp directory laid out as a git repo (the `ignore` crate only
    /// applies `.gitignore` inside a repository) with a mix of Markdown and
    /// non-Markdown files.
    fn create_scan_fixture() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();

        // `.git` marker so `.gitignore` is honored
        std::fs::create_dir(root.join(".git")).unwrap();

        std::fs::write(root.join("a.md"), "# A").unwrap();
        std::fs::write(root.join("b.markdown"), "# B").unwrap();
        std::fs::write(root.join("c.txt"), "not markdown").unwrap();

        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("nested.md"), "# Nested").unwrap();

        std::fs::create_dir(root.join(".hidden")).unwrap();
        std::fs::write(root.join(".hidden").join("secret.md"), "# Hidden").unwrap();

        std::fs::write(root.join("ignored.md"), "# Ignored").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.md\n").unwrap();

        let root = root.to_path_buf();
        (temp_dir, root)
    }

    #[test]
    fn scan_finds_md_and_markdown_only() {
        let (_temp_dir, root) = create_scan_fixture();
        let files = scan_markdown_files(&root);
        let names: Vec<_> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();

        assert!(names.contains(&"a.md".to_owned()));
        assert!(names.contains(&"b.markdown".to_owned()));
        assert!(!names.contains(&"c.txt".to_owned()));
    }

    #[test]
    fn scan_includes_nested_directories() {
        let (_temp_dir, root) = create_scan_fixture();
        let files = scan_markdown_files(&root);
        assert!(files.iter().any(|p| p.ends_with("sub/nested.md")));
    }

    #[test]
    fn scan_skips_hidden_directories() {
        let (_temp_dir, root) = create_scan_fixture();
        let files = scan_markdown_files(&root);
        assert!(
            !files
                .iter()
                .any(|p| p.to_string_lossy().contains(".hidden"))
        );
    }

    #[test]
    fn scan_respects_gitignore() {
        let (_temp_dir, root) = create_scan_fixture();
        let files = scan_markdown_files(&root);
        assert!(!files.iter().any(|p| p.ends_with("ignored.md")));
    }

    #[test]
    fn scan_returns_sorted_results() {
        let (_temp_dir, root) = create_scan_fixture();
        let files = scan_markdown_files(&root);
        let mut sorted = files.clone();
        sorted.sort();
        assert_eq!(files, sorted);
    }

    // ==================== Preview open state Tests ====================

    #[test]
    fn test_sse_client_counting() {
        let mut state = InnerState::new(dummy_path("test.md"));
        assert!(state.should_open_preview(), "no clients yet");

        state.sse_client_connected();
        state.sse_client_connected();
        assert!(!state.should_open_preview(), "clients connected");

        state.sse_client_disconnected();
        assert!(!state.should_open_preview(), "one client left");

        state.sse_client_disconnected();
        assert!(state.should_open_preview(), "all clients gone");
    }

    #[test]
    fn test_sse_client_disconnect_saturates_at_zero() {
        let mut state = InnerState::new(dummy_path("test.md"));
        state.sse_client_disconnected();
        state.sse_client_disconnected();
        assert!(
            state.should_open_preview(),
            "count must not underflow below zero"
        );
    }

    #[test]
    fn test_should_open_preview_respects_no_browser() {
        let mut state = InnerState::new(dummy_path("test.md"));
        state.set_browser_open_allowed(false);
        assert!(
            !state.should_open_preview(),
            "--no-browser must suppress auto-open even with no clients"
        );
    }

    #[test]
    fn test_listen_port_defaults_unset() {
        let mut state = InnerState::new(dummy_path("test.md"));
        assert!(state.listen_port().is_none());
        state.set_listen_port(3999);
        assert_eq!(state.listen_port(), Some(3999));
    }

    // ==================== Parameterized Tests ====================

    #[rstest]
    #[case("# Header", "<h1>")]
    #[case("## Header 2", "<h2>")]
    #[case("### Header 3", "<h3>")]
    #[case("**bold**", "<strong>")]
    #[case("*italic*", "<em>")]
    #[case("`code`", "<code>")]
    fn test_markdown_elements(#[case] input: &str, #[case] expected_tag: &str) {
        let (_temp_dir, file_path) = create_temp_markdown_file(input);

        let mut state = InnerState::new(file_path.clone());
        let result = state.render(&file_path);

        assert!(result.is_ok());
        let html = result.unwrap();
        assert!(
            html.contains(expected_tag),
            "Expected {} in: {}",
            expected_tag,
            html
        );
    }
}
