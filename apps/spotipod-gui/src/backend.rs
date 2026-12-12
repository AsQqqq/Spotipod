//! Owns `Spotipod` on the tokio runtime. The iPod page sends `Cmd`s (JSON over IPC) and
//! receives JSON messages: `state`, `library` and `list`.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use serde::Deserialize;
use serde_json::{Value, json};
use spotipod_core::{
    About, Album, Event, Library, OutputDevice, PlaybackState, Playlist, Settings, Spotipod,
    Status, Track, telemetry,
};
use tokio::sync::{Semaphore, mpsc};

use crate::login_item;

/// Tracks resolved per batch; the page asks for the next one while scrolling.
const BATCH: usize = 200;
/// Lists fetched in parallel by the background warm-up.
const WARM_CONCURRENCY: usize = 4;
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Background update re-check while the app stays open; the first check runs on `Ready`.
#[cfg(target_os = "macos")]
const UPDATE_CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const RELEASE_API: &str = "https://api.github.com/repos/AsQqqq/Spotipod/releases/latest";
const RELEASE_ASSET_PREFIX: &str = "https://github.com/AsQqqq/Spotipod/releases/download/";

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Cmd {
    /// Page loaded: resend everything.
    Ready,
    Login,
    /// Abort an in-progress browser login and return to the Sources menu.
    CancelLogin,
    Logout,
    /// Show a list (playlist / album / liked songs context URI).
    Open {
        context: String,
        name: String,
    },
    /// Load the next batch of a list.
    More {
        context: String,
    },
    /// Play a loaded track of a list.
    Play {
        context: String,
        index: usize,
    },
    PlayPause,
    Next,
    Prev,
    Seek {
        ms: u32,
    },
    Volume {
        value: u8,
    },
    SetSettings {
        settings: Settings,
    },
    SetUiScale {
        scale: f64,
    },
    ResetSettings,
    RefreshOutputs,
    /// System output device id.
    SetOutput {
        id: String,
    },
    CheckForUpdates,
    InstallUpdate {
        version: String,
    },
    /// Scan the Local Music folder and send its playlists.
    LocalScan,
    /// Let the user pick a new Local Music folder, then rescan.
    LocalPickFolder,
    /// Remember the source the user navigated into ("spotify" | "local").
    SetSource {
        source: String,
    },
    /// Like the current Spotify track, or remove the like (long press on Select).
    ToggleLike,
    /// Settings > Launch at Login and the menu bar item's menu.
    SetLaunchAtLogin {
        enabled: bool,
    },
    /// Window closing: stop cleanly.
    #[serde(skip)]
    Quit,
}

/// Startup order: loading screen -> auth -> preload -> menu.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Starting,
    NeedLogin,
    Authorizing,
    Preparing,
    Ready,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::NeedLogin => "need_login",
            Self::Authorizing => "authorizing",
            Self::Preparing => "preparing",
            Self::Ready => "ready",
        }
    }
}

#[derive(Default)]
struct Data {
    phase: Phase,
    /// Loading screen line.
    progress: String,
    /// Last status / error line.
    status: String,
    playback: PlaybackState,
    outputs: Vec<OutputDevice>,
    settings: Settings,
    ui_scale: f64,
    about: Option<About>,
    playlists: Vec<Playlist>,
    albums: Vec<Album>,
    liked: Option<String>,
    /// URIs in Liked Songs, once loaded: the current track's like state.
    liked_tracks: Option<HashSet<String>>,
    launch_at_login: bool,
    /// Track lists by context URI.
    lists: HashMap<String, TrackList>,
    /// Local Music grouped into playlists (the last scan).
    local_playlists: Vec<spotipod_core::local::LocalPlaylist>,
    /// Source to restore on launch ("spotify" | "local").
    last_source: Option<String>,
    /// Lists being fetched (open or warm-up), so each is fetched once.
    fetching: HashSet<String>,
    /// Bumped on logout; fetches of an older session are dropped.
    epoch: u64,
    library: Option<Library>,
    update_version: Option<String>,
    update_url: Option<String>,
    update_digest: Option<String>,
    update_status: String,
    update_message: Option<String>,
}

struct TrackList {
    name: String,
    uris: Vec<String>,
    tracks: Vec<Track>,
    /// URIs before this index are resolved (or skipped as unavailable).
    next: usize,
    loading: bool,
}

impl TrackList {
    fn can_load_more(&self) -> bool {
        !self.loading && self.next < self.uris.len()
    }

    /// `list` message with tracks from `offset`.
    fn message(&self, context: &str, offset: usize) -> Value {
        json!({
            "type": "list",
            "context": context,
            "name": self.name,
            "total": self.uris.len(),
            "offset": offset,
            "done": self.next >= self.uris.len(),
            "tracks": self.tracks[offset.min(self.tracks.len())..]
                .iter()
                .map(track_json)
                .collect::<Vec<_>>(),
        })
    }
}

/// Delivers a JSON message to the page.
pub type Sink = Box<dyn Fn(String) + Send + Sync>;

/// Starts the runtime thread. The returned receiver yields once `Spotipod` has stopped.
pub fn spawn(sink: Sink) -> (mpsc::UnboundedSender<Cmd>, std::sync::mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(run(rx, sink));
        _ = done_tx.send(());
    });
    (tx, done_rx)
}

struct Ctx {
    data: Mutex<Data>,
    sink: Sink,
}

impl Ctx {
    fn send(&self, msg: Value) {
        (self.sink)(msg.to_string());
    }

    /// Mutates the data and pushes the new `state`.
    fn update(&self, f: impl FnOnce(&mut Data)) {
        let msg = {
            let mut d = self.data.lock().unwrap();
            f(&mut d);
            state_json(&d)
        };
        telemetry::state(msg.clone());
        self.send(msg);
    }

    fn status(&self, msg: impl Into<String>) {
        let msg = msg.into();
        log::info!("{msg}");
        self.update(|d| d.status = msg);
    }

    fn report<T, E: std::fmt::Display>(&self, r: Result<T, E>) -> Option<T> {
        r.map_err(|e| self.status(format!("error: {e}"))).ok()
    }

