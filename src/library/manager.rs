//! Manager — the single library actor the UI and the engine talk to.
//!
//! # Why an actor
//!
//! All library work is serialized behind one task. The UI never touches a
//! `Library`, a `SqlitePool`, or a scan: it sends a [`ManagerMsg`] and awaits
//! the reply on the returned `oneshot`. This keeps three previously awkward
//! things away from callers:
//!
//! * which thread/reactor a query runs on (always the manager's tokio task);
//! * when rows may change under a read (only between messages, never during
//!   one, except for the committed snapshot a scan swaps in);
//! * how a scan is scheduled (always by the actor, never inline in a query).
//!
//! ```text
//!            UI / engine / screens
//!                    │  ManagerHandle::{artists,albums,…}().await
//!                    │  mpsc::Sender<ManagerMsg>
//!                    ▼
//!   ┌───────────────────────────────────────────────┐
//!   │ manager task (single-threaded, tokio)         │
//!   │   rx.recv() → handle one message → reply      │
//!   │                                               │
//!   │   reload_libs: open pools, swap the set       │
//!   │   start_scans: request_scan per library       │
//!   │   finish_scan: apply a ScanOutcome            │
//!   └──────────────┬────────────────────────────────┘
//!                  │ spawn (never awaited inline)
//!                  ▼
//!          scan::library(plan, force)   ← filesystem + tags + one transaction
//!                  │
//!                  └── ManagerMsg::ScanFinished(ScanOutcome)
//!
//!   ManagerEvent ──mpsc──> MEventer (gpui entity) ──cx.emit──> screens
//! ```
//!
//! The actor holds no sender to its own message channel. The `mpsc::Sender`
//! used for `ScanFinished` is cloned into `manager_thread` by [`Manager::init`]
//! and passed down explicitly, so dropping every external [`ManagerHandle`]
//! lets `rx.recv()` return `None` and the task exits.
//!
//! # Ids
//!
//! Rows inside a library database use *unprefixed* ids (`mb:…`, `folder:…`).
//! Every id leaving the manager is prefixed with `"{identifier}:"`, and every
//! id coming back in is split on the first `:` by [`Manager::route`]. Prefixing
//! happens in `re_prefix_*`; it is pure string work, no lookup.
//!
//! # Scan lifecycle
//!
//! Opening a library and scanning it are separate steps:
//!
//! 1. `open_libraries` opens every database and calls `apply_signature`.
//!    That comparison is read-only except for clearing `scan_complete` when
//!    the stored signature no longer matches the config/scanner version, so the
//!    database itself remembers "needs a scan".
//! 2. The new set is swapped in, `revision` is bumped, `LibrariesChanged` is
//!    emitted, and *then* the caller gets its reply. The UI can query
//!    immediately; a commit from the scan will fill in later.
//! 3. `start_scans` calls `request_scan` for each library. `begin_scan` mutates
//!    the actor state and decides whether a worker is spawned:
//!
//!    | state before      | `begin_scan` does            | spawn? |
//!    |-------------------|------------------------------|--------|
//!    | `Idle`/`Errored`  | → `Scanning`                 | yes    |
//!    | `Scanning`        | sets `pending = true`        | no     |
//!
//!    Setting `Scanning` *before* `rt.spawn` is what closes the race with a
//!    watcher calling `mark_dirty` while the task is still queued.
//! 4. `scan::library(plan, force = false)` checks `scan_complete`: when it is
//!    true it does the cheap stat walk and returns `Clean` without touching
//!    tags; otherwise it walks, tags, and commits in one transaction.
//! 5. `finish_scan` stores `Idle` or `Errored`, bumps `revision`,
//!    emits `LibraryUpdated`/`LibraryScanFailed`, and reports whether a
//!    `pending` change needs a follow-up scan.
//!
//! Scans are always spawned, never awaited inside the loop: awaiting one would
//! stall every query behind a filesystem walk. A scan for a library that has
//! since been reloaded away is ignored (`finish_scan` returns `false`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use bytes::Bytes;
use gpui_kit::{App, AppContext, AsyncApp, Entity, EventEmitter, Global};
use sqlx::SqlitePool;
use tokio::sync::mpsc::{self, Receiver};
use tokio::sync::oneshot;