    fn progress(&self, msg: impl Into<String>) {
        let msg = msg.into();
        self.update(|d| d.progress = msg);
    }

    fn send_library(&self) {
        let msg = library_json(&self.data.lock().unwrap());
        self.send(msg);
    }
}

async fn run(mut rx: mpsc::UnboundedReceiver<Cmd>, sink: Sink) {
    tokio::spawn(telemetry::serve());
    let ctx = Arc::new(Ctx {
        data: Mutex::default(),
        sink,
    });
    #[cfg(target_os = "macos")]
    tokio::spawn(update_timer(ctx.clone()));
    let mut sp = match Spotipod::from_default_paths() {
        Ok(sp) => sp,
        Err(e) => {
            ctx.status(format!("init failed: {e}"));
            return;
        }
    };
    let mut events = sp.subscribe();
    let settings = sp.settings();
    let ui_scale = sp.ui_scale();
    let last_source = sp.last_source().map(str::to_owned);
    ctx.update(|d| {
        d.settings = settings;
        d.ui_scale = ui_scale;
        d.last_source = last_source;
        d.launch_at_login = login_item::is_enabled();
    });

    // The loading screen is already up; now auth.
    if sp.has_cached_credentials() {
        ctx.update(|d| {
            d.phase = Phase::Authorizing;
            d.progress = "Connecting".into();
        });
        let started = Instant::now();
        if ctx.report(sp.start().await).is_some() {
            telemetry::load("boot", "connect", 0, started);
            on_ready(&ctx, &mut sp).await;
        } else {
            need_login(&ctx);
        }
    } else {
        ctx.update(|d| d.phase = Phase::NeedLogin);
    }

    // Browser login runs in a cancelable task so the UI stays responsive and the
    // user can back out; the access token (or error) comes back on this channel.
    let (login_tx, mut login_rx) = mpsc::unbounded_channel::<std::result::Result<String, String>>();
    let mut login_task: Option<tokio::task::JoinHandle<()>> = None;

    // Local playback advances on its own audio thread (no events), so poll its
    // state while it is the active source to reflect position and track changes.
    let mut local_poll = tokio::time::interval(Duration::from_millis(500));

    // The shared volume is changed on every wheel step; persist it debounced.
    let mut volume_save = tokio::time::interval(Duration::from_secs(2));
    let mut saved_volume = sp.volume();

    loop {
        tokio::select! {
            _ = local_poll.tick() => {
                if sp.local_active() {
                    let state = sp.state();
                    ctx.update(|d| d.playback = state);
                }
            }
            _ = volume_save.tick() => {
                if sp.volume() != saved_volume {
                    saved_volume = sp.volume();
                    ctx.report(sp.save());
                }
            }
            cmd = rx.recv() => match cmd {
                Some(Cmd::Quit) | None => break,
                Some(Cmd::Login) => {
                    if let Some(task) = login_task.take() {
                        task.abort();
                    }
                    ctx.update(|d| {
                        d.phase = Phase::Authorizing;
                        d.progress = "Log in in your browser".into();
                    });
                    let tx = login_tx.clone();
                    login_task = Some(tokio::spawn(async move {
                        let result = spotipod_core::auth::oauth_token(true)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx.send(result);
                    }));
                }
                Some(Cmd::CancelLogin) => {
                    if let Some(task) = login_task.take() {
                        task.abort();
                    }
                    need_login(&ctx);
                }
                Some(cmd) => handle(&ctx, &mut sp, cmd).await,
            },
            login = login_rx.recv() => {
                login_task = None;
                if let Some(result) = login {
                    match result {
                        Ok(token) => {
                            ctx.update(|d| {
                                d.phase = Phase::Preparing;
                                d.progress = "Connecting".into();
                            });
                            if ctx.report(sp.connect_with_token(token).await).is_some() {
                                on_ready(&ctx, &mut sp).await;
                            } else {
                                need_login(&ctx);
                            }
                        }
                        Err(e) => {
                            ctx.status(format!("error: {e}"));
                            need_login(&ctx);
                        }
                    }
                }
            },
            ev = events.recv() => {
                match ev {
                    Ok(Event::SpotifyLaunching) => ctx.status("Starting Spotify"),
                    Ok(Event::SpotifyReady(dev)) => ctx.status(format!("Spotify on {dev}")),
                    Ok(Event::SpotifyMissing) => ctx.status("error: Spotify app not found"),
                    Ok(Event::CommandFailed(e)) => ctx.status(format!("error: {e}")),
                    _ => {}
                }
                let mut state = sp.state();

                // Если у текущего трека имя неполное или техническое, ищем его в наших локальных списках
                if let Some(ref mut track) = state.track {
                    let uri = track.uri.clone();
                    if track.name.is_empty() || track.name.starts_with("spotify:") || track.name == "Loading..." || track.name.starts_with("Track ") {
                        let d = ctx.data.lock().unwrap();
                        let mut found_track = None;

                        for list in d.lists.values() {
                            if let Some(t) = list.tracks.iter().find(|t| t.uri == uri) {
                                found_track = Some(t.clone());
                                break;
                            }
                        }

                        if let Some(t) = found_track {
                            track.name = t.name;
                            track.artists = t.artists;
                            track.album = t.album;
                            track.cover_url = t.cover_url;
                        }
                    }
                }

                ctx.update(|d| d.playback = state);
            }
        }
    }
    let _ = sp.save();
    sp.stop().await;
}

/// Auth done: show the menu immediately, then load the Spotify library in the
/// background (so a slow or stalled library fetch never blocks the UI on boot).
async fn on_ready(ctx: &Arc<Ctx>, sp: &mut Spotipod) {
    refresh_outputs(ctx, sp);
    let library = ctx.report(sp.library());
    let liked_uri = sp.liked_songs_uri().ok();
    let state = sp.state();
    ctx.update(|d| {
        if let Some(library) = &library {
            d.library = Some(library.clone());
        }
        d.playback = state;
        d.phase = Phase::Ready;
    });
    if let Some(library) = library {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            preload(&ctx, &library, liked_uri).await;
            warm_up(ctx).await;
        });
    }
}

/// Back to the login item, showing why (the last status, e.g. an error).
fn need_login(ctx: &Ctx) {
    ctx.update(|d| {
        d.phase = Phase::NeedLogin;
        d.progress = d.status.clone();
    });
}

/// All track URIs of a list plus its first batch.
async fn fetch_list(
    library: &Library,
    name: String,
    context: &str,
) -> spotipod_core::Result<TrackList> {
    let uris = library.track_uris(context).await?;
    let next = uris.len().min(BATCH);
    let tracks = library.resolve(&uris[..next]).await;
    Ok(TrackList {
        name,
        uris,
        tracks,
        next,
        loading: false,
    })
}

/// Only what the menus need: playlist and album lists and the liked count. Tracks load
/// when a list opens, and in the background (`warm_up`). Failures are reported and skipped.
async fn preload(ctx: &Ctx, library: &Library, liked_uri: Option<String>) {
    let boot = Instant::now();
    // Full re-check launch: say so on the loading screen.
    let check = if library.is_refreshing() {
        "Checking "
    } else {
        ""
    };
    ctx.progress(format!("{check}Playlists"));
    let started = Instant::now();
    if let Some(list) = ctx.report(library.playlists().await) {
        telemetry::load("boot", "playlists", list.len(), started);
        ctx.data.lock().unwrap().playlists = list;
    }
    ctx.progress(format!("{check}Albums"));
    let started = Instant::now();
    if let Some(list) = ctx.report(library.saved_albums().await) {
        telemetry::load("boot", "albums", list.len(), started);
        ctx.data.lock().unwrap().albums = list;
    }

    ctx.progress(format!("{check}Songs"));
    if let Some(liked) = liked_uri {
        ctx.data.lock().unwrap().liked = Some(liked.clone());
        let started = Instant::now();
        if let Ok(uris) = library.track_uris(&liked).await {
            let count = uris.len() as u32;
            telemetry::load("boot", "liked count", count as usize, started);
            ctx.update(|d| {
                d.liked_tracks = Some(uris.into_iter().collect());
                d.about = Some(About {
                    songs: count,
                    company: spotipod_core::settings::COMPANY,
                    author: spotipod_core::settings::AUTHOR,
                    version: spotipod_core::settings::VERSION,
                });
            });
        }
    }
    ctx.send_library();
    save_library(library);
    telemetry::load("boot", "menus ready", 0, boot);
}

/// Fetches every list in the background, a few at a time, so most open instantly.
async fn warm_up(ctx: Arc<Ctx>) {
    let started = Instant::now();
    let (lists, library) = {
        let d = ctx.data.lock().unwrap();
        let lists: Vec<(String, String)> = d
            .playlists
            .iter()
            .map(|p| (p.name.clone(), p.uri.clone()))
            .chain(d.albums.iter().map(|a| (a.name.clone(), a.uri.clone())))
            .chain(d.liked.iter().map(|l| ("Songs".to_owned(), l.clone())))
            .collect();
        (lists, d.library.clone())
    };
    let Some(library) = library else { return };
    let total = lists.len();
    let limit = Arc::new(Semaphore::new(WARM_CONCURRENCY));
    let tasks: Vec<_> = lists
        .into_iter()
        .map(|(name, context)| {
            let ctx = ctx.clone();
            let limit = limit.clone();
            tokio::spawn(async move {
                let _permit = limit.acquire().await;
                ensure_list(&ctx, name, context, "warm").await;
            })
        })
        .collect();
    for task in tasks {
        _ = task.await;
    }
    save_library(&library);
    telemetry::load("warm", "all lists", total, started);
}

/// Fetches a list's URIs and first batch unless known or already being fetched, then
/// sends it to the page.
async fn ensure_list(ctx: &Ctx, name: String, context: String, source: &str) {
    let (library, epoch) = {
        let mut d = ctx.data.lock().unwrap();
        if d.lists.contains_key(&context) || !d.fetching.insert(context.clone()) {
            return;
        }
        let Some(library) = d.library.clone() else {
            d.fetching.remove(&context);
            return;
        };
        (library, d.epoch)
    };
    let started = Instant::now();
    let result = fetch_list(&library, name.clone(), &context).await;
    let msg = {
        let mut d = ctx.data.lock().unwrap();
        d.fetching.remove(&context);
        if d.epoch != epoch {
            return;
        }
        match result {
            Ok(list) => {
                telemetry::load(source, name, list.uris.len(), started);
                let msg = list.message(&context, 0);
                d.lists.insert(context, list);
                Some(msg)
            }
            Err(e) => {
                log::warn!("{source} {context} failed: {e}");
                None
            }
        }
    };
    if let Some(msg) = msg {
        ctx.send(msg);
    }
}

/// Writes the library cache in the background.
fn save_library(library: &Library) {
    let library = library.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = library.save() {
            log::warn!("library cache save failed: {e}");
        }
    });
}

fn refresh_outputs(ctx: &Ctx, sp: &Spotipod) {
    if let Some(mut list) = ctx.report(sp.output_devices()) {
        ctx.update(|d| {
            preserve_output_order(&mut list, &d.outputs);
            d.outputs = list;
        });
    }
}

fn preserve_output_order(outputs: &mut [OutputDevice], previous: &[OutputDevice]) {
    outputs.sort_by_key(|device| {
        previous
            .iter()
            .position(|old| old.id == device.id)
            .unwrap_or(usize::MAX)
    });
}