use crate::config;
use crate::library::db::global::GlobalDb;
use crate::library::db::library::{LibraryDb, ScanSignature};
use crate::library::db::{global_db_path, library_cover_cache_dir, library_db_path};
use crate::library::offline::{OfflineHandle, OfflineLibrary};
use crate::library::{is_valid_id, scan};

use super::{
    Album, AlbumDetail, AlbumId, Artist, ArtistDetail, ArtistId, CoverId, Library, LibraryConfig,
    LibraryError, Track, TrackId,
};

#[derive(Debug)]
pub struct Manager {
    libraries: Vec<Opened>,
    /// Owned here but not used by the query surface yet. Playlist/history
    /// methods will read it; keep the connection open for them.
    _global: GlobalDb,
    /// Monotonic, bumped on every successful reload or scan commit.
    revision: u64,
    /// Forwarded to the gpui entity by [`MEventer`].
    events: mpsc::Sender<ManagerEvent>,
}

#[derive(Debug)]
struct Opened {
    config: LibraryConfig,
    library: Library,
    state: LibraryState,
    /// A change arrived while `state == Scanning`; scan again when it finishes.
    pending: bool,
}

#[derive(Debug)]
enum LibraryState {
    Idle,
    /// The last scan failed. Rows from the previous commit are still valid and
    /// remain queryable; the next scan may fix them. The message was emitted as
    /// `LibraryScanFailed`.
    Errored,
    Scanning,
}

impl Opened {
    /// Start a scan or record that one is already running. Returns `true` when
    /// the caller should spawn the worker.
    fn begin_scan(&mut self) -> bool {
        if matches!(self.state, LibraryState::Scanning) {
            self.pending = true;
            false
        } else {
            self.state = LibraryState::Scanning;
            self.pending = false;
            true
        }
    }