async fn handle(ctx: &Arc<Ctx>, sp: &mut Spotipod, cmd: Cmd) {
    match cmd {
        Cmd::Ready => {
            ctx.update(|_| {});
            ctx.send_library();
            check_for_updates(ctx.clone());
        }
        // Login / CancelLogin are handled in the run loop (cancelable, non-blocking).
        Cmd::Login | Cmd::CancelLogin => {}
        Cmd::Logout => {
            ctx.report(sp.logout().await);
            ctx.update(|d| {
                *d = Data {
                    phase: Phase::NeedLogin,
                    epoch: d.epoch + 1,
                    outputs: std::mem::take(&mut d.outputs),
                    settings: d.settings,
                    ui_scale: d.ui_scale,
                    launch_at_login: d.launch_at_login,
                    ..Default::default()
                };
            });
            ctx.send_library();
        }
        Cmd::Open { context, name } => {
            if spotipod_core::local::is_local_uri(&context) {
                open_local_list(ctx, name, context);
            } else {
                open_list(ctx, name, context);
            }
        }
        Cmd::More { context } => load_more(ctx, context),
        Cmd::Play { context, index } => {
            if spotipod_core::local::is_local_uri(&context) {
                let tracks = {
                    let d = ctx.data.lock().unwrap();
                    d.lists.get(&context).map(|l| l.tracks.clone())
                };
                if let Some(tracks) = tracks {
                    ctx.report(sp.play_local(tracks, index as u32));
                }
            } else {
                let uri = {
                    let d = ctx.data.lock().unwrap();
                    d.lists
                        .get(&context)
                        .and_then(|l| l.tracks.get(index))
                        .map(|t| t.uri.clone())
                };
                if let Some(uri) = uri {
                    ctx.report(sp.play_context(&context, Some(&uri)));
                }
            }
        }
        Cmd::PlayPause => _ = ctx.report(sp.play_pause()),
        Cmd::Next => _ = ctx.report(sp.next()),
        Cmd::Prev => _ = ctx.report(sp.prev()),
        Cmd::Seek { ms } => _ = ctx.report(sp.seek(ms)),
        Cmd::Volume { value } => _ = ctx.report(sp.set_volume(value.min(100))),
        Cmd::SetSettings { settings } => {
            ctx.report(sp.set_settings(settings));
            let s = sp.settings();
            ctx.update(|d| d.settings = s);
        }
        Cmd::SetUiScale { scale } => {
            if ctx.report(sp.set_ui_scale(scale)).is_some() {
                ctx.update(|d| d.ui_scale = sp.ui_scale());
            }
        }
        Cmd::ResetSettings => {
            ctx.report(sp.reset_settings());
            let s = sp.settings();
            ctx.update(|d| d.settings = s);
        }
        Cmd::RefreshOutputs => refresh_outputs(ctx, sp),
        Cmd::SetOutput { id } => {
            ctx.report(sp.set_output_device(&id));
            // The system switches asynchronously.
            tokio::time::sleep(Duration::from_millis(200)).await;
            refresh_outputs(ctx, sp);
        }
        Cmd::CheckForUpdates => check_for_updates(ctx.clone()),
        Cmd::InstallUpdate { version } => install_update(ctx.clone(), version),
        Cmd::LocalScan => {
            let have = !ctx.data.lock().unwrap().local_playlists.is_empty();
            if have {
                send_local_playlists(ctx);
            } else {
                let dir = sp.local_dir();
                scan_local(ctx.clone(), dir);
            }
        }
        Cmd::LocalPickFolder => {
            if let Some(dir) = pick_folder().await {
                ctx.report(sp.set_local_dir(dir.clone()));
                scan_local(ctx.clone(), Some(std::path::PathBuf::from(dir)));
            }
        }
        Cmd::SetSource { source } => {
            ctx.update(|d| d.last_source = Some(source.clone()));
            ctx.report(sp.set_last_source(source));
        }
        Cmd::ToggleLike => toggle_like(ctx, sp),
        Cmd::SetLaunchAtLogin { enabled } => {
            ctx.report(login_item::set_enabled(enabled));
            ctx.update(|d| d.launch_at_login = login_item::is_enabled());
        }
        Cmd::Quit => {}
    }
}

/// Flips the current track in Liked Songs. Only Spotify tracks, and only once Liked
/// Songs are loaded (the like state comes from that list).
fn toggle_like(ctx: &Arc<Ctx>, sp: &Spotipod) {
    let Some(track) = sp
        .state()
        .track
        .filter(|t| t.uri.starts_with("spotify:track:"))
    else {
        return;
    };
    let uri = track.uri.clone();
    let (library, liked_uri, liked, epoch) = {
        let d = ctx.data.lock().unwrap();
        let (Some(library), Some(set)) = (d.library.clone(), d.liked_tracks.as_ref()) else {
            return;
        };
        (library, d.liked.clone(), set.contains(&uri), d.epoch)
    };
    let like = !liked;
    let ctx = ctx.clone();
    tokio::spawn(async move {
        if ctx.report(library.set_liked(&uri, like).await).is_none() {
            // The page showed the change at once; resend the real state.
            ctx.update(|_| {});
            return;
        }
        // Keep an open Liked Songs list in step (indices must match the page's copy).
        let list_msg = {
            let mut d = ctx.data.lock().unwrap();
            if d.epoch != epoch {
                return;
            }
            liked_uri.as_ref().and_then(|liked_uri| {
                let list = d.lists.get_mut(liked_uri)?;
                apply_like(list, &track, like);
                Some(list.message(liked_uri, 0))
            })
        };
        ctx.update(|d| {
            if let Some(set) = d.liked_tracks.as_mut() {
                if like {
                    set.insert(uri.clone());
                } else {
                    set.remove(&uri);
                }
            }
            if let Some(about) = d.about.as_mut() {
                about.songs = if like { about.songs + 1 } else { about.songs.saturating_sub(1) };
            }
        });
        if let Some(msg) = list_msg {
            ctx.send(msg);
        }
        save_library(&library);
    });
}

/// Liked Songs after a like (newest first) or an unlike of `track`.
fn apply_like(list: &mut TrackList, track: &Track, like: bool) {
    if let Some(index) = list.uris.iter().position(|uri| *uri == track.uri) {
        list.uris.remove(index);
        if index < list.next {
            list.next -= 1;
        }
        list.tracks.retain(|t| t.uri != track.uri);
    }
    if like {
        list.uris.insert(0, track.uri.clone());
        list.tracks.insert(0, track.clone());
        list.next += 1;
    }
}