    fn scan_plan(&self) -> ScanPlan {
        ScanPlan {
            library: self.config.identifier().to_string(),
            config: self.config.clone(),
            handle: match &self.library {
                Library::Offline(library) => LibraryHandle::Offline(library.handle()),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ManagerHandle {
    sender: mpsc::Sender<ManagerMsg>,
}

impl Global for ManagerHandle {}

impl ManagerHandle {
    pub fn get(cx: &App) -> ManagerHandle {
        cx.global::<ManagerHandle>().clone()
    }

    pub fn get_async(cx: &AsyncApp) -> ManagerHandle {
        cx.read_global::<ManagerHandle, _>(|manager, _cx| manager.clone())
    }

    /// The gpui entity that re-emits [`ManagerEvent`]s on the main thread.
    pub fn events(cx: &App) -> Entity<MEventer> {
        cx.global::<ManagerEvents>().0.clone()
    }
}

#[derive(Debug)]
pub enum ManagerMsg {
    /// Replace the whole library set. The reply carries per-library failures;
    /// a single unreadable root never hides the libraries that did open.
    OpenLibraries(Vec<LibraryConfig>, OneshotSender<Vec<OpenFailure>>),
    GetArtists(OneshotSender<Vec<Artist>>),
    GetAlbums(OneshotSender<Vec<Album>>),
    GetTracks(OneshotSender<Vec<Track>>),
    GetArtistTracks(OneshotSender<Vec<Track>>, ArtistId),
    GetArtist(OneshotSender<ArtistDetail>, ArtistId),
    GetAlbum(OneshotSender<AlbumDetail>, AlbumId),
    GetCover {
        sender: OneshotSender<Bytes>,
        id: CoverId,
        px: u32,
    },
    GetTrackBytes(OneshotSender<Bytes>, TrackId),
    /// Sent by a spawned scan worker when `scan::library` returns.
    ScanFinished(ScanOutcome),
}

pub type OneshotSender<T> = oneshot::Sender<Result<T, LibraryError>>;

/// One library that could not be opened during a reload.
#[derive(Debug, Clone)]
pub struct OpenFailure {
    pub library: String,
    pub error: String,
}

#[derive(Debug, Clone)]
pub enum LibraryHandle {
    Offline(OfflineHandle),
}

/// Everything one scan worker needs, owned so it can outlive the actor borrow.
#[derive(Debug, Clone)]
pub struct ScanPlan {
    pub library: String,
    pub config: LibraryConfig,
    pub handle: LibraryHandle,
}

#[derive(Debug, Clone)]
pub struct ScanOutcome {
    pub library: String,
    pub result: Result<(), String>,
}

/// gpui-side forwarder. The manager task lives on tokio and cannot touch
/// `App`, so it pushes onto an `mpsc`; this entity drains that channel on the
/// main executor and re-emits each event natively.
pub struct MEventer;

impl EventEmitter<ManagerEvent> for MEventer {}

pub struct ManagerEvents(pub Entity<MEventer>);
impl Global for ManagerEvents {}

impl MEventer {
    pub fn new(cx: &mut App, mut rx: mpsc::Receiver<ManagerEvent>) -> Entity<Self> {
        cx.new(|cx| {
            cx.spawn(async move |this, cx| {
                while let Some(event) = rx.recv().await {
                    if this.update(cx, |_, cx| cx.emit(event)).is_err() {
                        break;
                    }
                }
            })
            .detach();
            Self
        })
    }
}

/// The manager's only outward-facing event surface.
///
/// Keep this coarse: screens reload a whole list rather than patching one row,
/// so extra granularity only adds stale code paths. `revision` is monotonic;
/// a screen that has already applied revision `N` can ignore everything `<= N`,
/// which coalesces the burst of events a multi-library reload produces.
#[derive(Debug, Clone)]
pub enum ManagerEvent {
    /// The library set itself changed (added, removed, or reopened).
    LibrariesChanged {
        revision: u64,
    },
    LibraryScanStarted {
        library: String,
    },
    LibraryUpdated {
        library: String,
        revision: u64,
    },
    LibraryScanFailed {
        library: String,
        error: String,
    },
}

impl Manager {
    /// Spawn the actor and install the two globals the UI needs:
    /// [`ManagerHandle`] (commands) and [`ManagerEvents`] (the forwarder).
    pub fn init(cx: &mut App, rt: tokio::runtime::Handle) -> anyhow::Result<()> {
        let (tx_msg, rx_msg) = mpsc::channel(100);
        let (tx_event, rx_event) = mpsc::channel(100);

        // The actor needs a sender to itself for `ScanFinished`; the global
        // keeps the original. Neither is stored on `Manager`.
        let scan_tx = tx_msg.clone();
        let runtime = rt.clone();
        rt.spawn(async move {
            if let Err(err) = Self::manager_thread(rx_msg, scan_tx, runtime, tx_event).await {
                tracing::error!(error = %err, "library manager stopped");
            }
        });

        let meventer = MEventer::new(cx, rx_event);
        cx.set_global(ManagerEvents(meventer));
        cx.set_global(ManagerHandle { sender: tx_msg });

        Ok(())
    }

    async fn manager_thread(
        mut rx: Receiver<ManagerMsg>,
        tx: mpsc::Sender<ManagerMsg>,
        rt: tokio::runtime::Handle,
        events: mpsc::Sender<ManagerEvent>,
    ) -> anyhow::Result<()> {
        let mut this = Manager::open(events).await?;
        while let Some(msg) = rx.recv().await {
            match msg {
                ManagerMsg::OpenLibraries(configs, reply) => {
                    // Open + swap + emit first, reply second, scan third: the
                    // UI paints the library before any filesystem walk starts.
                    let result = this.reload_libs(configs).await;
                    let started = result.is_ok();
                    _ = reply.send(result);
                    if started {
                        this.start_scans(&rt, &tx);
                    }
                }
                ManagerMsg::GetArtists(tx) => _ = tx.send(this.artists().await),
                ManagerMsg::GetAlbums(tx) => _ = tx.send(this.albums().await),
                ManagerMsg::GetTracks(tx) => _ = tx.send(this.tracks().await),
                ManagerMsg::GetArtistTracks(tx, id) => _ = tx.send(this.artist_tracks(id).await),
                ManagerMsg::GetArtist(tx, id) => _ = tx.send(this.artist(id).await),
                ManagerMsg::GetAlbum(tx, id) => _ = tx.send(this.album(id).await),
                ManagerMsg::GetCover { sender, id, px } => {
                    _ = sender.send(this.cover(id, px).await)
                }
                ManagerMsg::GetTrackBytes(tx, id) => _ = tx.send(this.track_bytes(id).await),
                ManagerMsg::ScanFinished(outcome) => {
                    let library = outcome.library.clone();
                    if this.finish_scan(outcome) {
                        // A change arrived mid-scan. Re-enter through the same
                        // path so `begin_scan` flips `Scanning` again.
                        this.request_scan(&library, &rt, &tx);
                    }
                }
            }
        }
        Ok(())
    }

    async fn open(events: mpsc::Sender<ManagerEvent>) -> anyhow::Result<Self> {
        let data_dir = config::data_dir()
            .ok_or_else(|| LibraryError::Invalid("no data directory on this system".into()))?;
        let global = GlobalDb::open(&global_db_path(&data_dir)).await?;
        Ok(Self {
            libraries: Vec::new(),
            _global: global,
            revision: 0,
            events,
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Replace every open library. Keeps the scan bookkeeping of libraries
    /// whose id survives the reload, so an in-flight scan is not duplicated.
    async fn reload_libs(
        &mut self,
        configs: Vec<LibraryConfig>,
    ) -> Result<Vec<OpenFailure>, LibraryError> {
        ensure_unique(&configs)?;

        let data_dir = config::data_dir()
            .ok_or_else(|| LibraryError::Invalid("no data directory on this system".into()))?;
        let cache_dir = config::cache_dir()
            .ok_or_else(|| LibraryError::Invalid("no cache directory on this system".into()))?;

        let (opened, failures) = load_libs(&configs, &data_dir, &cache_dir).await;

        // Drain before inserting so a library removed from the config stops
        // answering queries immediately. A `ScanFinished` for it is a no-op.
        let previous: HashMap<String, (LibraryState, bool)> = self
            .libraries
            .drain(..)
            .map(|opened| {
                (
                    opened.config.identifier().to_string(),
                    (opened.state, opened.pending),
                )
            })
            .collect();

        let mut libraries = Vec::with_capacity(opened.len());
        for mut opened in opened {
            let id = opened.config.identifier().to_string();
            if let Some((state, pending)) = previous.get(&id)
                && matches!(state, LibraryState::Scanning)
            {
                opened.state = LibraryState::Scanning;
                opened.pending = *pending;
            }
            libraries.push(opened);
        }
        self.libraries = libraries;

        for failure in &failures {
            tracing::error!(
                library = %failure.library,
                error = %failure.error,
                "library failed to open"
            );
        }

        self.revision += 1;
        self.emit(ManagerEvent::LibrariesChanged {
            revision: self.revision,
        });

        Ok(failures)
    }

    /// Kick off a scan for every open library. Called after the reload reply
    /// so the UI can paint before the first walk.
    fn start_scans(&mut self, rt: &tokio::runtime::Handle, tx: &mpsc::Sender<ManagerMsg>) {
        let ids: Vec<String> = self
            .libraries
            .iter()
            .map(|opened| opened.config.identifier().to_string())
            .collect();
        for id in ids {
            self.request_scan(&id, rt, tx);
        }
    }

    /// The one entry point for "scan this library". Mutates actor state
    /// (`begin_scan`) and spawns the worker, but never awaits the worker.
    fn request_scan(
        &mut self,
        library: &str,
        rt: &tokio::runtime::Handle,
        tx: &mpsc::Sender<ManagerMsg>,
    ) {
        let plan = {
            let Some(opened) = self
                .libraries
                .iter_mut()
                .find(|opened| opened.config.identifier() == library)
            else {
                tracing::debug!(%library, "scan requested for an unloaded library");
                return;
            };
            if !opened.begin_scan() {
                // Already scanning; `pending` is set and `finish_scan` reruns.
                return;
            }
            opened.scan_plan()
        };

        self.emit(ManagerEvent::LibraryScanStarted {
            library: library.to_string(),
        });

        let tx = tx.clone();
        rt.spawn(async move {
            let outcome = scan::library(plan, false).await;
            if tx.send(ManagerMsg::ScanFinished(outcome)).await.is_err() {
                tracing::warn!("manager stopped before a scan could report back");
            }
        });
    }

    /// Apply a finished scan. Returns `true` when a follow-up scan is needed
    /// because a change arrived while this one was running.
    fn finish_scan(&mut self, outcome: ScanOutcome) -> bool {
        let library = outcome.library;
        let (error, rerun) = {
            let Some(opened) = self
                .libraries
                .iter_mut()
                .find(|opened| opened.config.identifier() == library)
            else {
                tracing::debug!(%library, "ignoring scan for an unloaded library");
                return false;
            };

            let error = match outcome.result {
                Ok(()) => {
                    opened.state = LibraryState::Idle;
                    None
                }
                Err(error) => {
                    opened.state = LibraryState::Errored;
                    Some(error)
                }
            };

            let rerun = opened.pending;
            opened.pending = false;
            (error, rerun)
        };

        match error {
            None => {
                self.revision += 1;
                let revision = self.revision;
                self.emit(ManagerEvent::LibraryUpdated { library, revision });
            }
            Some(error) => {
                self.emit(ManagerEvent::LibraryScanFailed { library, error });
            }
        }

        rerun
    }

    /// Mark a library dirty (a watcher saw a change). Returns `true` when the
    /// caller should call [`Self::request_scan`] now.
    pub fn mark_dirty(&mut self, library: &str) -> bool {
        let Some(opened) = self
            .libraries
            .iter_mut()
            .find(|opened| opened.config.identifier() == library)
        else {
            return false;
        };
        if matches!(opened.state, LibraryState::Scanning) {
            opened.pending = true;
            false
        } else {
            true
        }
    }

    fn emit(&self, event: ManagerEvent) {
        // `try_send`: events are best-effort. The forwarder drains them every
        // frame, so a full ring means the UI is gone or wedged; dropping is
        // better than blocking the actor.
        if let Err(err) = self.events.try_send(event) {
            tracing::warn!(%err, "dropping library manager event");
        }
    }

    // ---- queries -----------------------------------------------------------
    //
    // These run on the actor, one at a time. A failing library fails the whole
    // query: `?` propagates the first error and the UI shows a load failure,
    // which is more honest than silently returning a half list.

    async fn artists(&self) -> Result<Vec<Artist>, LibraryError> {
        let mut artists = Vec::new();
        for opened in &self.libraries {
            let prefix = opened.config.identifier();
            for mut artist in opened.library.artists().await? {
                re_prefix_artist(prefix, &mut artist);
                artists.push(artist);
            }
        }
        artists.sort_by_key(|artist| artist.name.to_lowercase());
        Ok(artists)
    }

    async fn albums(&self) -> Result<Vec<Album>, LibraryError> {
        let mut albums = Vec::new();
        for opened in &self.libraries {
            let prefix = opened.config.identifier();
            for mut album in opened.library.albums().await? {
                re_prefix_album(prefix, &mut album);
                albums.push(album);
            }
        }
        albums.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| {
                    a.artist
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .cmp(&b.artist.as_deref().unwrap_or_default().to_lowercase())
                })
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        Ok(albums)
    }

    async fn tracks(&self) -> Result<Vec<Track>, LibraryError> {
        let mut tracks = Vec::new();
        for opened in &self.libraries {
            let prefix = opened.config.identifier();
            for mut track in opened.library.tracks().await? {
                re_prefix_track(prefix, &mut track);
                tracks.push(track);
            }
        }
        tracks.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| {
                    a.artist
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .cmp(&b.artist.as_deref().unwrap_or_default().to_lowercase())
                })
                .then_with(|| {
                    a.album
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .cmp(&b.album.as_deref().unwrap_or_default().to_lowercase())
                })
                .then_with(|| a.track_no.cmp(&b.track_no))
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        Ok(tracks)
    }

    async fn artist_tracks(&self, id: ArtistId) -> Result<Vec<Track>, LibraryError> {
        let artist = self.artist(id).await?;
        let mut tracks = Vec::new();
        for album in artist.albums {
            tracks.extend(self.album(album.id).await?.songs);
        }
        Ok(tracks)
    }

    async fn artist(&self, id: ArtistId) -> Result<ArtistDetail, LibraryError> {
        let (opened, rest) = self.route(id.as_str())?;
        let mut detail = opened.library.artist(&ArtistId::new(rest)).await?;
        let prefix = opened.config.identifier();
        re_prefix_artist(prefix, &mut detail.artist);
        for album in &mut detail.albums {
            re_prefix_album(prefix, album);
        }
        Ok(detail)
    }

    async fn album(&self, id: AlbumId) -> Result<AlbumDetail, LibraryError> {
        let (opened, rest) = self.route(id.as_str())?;
        let mut detail = opened.library.album(&AlbumId::new(rest)).await?;
        let prefix = opened.config.identifier();
        re_prefix_album(prefix, &mut detail.album);
        for song in &mut detail.songs {
            re_prefix_track(prefix, song);
        }
        Ok(detail)
    }

    async fn cover(&self, id: CoverId, px: u32) -> Result<Bytes, LibraryError> {
        let (opened, rest) = self.route(id.as_str())?;
        opened.library.cover(&CoverId::new(rest), px).await
    }

    async fn track_bytes(&self, id: TrackId) -> Result<Bytes, LibraryError> {
        let (opened, rest) = self.route(id.as_str())?;
        opened.library.track_bytes(&TrackId::new(rest)).await
    }

    /// Split a prefixed id into its library and the unprefixed remainder.
    fn route<'a>(&'a self, id: &str) -> Result<(&'a Opened, String), LibraryError> {
        let Some((prefix, rest)) = id.split_once(':') else {
            return Err(LibraryError::NotFound(format!(
                "unprefixed library id: {id}"
            )));
        };
        let opened = self
            .libraries
            .iter()
            .find(|opened| opened.config.identifier() == prefix)
            .ok_or_else(|| {
                LibraryError::NotFound(format!("unknown library identifier: {prefix}"))
            })?;
        Ok((opened, rest.to_string()))
    }
}

/// Open each enabled library, isolating failures per library.
async fn load_libs(
    library_configs: &[LibraryConfig],
    data_dir: &Path,
    cache_dir: &Path,
) -> (Vec<Opened>, Vec<OpenFailure>) {
    let mut libraries = Vec::new();
    let mut failures = Vec::new();

    for config in library_configs {
        let LibraryConfig::Offline {
            name,
            id,
            root,
            scan,
            enabled,
            never_split,
        } = config;
        if !*enabled {
            tracing::debug!(%id, "skipping disabled library");
            continue;
        }

        tracing::info!(%id, %name, root = %root.display(), ?scan, "opening library");
        let db_path = library_db_path(data_dir, id);
        let db = match LibraryDb::open(&db_path).await {
            Ok(db) => db,
            Err(err) => {
                failures.push(OpenFailure {
                    library: id.clone(),
                    error: err.to_string(),
                });
                continue;
            }
        };

        // Read-only signature comparison. A mismatch clears `scan_complete`,
        // which is what makes the next `scan::library(plan, false)` do a full
        // walk instead of trusting the old rows.
        if let Err(err) = db
            .apply_signature(&ScanSignature::from_config(config))
            .await
        {
            tracing::warn!(%id, %err, "could not compare scan signature; forcing a rescan");
        }

        let cache_dir = library_cover_cache_dir(cache_dir, id);
        let offline = OfflineLibrary::new(
            OfflineHandle {
                identifier: id.clone(),
                root: root.clone(),
                pool: db.pool.clone(),
                cache_dir,
            },
            *scan,
            never_split.clone(),
        );

        libraries.push(Opened {
            config: config.clone(),
            library: Library::Offline(offline),
            state: LibraryState::Idle,
            pending: false,
        });
    }

    (libraries, failures)
}

fn ensure_unique(library_configs: &[LibraryConfig]) -> Result<(), LibraryError> {
    let mut seen = HashSet::new();
    for config in library_configs {
        let id = config.identifier();
        if !is_valid_id(id) {
            return Err(LibraryError::Invalid(format!(
                "invalid library identifier '{id}': expected [a-z0-9-]+"
            )));
        }
        if !seen.insert(id.to_string()) {
            return Err(LibraryError::Invalid(format!(
                "duplicate library identifier '{id}'"
            )));
        }
    }
    Ok(())
}

impl ManagerHandle {
    /// Replace the whole library set. The reply lists per-library open
    /// failures; the UI can query successfully opened libraries immediately.
    pub async fn open_libraries(
        &self,
        configs: Vec<LibraryConfig>,
    ) -> Result<Vec<OpenFailure>, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(ManagerMsg::OpenLibraries(configs, tx))
            .await?;
        rx.await?
    }

    pub async fn artists(&self) -> Result<Vec<Artist>, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender.send(ManagerMsg::GetArtists(tx)).await?;
        rx.await?
    }

    pub async fn artist_tracks(&self, id: ArtistId) -> Result<Vec<Track>, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(ManagerMsg::GetArtistTracks(tx, id))
            .await?;
        rx.await?
    }

    pub async fn albums(&self) -> Result<Vec<Album>, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender.send(ManagerMsg::GetAlbums(tx)).await?;
        rx.await?
    }