/// Scans `dir` into playlists off the async runtime, then sends them to the UI.
fn scan_local(ctx: Arc<Ctx>, dir: Option<std::path::PathBuf>) {
    tokio::spawn(async move {
        log::info!("local: scanning {dir:?}");
        let started = Instant::now();
        let playlists = match dir {
            Some(dir) => {
                tokio::task::spawn_blocking(move || spotipod_core::local::scan_grouped(&dir))
                    .await
                    .unwrap_or_default()
            }
            None => Vec::new(),
        };
        log::info!(
            "local: scan done, {} playlists in {:?}",
            playlists.len(),
            started.elapsed()
        );
        {
            let mut d = ctx.data.lock().unwrap();
            // Drop cached track lists so re-opened playlists reflect the new scan.
            d.lists.retain(|k, _| !spotipod_core::local::is_local_uri(k));
            d.local_playlists = playlists;
        }
        send_local_playlists(&ctx);
    });
}

/// Shows a native folder chooser (macOS) and returns the picked path.
async fn pick_folder() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("osascript")
                .args([
                    "-e",
                    "POSIX path of (choose folder with prompt \"Choose your music folder\")",
                ])
                .output()
                .ok()?;
            if !out.status.success() {
                return None; // user cancelled
            }
            let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!path.is_empty()).then_some(path)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    })
    .await
    .ok()
    .flatten()
}

/// Sends the current Local Music playlists (names + counts) to the UI.
fn send_local_playlists(ctx: &Ctx) {
    let d = ctx.data.lock().unwrap();
    let playlists: Vec<Value> = d
        .local_playlists
        .iter()
        .map(|p| json!({ "id": p.id, "name": p.name, "count": p.tracks.len() }))
        .collect();
    let total: usize = d.local_playlists.iter().map(|p| p.tracks.len()).sum();
    drop(d);
    ctx.send(json!({
        "type": "local_playlists",
        "playlists": playlists,
        "total": total,
    }));
}

#[cfg(target_os = "macos")]
async fn update_timer(ctx: Arc<Ctx>) {
    let start = tokio::time::Instant::now() + UPDATE_CHECK_EVERY;
    let mut ticks = tokio::time::interval_at(start, UPDATE_CHECK_EVERY);
    loop {
        ticks.tick().await;
        check_for_updates(ctx.clone());
    }
}

#[derive(Clone, Debug)]
struct UpdateRelease {
    version: String,
    url: String,
    digest: Option<String>,
}

fn check_for_updates(ctx: Arc<Ctx>) {
    #[cfg(not(target_os = "macos"))]
    {
        ctx.update(|data| {
            data.update_status = "unsupported".into();
            data.update_message =
                Some("Automatic updates are currently supported on macOS only.".into());
        });
        return;
    }

    #[cfg(target_os = "macos")]
    {
        {
            let mut data = ctx.data.lock().unwrap();
            if data.update_status == "checking" || data.update_status == "installing" {
                return;
            }
            data.update_status = "checking".into();
            data.update_message = None;
        }
        ctx.update(|_| {});

        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(latest_release).await;
            match result {
                Ok(Ok(release)) => {
                    let mut data = ctx.data.lock().unwrap();
                    if let Some(release) = release {
                        data.update_version = Some(release.version);
                        data.update_url = Some(release.url);
                        data.update_digest = release.digest;
                        data.update_status = "available".into();
                        data.update_message = None;
                    } else {
                        data.update_version = None;
                        data.update_url = None;
                        data.update_digest = None;
                        data.update_status = "current".into();
                        data.update_message = None;
                    }
                    let state = state_json(&data);
                    drop(data);
                    ctx.send(state);
                }
                Ok(Err(error)) => {
                    log::warn!("update check failed: {error}");
                    ctx.update(|data| {
                        data.update_status = "error".into();
                        data.update_message = Some(error);
                    });
                }
                Err(error) => {
                    log::warn!("update check task failed: {error}");
                    ctx.update(|data| {
                        data.update_status = "error".into();
                        data.update_message = Some(error.to_string());
                    });
                }
            }
        });
    }
}

#[cfg(target_os = "macos")]
fn latest_release() -> Result<Option<UpdateRelease>, String> {
    let response = Command::new("/usr/bin/curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            "20",
            "--user-agent",
            concat!("SpotiPod/", env!("CARGO_PKG_VERSION")),
            "--header",
            "Accept: application/vnd.github+json",
            RELEASE_API,
        ])
        .output()
        .map_err(|error| format!("could not start GitHub request: {error}"))?;
    if !response.status.success() {
        return Err(format!(
            "GitHub API request failed: {}",
            String::from_utf8_lossy(&response.stderr).trim()
        ));
    }
    let release: Value = serde_json::from_slice(&response.stdout)
        .map_err(|error| format!("invalid GitHub release response: {error}"))?;
    parse_release_response(release)
}

fn parse_release_response(release: Value) -> Result<Option<UpdateRelease>, String> {
    let tag = release["tag_name"]
        .as_str()
        .ok_or("GitHub release has no tag name")?;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    if compare_versions(version, CURRENT_VERSION).is_none_or(|ordering| !ordering.is_gt()) {
        return Ok(None);
    }

    let expected_asset = format!("SpotiPod-{version}-macOS-universal.zip");
    let assets = release["assets"]
        .as_array()
        .ok_or("GitHub release has no assets")?;
    let asset = assets
        .iter()
        .find(|asset| asset["name"].as_str() == Some(&expected_asset))
        .ok_or_else(|| format!("GitHub release is missing {expected_asset}"))?;
    let url = asset["browser_download_url"]
        .as_str()
        .ok_or("GitHub release asset has no download URL")?;
    if !url.starts_with(RELEASE_ASSET_PREFIX) {
        return Err("GitHub release asset URL is not trusted".into());
    }

    Ok(Some(UpdateRelease {
        version: version.into(),
        url: url.into(),
        digest: asset["digest"].as_str().map(str::to_owned),
    }))
}

fn compare_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    fn parts(version: &str) -> Option<[u64; 3]> {
        if version.is_empty()
            || version.len() > 64
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
        {
            return None;
        }
        let stable = version.split(['-', '+']).next()?;
        let mut numbers = stable.split('.').map(str::parse::<u64>);
        let result = [
            numbers.next()?.ok()?,
            numbers.next()?.ok()?,
            numbers.next()?.ok()?,
        ];
        if numbers.next().is_some() {
            return None;
        }
        Some(result)
    }
    Some(parts(left)?.cmp(&parts(right)?))
}

fn install_update(ctx: Arc<Ctx>, version: String) {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = version;
        ctx.update(|data| {
            data.update_status = "unsupported".into();
            data.update_message =
                Some("Automatic updates are currently supported on macOS only.".into());
        });
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let release = {
            let mut data = ctx.data.lock().unwrap();
            if data.update_status == "installing" {
                return;
            }
            if data.update_version.as_deref() != Some(&version) {
                drop(data);
                ctx.update(|data| {
                    data.update_status = "error".into();
                    data.update_message =
                        Some("The selected update is no longer available. Check again.".into());
                });
                return;
            }
            data.update_status = "installing".into();
            data.update_message = Some("Downloading and verifying the update…".into());
            let Some(url) = data.update_url.clone() else {
                drop(data);
                ctx.update(|data| {
                    data.update_status = "error".into();
                    data.update_message =
                        Some("Update download information is missing. Check again.".into());
                });
                return;
            };
            UpdateRelease {
                version,
                url,
                digest: data.update_digest.clone(),
            }
        };
        ctx.update(|_| {});

        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || stage_update(&release)).await;
            match result {
                Ok(Ok(())) => {
                    ctx.send(json!({ "type": "restart_for_update" }));
                }
                Ok(Err(error)) => {
                    log::warn!("update installation failed: {error}");
                    ctx.update(|data| {
                        data.update_status = "error".into();
                        data.update_message = Some(error);
                    });
                }
                Err(error) => {
                    log::warn!("update installation task failed: {error}");
                    ctx.update(|data| {
                        data.update_status = "error".into();
                        data.update_message = Some(error.to_string());
                    });
                }
            }
        });
    }
}

fn stage_update(release: &UpdateRelease) -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = release;
        return Err("automatic updates are currently supported on macOS only".into());
    }

    #[cfg(target_os = "macos")]
    {
        let directory = std::env::temp_dir().join(format!(
            "spotipod-update-{}-{}",
            std::process::id(),
            release.version
        ));
        fs::create_dir(&directory).map_err(|error| {
            format!(
                "could not create update directory {}: {error}",
                directory.display()
            )
        })?;

        let result = stage_update_in(&directory, release);
        if result.is_err() {
            if let Err(error) = fs::remove_dir_all(&directory) {
                log::warn!("could not clean up update directory: {error}");
            }
        }
        result
    }
}

#[cfg(target_os = "macos")]
fn stage_update_in(directory: &Path, release: &UpdateRelease) -> Result<(), String> {
    let archive = directory.join("release.zip");
    let response = Command::new("/usr/bin/curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            "300",
            "--user-agent",
            concat!("SpotiPod/", env!("CARGO_PKG_VERSION")),
            "--output",
        ])
        .arg(&archive)
        .arg(&release.url)
        .output()
        .map_err(|error| format!("could not start release download: {error}"))?;
    if !response.status.success() {
        return Err(format!(
            "release download failed: {}",
            String::from_utf8_lossy(&response.stderr).trim()
        ));
    }

    if let Some(expected_digest) = release.digest.as_deref() {
        verify_sha256(&archive, expected_digest)?;
    }

    let listing = Command::new("/usr/bin/unzip")
        .arg("-Z1")
        .arg(&archive)
        .output()
        .map_err(|error| format!("could not inspect release archive: {error}"))?;
    let listing_succeeded = listing.status.success();
    let listing = String::from_utf8_lossy(&listing.stdout);
    if !listing_succeeded || !valid_app_archive_listing(&listing) {
        return Err("release archive does not contain the expected application binary".into());
    }

    let extracted = directory.join("extracted");
    fs::create_dir(&extracted).map_err(|error| format!("could not prepare archive: {error}"))?;
    let extraction = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&archive)
        .arg(&extracted)
        .output()
        .map_err(|error| format!("could not extract release archive: {error}"))?;
    if !extraction.status.success() {
        return Err(format!(
            "release extraction failed: {}",
            String::from_utf8_lossy(&extraction.stderr).trim()
        ));
    }

    let replacement = extracted.join("SpotiPod.app");
    if !replacement.join("Contents/MacOS/spotipod-gui").is_file()
        || !replacement.join("Contents/Info.plist").is_file()
    {
        return Err("Downloaded app is incomplete.".into());
    }
    let executable = std::env::current_exe()
        .map_err(|error| format!("could not locate current application: {error}"))?;
    let bundle = current_bundle(&executable)?;
    let folder = bundle.parent().ok_or("App has no parent folder.")?;
    let as_admin = needs_admin(folder)?;
    launch_update_helper(directory, &bundle, &replacement, as_admin)
}

fn valid_app_archive_listing(listing: &str) -> bool {
    let entries: Vec<_> = listing.lines().collect();
    entries
        .iter()
        .any(|entry| *entry == "SpotiPod.app/Contents/MacOS/spotipod-gui")
        && entries.iter().all(|entry| {
            let entry = entry.trim_end_matches('/');
            (entry == "SpotiPod.app" || entry.starts_with("SpotiPod.app/"))
                && !entry
                    .split('/')
                    .any(|component| component.is_empty() || component == "." || component == "..")
        })
}

/// The running SpotiPod.app; the whole bundle is replaced on update.
#[cfg(target_os = "macos")]
fn current_bundle(executable: &Path) -> Result<PathBuf, String> {
    let bundle = executable
        .ancestors()
        .nth(3)
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .ok_or("Updates need SpotiPod.app.")?;
    // A quarantined app opened in place runs from a read-only random path.
    if bundle
        .components()
        .any(|component| component.as_os_str() == "AppTranslocation")
    {
        return Err("Move SpotiPod to Applications, then reopen it.".into());
    }
    Ok(bundle.to_path_buf())
}