    pub async fn tracks(&self) -> Result<Vec<Track>, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender.send(ManagerMsg::GetTracks(tx)).await?;
        rx.await?
    }

    pub async fn artist(&self, id: ArtistId) -> Result<ArtistDetail, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender.send(ManagerMsg::GetArtist(tx, id)).await?;
        rx.await?
    }

    pub async fn album(&self, id: AlbumId) -> Result<AlbumDetail, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender.send(ManagerMsg::GetAlbum(tx, id)).await?;
        rx.await?
    }

    pub async fn cover(&self, id: CoverId, px: u32) -> Result<Bytes, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(ManagerMsg::GetCover { sender: tx, id, px })
            .await?;
        rx.await?
    }

    pub async fn track_bytes(&self, id: TrackId) -> Result<Bytes, LibraryError> {
        let (tx, rx) = oneshot::channel();
        self.sender.send(ManagerMsg::GetTrackBytes(tx, id)).await?;
        rx.await?
    }
}

impl LibraryHandle {
    pub fn identifier(&self) -> &str {
        match self {
            Self::Offline(handle) => &handle.identifier,
        }
    }

    pub fn root(&self) -> &Path {
        match self {
            Self::Offline(handle) => &handle.root,
        }
    }

    pub fn pool(&self) -> &SqlitePool {
        match self {
            Self::Offline(handle) => &handle.pool,
        }
    }
}

fn re_prefix_artist(prefix: &str, artist: &mut Artist) {
    artist.id = ArtistId::new(format!("{prefix}:{}", artist.id.as_str()));
    if let Some(cover) = &artist.cover {
        artist.cover = Some(CoverId::new(format!("{prefix}:{}", cover.as_str())));
    }
}

fn re_prefix_album(prefix: &str, album: &mut Album) {
    album.id = AlbumId::new(format!("{prefix}:{}", album.id.as_str()));
    if let Some(cover) = &album.cover {
        album.cover = Some(CoverId::new(format!("{prefix}:{}", cover.as_str())));
    }
}

fn re_prefix_track(prefix: &str, track: &mut Track) {
    track.id = TrackId::new(format!("{prefix}:{}", track.id.as_str()));
    if let Some(cover) = &track.cover {
        track.cover = Some(CoverId::new(format!("{prefix}:{}", cover.as_str())));
    }
}