/// Whether swapping the bundle in `folder` needs an admin password.
#[cfg(target_os = "macos")]
fn needs_admin(folder: &Path) -> Result<bool, String> {
    let probe = folder.join(format!(
        ".spotipod-update-write-check-{}",
        std::process::id()
    ));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            if let Err(error) = fs::remove_file(&probe) {
                log::warn!("could not remove update check file: {error}");
            }
            Ok(false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::ReadOnlyFilesystem => {
            Err("Move SpotiPod to Applications, then reopen it.".into())
        }
        Err(error) => {
            log::warn!("update folder {} is not usable: {error}", folder.display());
            Err(format!("Can't write to {}.", folder.display()))
        }
    }
}

#[cfg(target_os = "macos")]
fn verify_sha256(archive: &Path, expected: &str) -> Result<(), String> {
    let expected = expected
        .strip_prefix("sha256:")
        .ok_or("GitHub release asset has an unsupported digest")?;
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("GitHub release asset has an invalid SHA-256 digest".into());
    }
    let output = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(archive)
        .output()
        .map_err(|error| format!("could not verify update checksum: {error}"))?;
    if !output.status.success() {
        return Err("could not calculate update checksum".into());
    }
    let actual = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if actual != expected.to_ascii_lowercase() {
        return Err("downloaded update checksum does not match GitHub".into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn launch_update_helper(
    directory: &Path,
    bundle: &Path,
    replacement: &Path,
    as_admin: bool,
) -> Result<(), String> {
    // Swaps the bundle; restores the old one if the final move fails.
    let swap_script = r#"#!/bin/sh
set -eu
source="$1"
target="$2"
owner="${3:-}"
staged="${target}.spotipod-new"
backup="${target}.spotipod-old"
rm -rf "$staged" "$backup"
/usr/bin/ditto "$source" "$staged"
if [ -n "$owner" ]; then /usr/sbin/chown -R "$owner" "$staged"; fi
/usr/bin/xattr -dr com.apple.quarantine "$staged" 2>/dev/null || true
mv "$target" "$backup"
if ! mv "$staged" "$target"; then
    mv "$backup" "$target"
    exit 1
fi
rm -rf "$backup" || true
"#;
    // Waits for SpotiPod to quit, swaps (as admin if needed), relaunches, cleans up.
    let helper_script = r#"#!/bin/sh
pid="$1"
swap="$2"
source="$3"
target="$4"
mode="$5"
workdir="$6"
while kill -0 "$pid" 2>/dev/null; do sleep 0.2; done
if [ "$mode" = admin ]; then
    /usr/bin/osascript \
        -e 'on run argv' \
        -e 'do shell script "/bin/sh " & quoted form of item 1 of argv & " " & quoted form of item 2 of argv & " " & quoted form of item 3 of argv & " " & quoted form of item 4 of argv with prompt "SpotiPod wants to install an update." with administrator privileges' \
        -e 'end run' \
        "$swap" "$source" "$target" "$(id -un)"
else
    /bin/sh "$swap" "$source" "$target"
fi
/usr/bin/open "$target"
rm -rf "$workdir"
"#;
    let swap = directory.join("swap-app.sh");
    let helper = directory.join("install-update.sh");
    fs::write(&swap, swap_script).map_err(|error| format!("could not prepare installer: {error}"))?;
    fs::write(&helper, helper_script)
        .map_err(|error| format!("could not prepare installer: {error}"))?;
    Command::new("/bin/sh")
        .arg(&helper)
        .arg(std::process::id().to_string())
        .arg(&swap)
        .arg(replacement)
        .arg(bundle)
        .arg(if as_admin { "admin" } else { "user" })
        .arg(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start update installer: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        compare_versions, parse_release_response, preserve_output_order, valid_app_archive_listing,
    };
    use spotipod_core::OutputDevice;

    #[test]
    fn output_refresh_keeps_existing_order_and_appends_new_devices() {
        let previous = vec![
            OutputDevice {
                id: "a".into(),
                name: "A".into(),
                is_default: true,
            },
            OutputDevice {
                id: "b".into(),
                name: "B".into(),
                is_default: false,
            },
        ];
        let mut refreshed = vec![
            OutputDevice {
                id: "b".into(),
                name: "B".into(),
                is_default: true,
            },
            OutputDevice {
                id: "c".into(),
                name: "C".into(),
                is_default: false,
            },
            OutputDevice {
                id: "a".into(),
                name: "A".into(),
                is_default: false,
            },
        ];

        preserve_output_order(&mut refreshed, &previous);

        assert_eq!(
            refreshed
                .iter()
                .map(|device| device.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"],
        );
        assert!(refreshed[1].is_default);
    }

    #[test]
    fn update_version_comparison_uses_numeric_components() {
        assert!(compare_versions("1.10.0", "1.9.9").unwrap().is_gt());
        assert!(compare_versions("0.1.0", "0.1.0").unwrap().is_eq());
        assert!(compare_versions("0.1.0", "0.2.0").unwrap().is_lt());
        assert!(compare_versions("../0.2.0", "0.1.0").is_none());
    }

    #[test]
    fn latest_release_selects_only_a_newer_macos_asset() {
        let release = serde_json::json!({
            "tag_name": "v999.0.0",
            "assets": [{
                "name": "SpotiPod-999.0.0-macOS-universal.zip",
                "browser_download_url": "https://github.com/AsQqqq/Spotipod/releases/download/v999.0.0/SpotiPod.zip",
                "digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            }]
        });
        let parsed = parse_release_response(release).unwrap().unwrap();
        assert_eq!(parsed.version, "999.0.0");
        assert_eq!(
            parsed.url,
            "https://github.com/AsQqqq/Spotipod/releases/download/v999.0.0/SpotiPod.zip"
        );
        assert!(parsed.digest.is_some());
    }

    #[test]
    fn latest_release_ignores_the_current_version() {
        let release = serde_json::json!({
            "tag_name": "v0.1.0",
            "assets": []
        });
        assert!(parse_release_response(release).unwrap().is_none());
    }

    #[test]
    fn latest_release_rejects_untrusted_asset_urls() {
        let release = serde_json::json!({
            "tag_name": "v999.0.0",
            "assets": [{
                "name": "SpotiPod-999.0.0-macOS-universal.zip",
                "browser_download_url": "https://attacker.invalid/SpotiPod.zip"
            }]
        });
        assert!(parse_release_response(release).is_err());
    }

    #[test]
    fn updater_accepts_the_app_bundle_archive_and_rejects_unexpected_paths() {
        assert!(valid_app_archive_listing(
            "SpotiPod.app/\nSpotiPod.app/Contents/\nSpotiPod.app/Contents/MacOS/spotipod-gui\n"
        ));
        assert!(!valid_app_archive_listing(
            "SpotiPod.app/Contents/MacOS/spotipod-gui\n../outside\n"
        ));
        assert!(!valid_app_archive_listing("spotipod-gui\n"));
    }
}

/// Sends a known list, or fetches it now (the page shows "Loading..." meanwhile). A list
/// the warm-up is fetching is sent when that fetch is done.
/// Builds a Local Music track list from the last scan: `local:all` for everything,
/// `local:pl:<id>` for one playlist (subfolder).
fn open_local_list(ctx: &Arc<Ctx>, name: String, context: String) {
    let (cached, tracks) = {
        let d = ctx.data.lock().unwrap();
        if let Some(list) = d.lists.get(&context) {
            (Some(list.message(&context, 0)), Vec::new())
        } else if context == "local:all" {
            let all = d
                .local_playlists
                .iter()
                .flat_map(|p| p.tracks.iter().cloned())
                .collect();
            (None, all)
        } else if let Some(id) = context.strip_prefix("local:pl:") {
            let tracks = d
                .local_playlists
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.tracks.clone())
                .unwrap_or_default();
            (None, tracks)
        } else {
            (None, Vec::new())
        }
    };
    if let Some(msg) = cached {
        ctx.send(msg);
        return;
    }
    let uris: Vec<String> = tracks.iter().map(|t| t.uri.clone()).collect();
    let next = uris.len();
    let list = TrackList {
        name,
        uris,
        tracks,
        next,
        loading: false,
    };
    let msg = list.message(&context, 0);
    ctx.data.lock().unwrap().lists.insert(context, list);
    ctx.send(msg);
}

fn open_list(ctx: &Arc<Ctx>, name: String, context: String) {
    let msg = {
        let d = ctx.data.lock().unwrap();
        d.lists.get(&context).map(|l| l.message(&context, 0))
    };
    if let Some(msg) = msg {
        ctx.send(msg);
        return;
    }
    let ctx = ctx.clone();
    tokio::spawn(async move { ensure_list(&ctx, name, context, "open").await });
}

/// Resolves the next batch of a list and sends it.
fn load_more(ctx: &Arc<Ctx>, context: String) {
    let (library, batch) = {
        let mut d = ctx.data.lock().unwrap();
        let Some(library) = d.library.clone() else {
            return;
        };
        let Some(list) = d.lists.get_mut(&context).filter(|l| l.can_load_more()) else {
            return;
        };
        let end = (list.next + BATCH).min(list.uris.len());
        let batch = list.uris[list.next..end].to_vec();
        list.next = end;
        list.loading = true;
        (library, batch)
    };
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let tracks = library.resolve(&batch).await;
        telemetry::load("batch", context.clone(), tracks.len(), started);
        save_library(&library);
        let msg = {
            let mut d = ctx.data.lock().unwrap();
            let Some(list) = d.lists.get_mut(&context) else {
                return;
            };
            let offset = list.tracks.len();
            list.tracks.extend(tracks);
            list.loading = false;
            list.message(&context, offset)
        };
        ctx.send(msg);
    });
}

fn track_json(t: &Track) -> Value {
    let name = if t.name.is_empty() {
        "Unknown Track".to_string()
    } else if t.name.starts_with("spotify:") {
        "Loading...".to_string()
    } else {
        t.name.clone()
    };

    let artist = if !t.artists.is_empty() {
        t.artists.join(", ")
    } else if spotipod_core::local::is_local_uri(&t.uri) {
        // Local files with no artist tag: leave it blank rather than "Spotify".
        String::new()
    } else {
        "Spotify".to_string()
    };

    json!({
        "uri": t.uri,
        "name": name,
        "artist": artist,
        "album": t.album,
        "duration_ms": t.duration_ms,
    })
}

fn state_json(d: &Data) -> Value {
    let p = &d.playback;
    let status = match p.status {
        Status::Stopped => "stopped",
        Status::Loading => "loading",
        Status::Playing => "playing",
        Status::Paused => "paused",
    };
    json!({
        "type": "state",
        "phase": d.phase.name(),
        "progress": d.progress,
        "status": d.status,
        "update": {
            "current_version": CURRENT_VERSION,
            "version": d.update_version,
            "available": d.update_version.is_some(),
            "status": d.update_status,
            "message": d.update_message,
        },
        "settings": d.settings,
        "ui_scale": d.ui_scale,
        "launch_at_login": d.launch_at_login,
        "last_source": d.last_source,
        "about": d.about.as_ref().map(|a| json!({
            "songs": a.songs,
            "company": a.company,
            "author": a.author,
            "version": a.version,
        })),
        "outputs": d.outputs.iter().map(|o| json!({
            "id": o.id,
            "name": o.name,
            "is_default": o.is_default,
        })).collect::<Vec<_>>(),
        "playback": {
            "status": status,
            "track": p.track.as_ref().map(track_json),
            "position_ms": p.current_position_ms(),
            "volume": p.volume,
            "device": p.device,
            // null: not a Spotify track, or Liked Songs not loaded yet.
            "liked": p.track.as_ref().and_then(|t| {
                d.liked_tracks.as_ref().map(|set| set.contains(&t.uri))
            }),
        },
    })
}

fn library_json(d: &Data) -> Value {
    json!({
        "type": "library",
        "liked": d.liked,
        "playlists": d.playlists.iter().map(|p| json!({
            "uri": p.uri,
            "name": p.name,
        })).collect::<Vec<_>>(),
        "albums": d.albums.iter().map(|a| json!({
            "uri": a.uri,
            "name": a.name,
            "artist": a.artists.join(", "),
        })).collect::<Vec<_>>(),
    })
}
