//! Thin wrapper over a librqbit `Session`, and Torrie's settings.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    future::Future,
    net::{Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context as _;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ListOnlyResponse, ListenerMode,
    ListenerOptions, Magnet, ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStatsState, api::TorrentIdOrHash, generate_azereus_style, limits::LimitsConfig,
};
use serde::{Deserialize, Serialize};
use tokio::{runtime::Runtime, sync::Notify};

use crate::{
    format::{Row, State},
    fsm, plugins,
};

// Every retry waits twice as long as the one before (see `backoff`), up to its cap.
/// A magnet lookup that finds nothing is restarted (fresh tracker announces and DHT queries) after 1, 2, 4…
/// minutes, then every `METADATA_CAP`, until it succeeds or is removed.
const METADATA_RETRY: Duration = Duration::from_secs(60);
const METADATA_CAP: Duration = Duration::from_secs(16 * 60);
/// A download that gains no bytes is paused and resumed to rediscover peers after 3, 6, 12… minutes, then every
/// `STALL_CAP`; any progress starts it over. Torrents with no seeders at all thus settle at one kick an hour.
const STALL: Duration = Duration::from_secs(180);
const STALL_CAP: Duration = Duration::from_secs(3600);
/// Stalled downloads kicked per 15 s pass at most, so a mass stall works through over a few passes instead of
/// refreshing everything at once.
const KICKS_PER_PASS: usize = 8;
/// An errored torrent is retried after 1, 2, 4… minutes, at most `RETRY_MAX` times, then left for the user.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: u32 = 6;
/// A retried torrent that runs this long without failing counts as recovered, and its tries reset.
const RETRY_HEALTHY: Duration = Duration::from_secs(600);
/// A transfer stays "active" this long after its last traffic, so bursty seeds don't flicker in and out of lists.
const LINGER: Duration = Duration::from_secs(10);
/// Speeds are averaged over this long. librqbit's own estimate spans only 0.5 s (5 samples, 100 ms apart),
/// so any brief lull between peers' chunks reads as 0 even on a steady connection.
const SPEED_WINDOW: Duration = Duration::from_secs(5);

/// `~/Library/Application Support/Torrie/settings.json`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_dir: PathBuf,
    pub peer_port: u16,
    pub port_forwarding: bool,
    pub peer_limit_per_torrent: usize,
    /// KB/s (1 KB = 1000 bytes).
    pub speed_limit_down_enabled: bool,
    pub speed_limit_down_kbps: u32,
    pub speed_limit_up_enabled: bool,
    pub speed_limit_up_kbps: u32,
    /// Stop seeding once uploaded / size reaches this.
    pub ratio_limit_enabled: bool,
    pub ratio_limit: f64,
    /// Stop seeding once a torrent has seeded this many minutes in all, across launches.
    pub seed_time_limit_enabled: bool,
    pub seed_time_limit: u32,
    pub appearance: Appearance,
    /// Themes used in light and dark mode: a built-in or `themes/<name>.json`.
    pub light_theme: String,
    pub dark_theme: String,
    /// `#rrggbb` overriding the theme's accent.
    pub accent: Option<String>,
    /// Font family overriding the theme's.
    pub font: Option<String>,
    pub animations: bool,
    /// A menu bar item; also keeps Torrie running after its window closes.
    pub menu_bar: bool,
    pub open_at_login: bool,
    /// Every start (login, Finder, update) opens in the menu bar only, without the window.
    pub menu_bar_mode: bool,
    /// Alternative speed limits: replace the limits above while on.
    pub alt_speed_enabled: bool,
    pub alt_speed_down_kbps: u32,
    pub alt_speed_up_kbps: u32,
    /// Switches alternative limits on at `alt_speed_begin` and off at `alt_speed_end` (minutes after
    /// midnight) on the days in `alt_speed_days` (Sunday = bit 0 … Saturday = bit 6).
    pub alt_speed_time_enabled: bool,
    pub alt_speed_begin: u16,
    pub alt_speed_end: u16,
    pub alt_speed_days: u8,
    /// Last state the schedule wanted (`Some(true/false)` while enabled), so a manual toggle survives a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_speed_scheduled: Option<bool>,
    /// Remote control: Torrie's API (scripts, plugins) and the Transmission protocol (other apps).
    pub rpc_enabled: bool,
    pub rpc_port: u16,
    /// Listen on every network, not just this Mac; anything not on this Mac then needs `rpc_password`.
    pub rpc_lan: bool,
    /// Basic auth password (any username). Generated; empty locks out everything not on this Mac.
    pub rpc_password: String,
    /// Plugin folder names allowed to run; new plugins stay off until switched on.
    pub plugins_enabled: Vec<String>,
    /// Values of plugins' settings, by plugin id; unset ones take the manifest's default.
    pub plugin_settings: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    /// Play buttons on media files, streaming them to a player while they download (`stream.rs`).
    pub streaming: bool,
    /// Looks for a new Torrie at launch and daily (`update.rs`).
    pub check_updates: bool,
    /// Stops the Mac idle-sleeping while anything is downloading.
    pub keep_awake: bool,
    /// Posts a notification when a download finishes.
    pub notify_done: bool,
    /// Quitting while anything downloads asks first.
    pub confirm_quit: bool,
    /// Torrent files and links opened by hand show the Add window before starting.
    pub add_window: bool,
    /// New torrents start right away rather than paused.
    pub start_added: bool,
    /// Adds `.torrent` files that appear in `watch_dir` (see [`Engine::add_watched`]).
    pub watch_enabled: bool,
    pub watch_dir: PathBuf,
    /// Picks a new peer port at every launch.
    pub random_port: bool,
    /// µTP, DHT and local peer discovery.
    pub utp: bool,
    pub dht: bool,
    pub lsd: bool,
    /// Refuses peers on a P2P blocklist (plain or gzipped), downloaded from `blocklist_url` to
    /// [`blocklist_path`]. Loaded at launch.
    pub blocklist_enabled: bool,
    pub blocklist_url: String,
    /// At most `queue_size` downloads run at once; the rest wait paused, in [`QUEUE`] order.
    pub queue_enabled: bool,
    pub queue_size: usize,
    /// RSS feeds whose new matching items are added (`rss.rs`).
    pub rss_feeds: Vec<crate::rss::Feed>,
}

/// Light or dark mode; System follows macOS.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Appearance {
    System,
    Light,
    Dark,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: home().join("Downloads"),
            peer_port: 51413,
            port_forwarding: true,
            // librqbit's default; 50 caps well-seeded torrents.
            peer_limit_per_torrent: 128,
            speed_limit_down_enabled: false,
            speed_limit_down_kbps: 100,
            speed_limit_up_enabled: false,
            speed_limit_up_kbps: 100,
            ratio_limit_enabled: false,
            ratio_limit: 2.0,
            seed_time_limit_enabled: false,
            seed_time_limit: 24 * 60,
            appearance: Appearance::System,
            light_theme: "Light".into(),
            dark_theme: "Dark".into(),
            accent: None,
            font: None,
            animations: true,
            menu_bar: true,
            open_at_login: false,
            menu_bar_mode: false,
            alt_speed_enabled: false,
            alt_speed_down_kbps: 50,
            alt_speed_up_kbps: 50,
            alt_speed_time_enabled: false,
            alt_speed_begin: 9 * 60,
            alt_speed_end: 17 * 60,
            alt_speed_days: 0b111_1111,
            alt_speed_scheduled: None,
            rpc_enabled: false,
            rpc_port: 9091,
            rpc_lan: false,
            rpc_password: crate::rpc::new_password(),
            plugins_enabled: Vec::new(),
            plugin_settings: BTreeMap::new(),
            streaming: false,
            check_updates: true,
            keep_awake: true,
            notify_done: true,
            confirm_quit: true,
            add_window: true,
            start_added: true,
            watch_enabled: false,
            watch_dir: home().join("Downloads"),
            random_port: false,
            utp: true,
            dht: true,
            lsd: true,
            blocklist_enabled: false,
            blocklist_url: "https://github.com/Naunter/BT_BlockLists/raw/master/bt_blocklists.gz"
                .into(),
            queue_enabled: false,
            queue_size: 5,
            rss_feeds: Vec::new(),
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn config_dir() -> PathBuf {
    home().join("Library/Application Support/Torrie")
}

/// The blocklist as last downloaded.
fn blocklist_path() -> PathBuf {
    config_dir().join("blocklist")
}

/// What only applies when Torrie starts.
type Network = (u16, bool, bool, u16, bool, [bool; 4], Option<String>);

impl Settings {
    fn path() -> PathBuf {
        config_dir().join("settings.json")
    }

    fn load() -> anyhow::Result<Self> {
        let path = Self::path();
        match std::fs::read(&path) {
            Ok(bytes) => {
                let mut s: Self = serde_json::from_slice(&bytes)
                    .with_context(|| format!("invalid {}", path.display()))?;
                s.sanitize();
                Ok(s)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let s = Self::default();
                s.save()?;
                Ok(s)
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn save(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(config_dir())?;
        // It holds the remote control password.
        write_atomic(&Self::path(), &serde_json::to_vec_pretty(self)?, true)?;
        Ok(())
    }

    fn network(&self) -> Network {
        (
            self.peer_port,
            self.port_forwarding,
            self.rpc_enabled,
            self.rpc_port,
            self.rpc_lan,
            [self.random_port, self.utp, self.dht, self.lsd],
            self.blocklist_enabled.then(|| self.blocklist_url.clone()),
        )
    }

    /// Clamps every value to a sane range and resets relative folders; all writers (Settings window, RPC,
    /// hand edits) go through it.
    pub fn sanitize(&mut self) {
        // Relative folders would resolve against wherever Torrie was launched from.
        let downloads = home().join("Downloads");
        if !self.download_dir.is_absolute() {
            self.download_dir = downloads.clone();
        }
        if !self.watch_dir.is_absolute() {
            self.watch_dir = downloads;
        }
        let kbps = |k: &mut u32| *k = (*k).clamp(1, 1_000_000);
        for k in [
            &mut self.speed_limit_down_kbps,
            &mut self.speed_limit_up_kbps,
            &mut self.alt_speed_down_kbps,
            &mut self.alt_speed_up_kbps,
        ] {
            kbps(k);
        }
        self.peer_port = self.peer_port.max(1);
        self.rpc_port = self.rpc_port.max(1);
        self.peer_limit_per_torrent = self.peer_limit_per_torrent.clamp(1, 1000);
        self.queue_size = self.queue_size.clamp(1, 100);
        self.ratio_limit = (self.ratio_limit.clamp(0.01, 100.0) * 100.0).round() / 100.0;
        self.seed_time_limit = self.seed_time_limit.clamp(1, 365 * 24 * 60);
        self.alt_speed_begin = self.alt_speed_begin.min(24 * 60 - 1);
        self.alt_speed_end = self.alt_speed_end.min(24 * 60 - 1);
        self.alt_speed_days &= 0b111_1111;
    }

    fn limits(&self) -> LimitsConfig {
        let kbps = |on: bool, k: u32| {
            on.then(|| NonZeroU32::new(k.saturating_mul(1000)))
                .flatten()
        };
        let alt = self.alt_speed_enabled;
        LimitsConfig {
            download_bps: kbps(
                alt || self.speed_limit_down_enabled,
                if alt {
                    self.alt_speed_down_kbps
                } else {
                    self.speed_limit_down_kbps
                },
            ),
            upload_bps: kbps(
                alt || self.speed_limit_up_enabled,
                if alt {
                    self.alt_speed_up_kbps
                } else {
                    self.speed_limit_up_kbps
                },
            ),
        }
    }

    /// Whether the schedule wants alternative limits on at `minute` past midnight on weekday `wday` (0 = Sunday).
    /// A window that ends before it begins runs overnight; begin == end means all day.
    pub fn alt_scheduled(&self, minute: u16, wday: u32) -> bool {
        let (b, e) = (self.alt_speed_begin, self.alt_speed_end);
        let in_window = match b.cmp(&e) {
            std::cmp::Ordering::Less => (b..e).contains(&minute),
            std::cmp::Ordering::Greater => minute >= b || minute < e,
            std::cmp::Ordering::Equal => true,
        };
        in_window && self.alt_speed_days & (1 << wday) != 0
    }
}

pub struct FileRow {
    pub index: usize,
    pub name: String,
    pub len: u64,
    pub done: u64,
    pub wanted: bool,
}

pub struct PeerRow {
    pub addr: String,
    /// Country flag emoji, or empty.
    pub flag: String,
    pub client: String,
    pub kind: String,
    pub downloaded: u64,
    pub uploaded: u64,
}

/// Inspector data for one torrent. Only computed for the selected torrent.
pub struct Details {
    pub info_hash: String,
    pub folder: PathBuf,
    pub pieces: u32,
    pub piece_len: u32,
    pub files: Vec<FileRow>,
    pub peers: Vec<PeerRow>,
    pub trackers: Vec<String>,
    /// Which pieces are done; empty while the torrent is initializing.
    pub haves: Vec<bool>,
}

/// A pending URL add saved to `pending.json` so magnets still fetching metadata survive a relaunch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedPending {
    url: String,
    name: String,
    dir: PathBuf,
    paused: bool,
    review: bool,
}

/// A torrent being added: magnets wait here until their metadata arrives.
pub struct Pending {
    /// Counts down from `usize::MAX` so it never collides with librqbit's ids.
    pub id: usize,
    pub name: String,
    /// Known up front for magnets; empty for http links and torrent files.
    pub hash: String,
    pub dir: PathBuf,
    task: tokio::task::AbortHandle,
    /// Lookups restarted so far, and when the current one gets restarted.
    tries: u32,
    next: Instant,
    /// Cuts the current wait short with a fresh lookup ("Retry Now").
    retry_now: Arc<Notify>,
    /// Set once the metadata is in and the task is adding the torrent. From then on it's never aborted:
    /// `remove` just unlists it and the task undoes its add.
    starting: bool,
    /// Saved to `pending.json` so a magnet still fetching metadata resumes after a relaunch.
    saved: Option<SavedPending>,
}

/// A torrent whose metadata has arrived, waiting for the user to pick a folder and files before it starts.
pub struct Review {
    pub name: String,
    /// (file index, path inside the torrent, size); padding files left out.
    pub files: Vec<(usize, String, u64)>,
    pub wanted: HashSet<usize>,
    pub dir: PathBuf,
    pub paused: bool,
    /// The torrent's own subfolder, created inside `dir`.
    sub: PathBuf,
    meta: ListOnlyResponse,
}

impl Review {
    pub fn folder(&self) -> PathBuf {
        self.dir.join(&self.sub)
    }
}

/// The wait before retry number `n` (0-based): `first`, doubling each time, never more than `cap`.
fn backoff(first: Duration, n: u32, cap: Duration) -> Duration {
    first.saturating_mul(1 << n.min(20)).min(cap)
}

/// Automatic retry state for one torrent that has errored. Lives until the torrent recovers, is paused or removed,
/// or the user retries it by hand.
#[derive(Clone, Copy, Default)]
struct Retry {
    tries: u32,
    /// None once the tries ran out.
    next: Option<Instant>,
    /// Running since this moment without failing again.
    ok_since: Option<Instant>,
}

type Retries = Arc<Mutex<HashMap<usize, Retry>>>;
/// Per download: bytes last seen, since when, and kicks since it last made progress.
type Stalls = Arc<Mutex<HashMap<usize, (u64, Instant, u32)>>>;

/// Every torrent's [`fsm::Slot`], by id. Only ever locked briefly on its own: never while locking another engine
/// mutex or awaiting. Elsewhere the lock order is `verifying`, `pending`, then the rest (see [`Engine::rows`]).
type Slots = Arc<Mutex<HashMap<usize, fsm::Slot>>>;

/// A torrent between its removal and re-add by a re-check or move: it keeps its row, its id and its queue place.
struct Reloading {
    name: String,
    hash: String,
    /// True when it wasn't finished before the reload, so completing during re-check still notifies.
    incomplete: bool,
}

/// Written to `reloading/<hash>.json` (alongside `<hash>.torrent`) before a verify or move removes the torrent
/// from the session, and deleted once it's back. If Torrie quits mid-way, the next launch puts it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedReload {
    id: usize,
    name: String,
    hash: String,
    from_folder: PathBuf,
    to_folder: PathBuf,
    moves: Vec<(PathBuf, PathBuf)>,
    only_files: Option<Vec<usize>>,
    trackers: Vec<String>,
    paused: bool,
}

/// Runs every change to a torrent through its [`fsm::Slot`], one at a time. Cheap to clone; `watch` and `unstick`
/// hold one too.
#[derive(Clone)]
struct Ops {
    rt: tokio::runtime::Handle,
    session: Arc<Session>,
    slots: Slots,
    verifying: Arc<Mutex<HashMap<usize, Reloading>>>,
    reloading_dir: PathBuf,
    retries: Retries,
    settings: Arc<Mutex<Settings>>,
    errors: Arc<Mutex<Vec<String>>>,
    changed: Arc<Notify>,
}

impl Ops {
    /// Hands `cmd` to torrent `id`'s state machine; runs it now if nothing else is.
    fn submit(&self, id: usize, cmd: fsm::Cmd) -> fsm::Decision {
        let decision = {
            let mut slots = self.slots.lock().unwrap();
            slots.entry(id).or_default().submit(cmd.clone())
        };
        if decision == fsm::Decision::Run {
            self.rt.spawn(self.clone().drive(id, cmd));
        }
        decision
    }

    /// Runs `cmd`, then whatever waited behind it, until the slot is idle.
    async fn drive(self, id: usize, mut cmd: fsm::Cmd) {
        loop {
            let removed = match self.exec(id, &cmd).await {
                Ok(removed) => removed,
                Err(e) => {
                    eprintln!("Torrie: {e:#}");
                    // Torrie's own wishes come round again; only the user's need saying.
                    if matches!(
                        cmd,
                        fsm::Cmd::Pause(fsm::Source::User)
                            | fsm::Cmd::Resume(fsm::Source::User)
                            | fsm::Cmd::Reload(_)
                            | fsm::Cmd::Remove { .. }
                    ) {
                        report(&self.errors, format!("{e:#}"));
                    }
                    false
                }
            };
            self.changed.notify_one();
            let next = {
                let mut slots = self.slots.lock().unwrap();
                let Some(slot) = slots.get_mut(&id) else {
                    debug_assert!(false, "no slot for torrent {id}");
                    break;
                };
                let next = slot.finish(removed);
                // A removal ends the slot: the torrent has left the session, so nothing more is coming for it.
                if slot.idle() || slot.phase == fsm::Phase::Gone {
                    slots.remove(&id);
                }
                next
            };
            match next {
                Some(next) => cmd = next,
                None => break,
            }
        }
    }

    /// One command. `Ok(true)` once the torrent is removed (or already gone, for a removal).
    async fn exec(&self, id: usize, cmd: &fsm::Cmd) -> anyhow::Result<bool> {
        match cmd {
            fsm::Cmd::Pause(src) | fsm::Cmd::Resume(src) => {
                let paused = matches!(cmd, fsm::Cmd::Pause(_));
                let Some(handle) = self.session.get(TorrentIdOrHash::Id(id)) else {
                    if *src == fsm::Source::User {
                        anyhow::bail!("torrent not found");
                    }
                    return Ok(false);
                };
                // Already there (a click on a row that hadn't refreshed yet, a remote's "start all"):
                // librqbit would fail with "already paused" / "already live".
                let running = !handle.is_paused()
                    && !matches!(handle.stats().state, TorrentStatsState::Error);
                let ran = match (paused, running) {
                    (true, true) => {
                        self.session.pause(&handle).await?;
                        true
                    }
                    (false, false) => {
                        self.session.unpause(&handle).await?;
                        true
                    }
                    _ => false,
                };
                if ran && paused && *src == fsm::Source::Ratio {
                    let s = self.settings.lock().unwrap().clone();
                    plugins::run(plugins::DONE_SEEDING, id, &handle, &s);
                }
                Ok(false)
            }
            // Pause and resume: drops dead connections and asks trackers and the DHT for fresh peers. While it
            // runs the slot is `Busy(Kick)`, so its moment paused neither shows nor counts as paused by the user.
            fsm::Cmd::Kick => {
                let Some(h) = self.session.get(TorrentIdOrHash::Id(id)) else {
                    return Ok(false);
                };
                if self.session.pause(&h).await.is_ok()
                    && let Err(e) = self.session.unpause(&h).await
                {
                    eprintln!("Torrie: resuming after a peer refresh: {e:#}");
                }
                Ok(false)
            }
            fsm::Cmd::Reload(to) => self.reload(id, to).await,
            fsm::Cmd::Remove { delete_files } => {
                let Some(h) = self.session.get(TorrentIdOrHash::Id(id)) else {
                    return Ok(true);
                };
                self.session
                    .delete(TorrentIdOrHash::Id(id), *delete_files)
                    .await?;
                UPLOADED.lock().unwrap().remove(&h.info_hash().as_string());
                SEEDED.lock().unwrap().remove(&h.info_hash().as_string());
                if DATES
                    .lock()
                    .unwrap()
                    .remove(&h.info_hash().as_string())
                    .is_some()
                {
                    save_dates();
                }
                unqueue(&h.info_hash().as_string());
                Ok(true)
            }
        }
    }

    /// librqbit only re-hashes a torrent it adds without saved progress, and can't change a torrent's folder, so
    /// this removes it (keeping files; saved progress is dropped with it) and re-adds it under the same id with the
    /// same files, trackers and paused state, in its folder or, moving its data first, in `to`.
    async fn reload(&self, id: usize, to: &Option<(PathBuf, bool)>) -> anyhow::Result<bool> {
        let Some(h) = self.session.get(TorrentIdOrHash::Id(id)) else {
            return Ok(false);
        };
        let st = h.stats();
        if matches!(st.state, TorrentStatsState::Initializing { .. }) {
            return Ok(false); // already checking
        }
        let name = h.name().unwrap_or_else(|| h.info_hash().as_string());
        let hash_str = h.info_hash().as_string();
        self.verifying.lock().unwrap().insert(
            id,
            Reloading {
                name: name.clone(),
                hash: hash_str.clone(),
                incomplete: !st.finished,
            },
        );
        self.retries.lock().unwrap().remove(&id);
        let res = async {
            let out = h.output_folder().to_owned();
            let files: Vec<PathBuf> = h.with_metadata(|m| {
                m.file_infos
                    .iter()
                    .map(|f| f.relative_filename.clone())
                    .collect()
            })?;
            let (moves, folder) = match to {
                Some((dir, move_files)) => {
                    let (moves, folder) = move_plan(&out, &name, &files, dir);
                    (if *move_files { moves } else { vec![] }, folder)
                }
                None => (vec![], out.clone()),
            };
            if to.is_some() && folder == out {
                return Ok(());
            }
            let moves: Vec<_> = moves.into_iter().filter(|(from, _)| from.exists()).collect();
            for (_, dest) in &moves {
                anyhow::ensure!(!dest.exists(), "“{}” is already there", dest.display());
            }
            let s = self.settings.lock().unwrap().clone();
            let only_files = h.only_files();
            let trackers: Vec<String> = h.shared().trackers.iter().map(|u| u.to_string()).collect();
            let paused = matches!(st.state, TorrentStatsState::Paused);
            let mut opts = AddTorrentOptions {
                overwrite: true,
                output_folder: Some(folder.to_string_lossy().into_owned()),
                only_files: only_files.clone(),
                trackers: Some(trackers.clone()),
                peer_limit: Some(s.peer_limit_per_torrent),
                preferred_id: Some(id),
                paused,
                ..Default::default()
            };
            let bytes = h.with_metadata(|m| m.torrent_bytes.clone())?;
            let info_hash = h.info_hash();
            let record = SavedReload {
                id,
                name: name.clone(),
                hash: hash_str.clone(),
                from_folder: out.clone(),
                to_folder: folder.clone(),
                moves: moves.clone(),
                only_files,
                trackers,
                paused,
            };
            save_reload(&self.reloading_dir, &record, &bytes)
                .context("saving recovery state before reload")?;
            self.session
                .delete(TorrentIdOrHash::Id(id), false)
                .await?;
            // `mv` copies across volumes. If it fails, the torrent goes back where it was.
            let mut failed = None;
            for (from, dest) in &moves {
                if let Some(parent) = dest.parent() {
                    _ = std::fs::create_dir_all(parent);
                }
                let mv = tokio::process::Command::new("/bin/mv")
                    .arg(from)
                    .arg(dest)
                    .kill_on_drop(true)
                    .output()
                    .await;
                if let Err(e) = mv.map_err(anyhow::Error::from).and_then(|o| {
                    let err = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                    anyhow::ensure!(o.status.success(), "{err}");
                    Ok(())
                }) {
                    failed = Some(e.context(format!("Moving “{name}”")));
                    opts.output_folder = Some(out.to_string_lossy().into_owned());
                    break;
                }
            }
            match self
                .session
                .add_torrent(AddTorrent::from_bytes(bytes), Some(opts))
                .await
                .with_context(|| format!("“{name}” was removed for verifying and couldn't be re-added; open it again"))?
            {
                AddTorrentResponse::Added(..) => {}
                // The same torrent, e.g. added again by hand meanwhile: nothing was lost.
                AddTorrentResponse::AlreadyManaged(_, h) if h.info_hash() == info_hash => {}
                // Its id went to another torrent in the gap, so ours never came back.
                AddTorrentResponse::AlreadyManaged(..) | AddTorrentResponse::ListOnly(_) => {
                    anyhow::bail!("“{name}” was removed for verifying and couldn't be re-added: its id was taken; open it again")
                }
            }
            clear_reload(&self.reloading_dir, &hash_str);
            failed.map_or(Ok(()), Err)
        }
        .await;
        self.verifying.lock().unwrap().remove(&id);
        res.map(|()| false)
    }
}

pub struct Engine {
    rt: Runtime,
    pub session: Arc<Session>,
    /// Failures the window shows, oldest first, until dismissed (see [`Engine::report`]).
    pub errors: Arc<Mutex<Vec<String>>>,
    pub pending: Arc<Mutex<Vec<Pending>>>,
    reviews: Arc<Mutex<Vec<Review>>>,
    /// Ids of torrents the user added again from the window; it points them out.
    duplicates: Arc<Mutex<Vec<usize>>>,
    retries: Retries,
    stalls: Stalls,
    ops: Ops,
    /// When each transfer last had traffic (see [`LINGER`]).
    busy: Mutex<HashMap<usize, Instant>>,
    /// Recent (when, downloaded, uploaded) byte counters per live transfer (see [`SPEED_WINDOW`]).
    speeds: Mutex<HashMap<usize, VecDeque<(Instant, u64, u64)>>>,
    /// Torrents being verified (id → name and hash): briefly out of the session while they're re-added.
    verifying: Arc<Mutex<HashMap<usize, Reloading>>>,
    /// Signalled whenever an operation finishes, so the UI refreshes now rather than on its next tick.
    changed: Arc<Notify>,
    pending_seq: AtomicUsize,
    next_id: Arc<Mutex<usize>>,
    /// The session's default output folder (the download folder at launch).
    session_dir: PathBuf,
    settings: Arc<Mutex<Settings>>,
    /// Port and RPC settings only apply when the session starts.
    started_with: Network,
}

impl Engine {
    pub fn start() -> anyhow::Result<Self> {
        let mut settings = Settings::load()?;
        let mut changed = plugins::migrate_notify(&plugins::dir(), &mut settings);
        if settings.random_port {
            // The dynamic range (49152–65535), which nothing registers.
            // SAFETY: a plain libc call with no pointers.
            settings.peer_port = 49152 + unsafe { libc::arc4random_uniform(16384) } as u16;
            changed = true;
        }
        if changed {
            settings.save()?;
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        // The configured port first; if it's taken, let the OS pick. Then the same without a blocklist that
        // won't load, rather than not starting at all.
        let errors: Arc<Mutex<Vec<String>>> = Default::default();
        let port = settings.peer_port;
        let mut res = Err(anyhow::anyhow!("no attempt"));
        for (port, blocklist) in [(port, true), (0, true), (port, false), (0, false)] {
            res = rt.block_on(Session::new_with_opts(
                settings.download_dir.clone(),
                options(&settings, port, blocklist),
            ));
            match &res {
                Ok(_) => break,
                Err(e) if blocklist && settings.blocklist_enabled && port == 0 => report(
                    &errors,
                    format!("The blocklist couldn't be loaded, so no peers are blocked: {e:#}"),
                ),
                Err(_) => {}
            }
        }
        let session = res.context("starting torrent session")?;
        let reloading_dir = reloading_dir();
        rt.block_on(recover_reloads(
            &reloading_dir,
            &session,
            &settings,
            &errors,
        ));
        plugins::seed();
        load_uploaded();
        load_queue();
        let started_with = settings.network();
        let session_dir = settings.download_dir.clone();
        let settings = Arc::new(Mutex::new(settings));
        let stalls = Stalls::default();
        let retries = Retries::default();
        let verifying = Arc::new(Mutex::new(HashMap::new()));
        let changed = Arc::new(Notify::new());
        let ops = Ops {
            rt: rt.handle().clone(),
            session: session.clone(),
            slots: Default::default(),
            verifying: verifying.clone(),
            reloading_dir,
            retries: retries.clone(),
            settings: settings.clone(),
            errors: errors.clone(),
            changed: changed.clone(),
        };
        rt.spawn(unstick(session.clone(), stalls.clone(), ops.clone()));
        rt.spawn(watch(
            session.clone(),
            settings.clone(),
            retries.clone(),
            stalls.clone(),
            ops.clone(),
        ));
        let engine = Self {
            rt,
            session,
            errors,
            pending: Default::default(),
            reviews: Default::default(),
            duplicates: Default::default(),
            retries,
            stalls,
            ops,
            busy: Default::default(),
            speeds: Default::default(),
            verifying,
            changed,
            pending_seq: Default::default(),
            next_id: Default::default(),
            session_dir,
            started_with,
            settings,
        };
        for p in load_pending_from(&pending_path()) {
            engine.add(
                AddTorrent::from_url(p.url),
                p.name,
                Some(p.dir),
                p.paused,
                p.review,
            );
        }
        engine.refresh_blocklist(false);
        Ok(engine)
    }

    /// Downloads the blocklist for the next launch: now with `force`, else when it's missing or a week old.
    pub fn refresh_blocklist(&self, force: bool) {
        let s = self.settings();
        let path = blocklist_path();
        let fresh = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() < 7 * 86400));
        if !s.blocklist_enabled || (fresh && !force) {
            return;
        }
        self.run(async move {
            let part = path.with_extension("part");
            let out = tokio::process::Command::new("/usr/bin/curl")
                .args([
                    "-fsSL",
                    "--proto",
                    "=http,https,file",
                    "--max-time",
                    "300",
                    "-o",
                ])
                .arg(&part)
                .arg(&s.blocklist_url)
                .output()
                .await
                .context("curl")?;
            anyhow::ensure!(
                out.status.success(),
                "Downloading the blocklist failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            std::fs::rename(&part, &path).context("saving the blocklist")
        });
    }

    /// Address ranges the blocklist loaded at launch holds; 0 without one.
    pub fn blocklist_size(&self) -> usize {
        self.session.blocklist.len()
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Applies what can change live (speed limits, ratio, folder for new torrents) and saves to disk.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        let old = self.settings().network().6;
        if let Err(e) = update(&self.session, &self.settings, f) {
            self.report(format!("saving settings: {e:#}"));
        }
        let new = self.settings().network().6;
        if new.is_some() && new != old {
            self.refresh_blocklist(true);
        }
    }

    /// Queues an error for the window; one already waiting isn't queued twice.
    pub fn report(&self, e: String) {
        report(&self.errors, e);
    }

    pub fn needs_restart(&self) -> bool {
        let s = self.settings.lock().unwrap();
        s.network() != self.started_with
    }

    pub fn listen_port(&self) -> Option<u16> {
        self.session.listen_addr().map(|a| a.port())
    }

    /// Resolves `true` as soon as an operation finishes, or `false` at `deadline`.
    pub fn changed_before(&self, deadline: Instant) -> tokio::task::JoinHandle<bool> {
        let changed = self.changed.clone();
        self.rt.spawn(async move {
            tokio::time::timeout_at(deadline.into(), changed.notified())
                .await
                .is_ok()
        })
    }

    /// For awaiting tokio work from the UI: `runtime().spawn(…)` gives a handle any executor can await.
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        self.rt.handle()
    }

    /// Runs `fut` on the engine's runtime; an error shows in the window.
    pub fn run(
        &self,
        fut: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let (errors, changed) = (self.errors.clone(), self.changed.clone());
        self.rt.spawn(async move {
            if let Err(e) = fut.await {
                eprintln!("Torrie: {e:#}");
                report(&errors, format!("{e:#}"));
            }
            changed.notify_one();
        })
    }

    /// Magnets only show up in the session once their metadata arrives; `pending` lists them meanwhile.
    /// `dir` replaces the download folder for this torrent. With `review`, the torrent waits in
    /// [`Engine::take_reviews`] for [`Engine::confirm`] instead of starting.
    pub fn add(
        &self,
        add: AddTorrent<'static>,
        name: String,
        dir: Option<PathBuf>,
        paused: bool,
        review: bool,
    ) {
        let (session, pending, next_id) = (
            self.session.clone(),
            self.pending.clone(),
            self.next_id.clone(),
        );
        let (reviews, duplicates, label) =
            (self.reviews.clone(), self.duplicates.clone(), name.clone());
        let reserved = self.verifying.clone();
        let (s, session_dir) = (self.settings(), self.session_dir.clone());
        let dir = dir.unwrap_or_else(|| s.download_dir.clone());
        let magnet = match &add {
            AddTorrent::Url(u) => Magnet::parse(u).ok().and_then(|m| m.as_id20()),
            _ => None,
        };
        let saved = match &add {
            AddTorrent::Url(u) => Some(SavedPending {
                url: u.to_string(),
                name: name.clone(),
                dir: dir.clone(),
                paused,
                review,
            }),
            AddTorrent::TorrentFileBytes(_) => None,
        };
        let (hash, pending_dir) = (
            magnet.map(|h| h.as_string()).unwrap_or_default(),
            dir.clone(),
        );
        let pending_id = usize::MAX - self.pending_seq.fetch_add(1, Ordering::Relaxed);
        let retry_now = Arc::new(Notify::new());
        let (retry, changed) = (retry_now.clone(), self.changed.clone());
        // Held across the spawn so the task can't finish and unlist itself before it's listed.
        let mut list = self.pending.lock().unwrap();
        let task = self.run(async move {
            let res = async {
                // Already here: say so (window adds only; scripts re-adding are fine) and skip the metadata fetch.
                let dup = |id: usize| {
                    if review {
                        duplicates.lock().unwrap().push(id);
                    }
                };
                if let Some(h) = magnet.and_then(|h| session.get(TorrentIdOrHash::Hash(h))) {
                    return Ok(dup(h.id()));
                }
                // Resolve metadata first: librqbit picks the per-torrent subfolder relative to the folder the
                // session started with, and we re-root it on the current download folder (it can change live).
                // librqbit can sit on a magnet forever once its first peers go quiet; start the lookup over.
                let mut tries = 0;
                let res = loop {
                    let add = match &add {
                        AddTorrent::Url(u) => AddTorrent::Url(u.clone()),
                        AddTorrent::TorrentFileBytes(b) => AddTorrent::TorrentFileBytes(b.clone()),
                    };
                    let list = AddTorrentOptions {
                        list_only: true,
                        ..Default::default()
                    };
                    let wait = backoff(METADATA_RETRY, tries, METADATA_CAP);
                    if let Some(p) = pending
                        .lock()
                        .unwrap()
                        .iter_mut()
                        .find(|p| p.id == pending_id)
                    {
                        (p.tries, p.next) = (tries, Instant::now() + wait);
                    }
                    tokio::select! {
                        res = session.add_torrent(add, Some(list)) => break res?,
                        _ = tokio::time::sleep(wait) => tries += 1,
                        // By hand: a fresh lookup, and the backoff starts over.
                        _ = retry.notified() => tries = 0,
                    }
                    changed.notify_one();
                };
                let AddTorrentResponse::ListOnly(meta) = res else {
                    return Ok(());
                };
                // Metadata in: past here aborting could leave the torrent half-added, so `remove` only
                // unlists us and each finish below undoes its own work if that happened.
                {
                    let mut l = pending.lock().unwrap();
                    let Some(p) = l.iter_mut().find(|p| p.id == pending_id) else {
                        return Ok(()); // removed while the metadata was still coming
                    };
                    p.starting = true;
                }
                // Unlists us; true if `remove` already had, i.e. the add was cancelled. One lock for both, so a
                // removal can't land between the check and the unlisting.
                let cancelled = || {
                    let mut l = pending.lock().unwrap();
                    let before = l.len();
                    let had_saved = l.iter().any(|p| p.id == pending_id && p.saved.is_some());
                    l.retain(|p| p.id != pending_id);
                    if had_saved && l.len() != before {
                        save_pending(&l);
                    }
                    l.len() == before
                };
                if let Some(h) = session.get(TorrentIdOrHash::Hash(meta.info_hash)) {
                    if !cancelled() {
                        dup(h.id());
                    }
                    return Ok(());
                }
                let sub = meta
                    .output_folder
                    .strip_prefix(&session_dir)
                    .unwrap_or(Path::new(""))
                    .to_owned();
                if review {
                    let files: Vec<_> = meta
                        .info
                        .iter_file_details()
                        .enumerate()
                        .filter(|(_, f)| !f.attrs().padding)
                        .map(|(i, f)| {
                            (
                                i,
                                f.filename.to_pathbuf().to_string_lossy().into_owned(),
                                f.len,
                            )
                        })
                        .collect();
                    let wanted = files.iter().map(|f| f.0).collect();
                    let name = meta.info.name().map_or(label, |n| n.into_owned());
                    if !cancelled() {
                        reviews.lock().unwrap().push(Review {
                            name,
                            files,
                            wanted,
                            dir,
                            paused,
                            sub,
                            meta,
                        });
                    }
                    return Ok(());
                }
                let hash = meta.info_hash.as_string();
                let started = start(
                    &session,
                    &next_id,
                    &s,
                    meta,
                    dir.join(sub),
                    None,
                    paused,
                    &reserved,
                )
                .await;
                if cancelled()
                    && let Ok(Started::Added(id)) = started
                {
                    session.delete(TorrentIdOrHash::Id(id), false).await?;
                    unqueue(&hash);
                }
                started.map(drop)
            }
            .await;
            {
                let mut l = pending.lock().unwrap();
                let had_saved = l.iter().any(|p| p.id == pending_id && p.saved.is_some());
                l.retain(|p| p.id != pending_id);
                if had_saved {
                    save_pending(&l);
                }
            }
            res
        });
        let has_saved = saved.is_some();
        list.push(Pending {
            id: pending_id,
            name,
            hash,
            dir: pending_dir,
            task: task.abort_handle(),
            tries: 0,
            next: Instant::now(),
            retry_now,
            starting: false,
            saved,
        });
        if has_saved {
            save_pending(&list);
        }
    }

    /// Adds the `.torrent` files in the watch folder, renaming each to `….torrent.added` so it's only added once.
    pub fn add_watched(&self) {
        let s = self.settings();
        if !s.watch_enabled {
            return;
        }
        let Ok(dir) = std::fs::read_dir(&s.watch_dir) else {
            return;
        };
        let torrents = dir.flatten().map(|e| e.path()).filter(|p| {
            p.extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("torrent"))
        });
        for path in torrents {
            let mut done = path.clone().into_os_string();
            done.push(".added");
            // Not renamed means it'd be added again next pass.
            let bytes =
                match std::fs::read(&path).and_then(|b| std::fs::rename(&path, &done).map(|_| b)) {
                    Ok(b) => b,
                    Err(e) => {
                        self.report(format!("Watch folder: {}: {e}", path.display()));
                        continue;
                    }
                };
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            self.add(
                AddTorrent::from_bytes(bytes),
                name,
                None,
                !s.start_added,
                false,
            );
        }
    }

    /// Torrents added with `review` whose metadata has arrived since the last call.
    pub fn take_reviews(&self) -> Vec<Review> {
        std::mem::take(&mut self.reviews.lock().unwrap())
    }

    /// Starts a reviewed torrent with the folder and files picked for it.
    pub fn confirm(&self, r: Review) {
        let (session, next_id, s) = (self.session.clone(), self.next_id.clone(), self.settings());
        let (duplicates, reserved) = (self.duplicates.clone(), self.verifying.clone());
        let folder = r.folder();
        let only = (r.wanted.len() < r.files.len()).then(|| r.wanted.into_iter().collect());
        self.run(async move {
            // Added meanwhile, e.g. from a second Add window for the same torrent.
            if let Started::Already(id) = start(
                &session, &next_id, &s, r.meta, folder, only, r.paused, &reserved,
            )
            .await?
            {
                duplicates.lock().unwrap().push(id);
            }
            Ok(())
        });
    }

    /// Torrents added again from the window since the last call.
    pub fn take_duplicates(&self) -> Vec<usize> {
        std::mem::take(&mut self.duplicates.lock().unwrap())
    }

    /// One torrent as the window and the APIs show it: the moment a peer refresh spends paused doesn't show.
    pub fn row(&self, id: usize, h: &ManagedTorrent) -> Row {
        let mut r = Row::new(id, h);
        if r.state == State::Paused
            && self
                .ops
                .slots
                .lock()
                .unwrap()
                .get(&id)
                .is_some_and(fsm::Slot::kicking)
        {
            r.state = if h.stats().finished {
                State::Seeding
            } else {
                State::Downloading
            };
        }
        self.smooth(&mut r, h);
        r
    }

    /// Replaces librqbit's twitchy speeds with an average over [`SPEED_WINDOW`], sampled whenever rows are read.
    fn smooth(&self, r: &mut Row, h: &ManagedTorrent) {
        let mut speeds = self.speeds.lock().unwrap();
        let Some(live) = h.live() else {
            speeds.remove(&r.id);
            return;
        };
        let st = live.stats_snapshot();
        let samples = speeds.entry(r.id).or_default();
        // Until there's a second of history (just started, or nobody read rows for a while), keep librqbit's.
        if let Some(bps) = average(samples, Instant::now(), st.fetched_bytes, st.uploaded_bytes) {
            (r.down_bps, r.up_bps) = bps;
        }
    }

    /// Every transfer, including magnets still waiting for metadata.
    pub fn rows(&self) -> Vec<Row> {
        // Lock order: verifying, pending, then the session and the rest. Nothing may take these two in another order.
        // Held across the whole snapshot: a verify or pending add that moves into the session between reads would
        // otherwise be in neither and its row would vanish for a frame, dropping the window's selection.
        let verifying = self.verifying.lock().unwrap();
        let pending = self.pending.lock().unwrap();
        let mut rows: Vec<Row> = self
            .session
            .with_torrents(|it| it.map(|(id, h)| self.row(id, h)).collect());
        let now = Instant::now();
        let secs = |at: Instant| at.saturating_duration_since(now).as_secs();
        let (retries, stalls) = (self.retries.lock().unwrap(), self.stalls.lock().unwrap());
        let mut busy = self.busy.lock().unwrap();
        busy.retain(|_, at| now.duration_since(*at) < LINGER);
        for r in &mut rows {
            if r.active() {
                busy.insert(r.id, now);
            } else {
                r.recent = matches!(r.state, State::Downloading | State::Seeding)
                    && busy.contains_key(&r.id);
            }
            match r.state {
                State::Error => {
                    if let Some(x) = retries.get(&r.id) {
                        (r.tries, r.retry_in) = (x.tries, x.next.map(secs));
                    }
                }
                State::Downloading => {
                    if let Some(&(_, since, kicks)) = stalls.get(&r.id).filter(|s| s.2 > 0) {
                        (r.tries, r.retry_in) =
                            (kicks, Some(secs(since + backoff(STALL, kicks, STALL_CAP))));
                    }
                }
                _ => {}
            }
        }
        // A verify in its remove/re-add gap keeps its row (and selection) as "Checking".
        for (&id, reloading) in verifying.iter() {
            if !rows.iter().any(|r| r.id == id) {
                let (added, completed) = dates(&reloading.hash);
                rows.push(Row {
                    hash: reloading.hash.clone(),
                    state: State::Checking,
                    added,
                    completed,
                    ..Row::pending(id, &reloading.name)
                });
            }
        }
        let ids: HashSet<usize> = rows.iter().map(|r| r.id).collect();
        self.speeds.lock().unwrap().retain(|id, _| ids.contains(id));
        // librqbit keeps torrents in a HashMap; without this, adding one can reshuffle the whole list.
        rows.sort_by_key(|r| r.id);
        rows.extend(pending.iter().map(|p| Row {
            hash: p.hash.clone(),
            tries: p.tries,
            retry_in: (p.tries > 0).then(|| secs(p.next)),
            ..Row::pending(p.id, &p.name)
        }));
        rows
    }

    /// Restarts a magnet's metadata lookup now instead of at its next scheduled retry.
    pub fn retry_now(&self, id: usize) {
        if let Some(p) = self.pending.lock().unwrap().iter().find(|p| p.id == id) {
            p.retry_now.notify_one();
        }
    }

    fn is_pending(&self, id: usize) -> bool {
        self.pending.lock().unwrap().iter().any(|p| p.id == id)
    }

    pub fn set_paused(&self, id: usize, paused: bool) {
        if self.is_pending(id) {
            return;
        }
        // By hand, a queued download starts now, or stays paused and out of the queue.
        if let Some(h) = self.session.get(TorrentIdOrHash::Id(id)) {
            unqueue(&h.info_hash().as_string());
        }
        // Pausing hands the torrent to the user; resuming by hand starts automatic retries over. Stopping a
        // failed torrent (from a remote; the window offers Retry) stops its automatic retries too.
        let errored = self
            .session
            .get(TorrentIdOrHash::Id(id))
            .is_some_and(|h| matches!(h.stats().state, TorrentStatsState::Error));
        let mut retries = self.retries.lock().unwrap();
        if paused && errored {
            retries.entry(id).or_default().next = None;
        } else {
            retries.remove(&id);
        }
        drop(retries);
        self.ops.submit(
            id,
            if paused {
                fsm::Cmd::Pause(fsm::Source::User)
            } else {
                fsm::Cmd::Resume(fsm::Source::User)
            },
        );
    }

    /// Re-checks every piece on disk.
    pub fn verify(&self, id: usize) {
        self.ops.submit(id, fsm::Cmd::Reload(None));
    }

    /// Moves a torrent's data into `dir` (without `move_files`, uses a copy already there), then re-checks it there.
    pub fn relocate(&self, id: usize, dir: PathBuf, move_files: bool) {
        self.ops
            .submit(id, fsm::Cmd::Reload(Some((dir, move_files))));
    }

    /// Fresh tracker announces and DHT lookups ("Ask for More Peers").
    pub fn reannounce(&self, id: usize) {
        let Some(h) = self.session.get(TorrentIdOrHash::Id(id)) else {
            return;
        };
        if !matches!(h.stats().state, TorrentStatsState::Live) {
            return;
        }
        self.ops.submit(id, fsm::Cmd::Kick);
    }

    /// Removing a pending add cancels it.
    pub fn remove(&self, id: usize, delete_files: bool) {
        let mut pending = self.pending.lock().unwrap();
        if let Some(i) = pending.iter().position(|p| p.id == id) {
            // Once it's adding the torrent, aborting could leave it added anyway or paused: unlist it
            // and let the task undo its add.
            let p = pending.remove(i);
            if p.saved.is_some() {
                save_pending(&pending);
            }
            if !p.starting {
                p.task.abort();
            }
            self.changed.notify_one();
            return;
        }
        drop(pending);
        self.ops.submit(id, fsm::Cmd::Remove { delete_files });
    }

    pub fn set_file_wanted(&self, id: usize, file: usize, wanted: bool) {
        let session = self.session.clone();
        self.run(async move {
            let handle = session
                .get(TorrentIdOrHash::Id(id))
                .context("torrent not found")?;
            let all = handle.with_metadata(|m| m.file_infos.len())?;
            let mut set: HashSet<usize> = handle
                .only_files()
                .map_or_else(|| (0..all).collect(), HashSet::from_iter);
            if wanted {
                set.insert(file)
            } else {
                set.remove(&file)
            };
            anyhow::ensure!(!set.is_empty(), "At least one file must stay selected");
            session.update_only_files(&handle, &set).await
        });
    }

    pub fn set_all_files_wanted(&self, id: usize) {
        let session = self.session.clone();
        self.run(async move {
            let handle = session
                .get(TorrentIdOrHash::Id(id))
                .context("torrent not found")?;
            let all = handle.with_metadata(|m| m.file_infos.len())?;
            session
                .update_only_files(&handle, &(0..all).collect())
                .await
        });
    }

    /// Opens one file in a media player while it downloads, resuming the torrent if it's paused.
    pub fn play(&self, id: usize, file: usize, name: &str) {
        let url = match crate::stream::url(self, id, file, name) {
            Ok(url) => url,
            Err(e) => return self.report(format!("{e:#}")),
        };
        self.set_paused(id, false);
        self.run(crate::stream::open(url));
    }

    /// The magnet link for a torrent, with its trackers.
    pub fn magnet(&self, id: usize) -> Option<String> {
        let h = self.session.get(TorrentIdOrHash::Id(id))?;
        let name = h.name().unwrap_or_default();
        Some(crate::format::magnet_link(
            &h.info_hash().as_string(),
            &name,
            &trackers(&h),
        ))
    }

    pub fn details(&self, id: usize) -> Option<Details> {
        let h = self.session.get(TorrentIdOrHash::Id(id))?;
        // The piece bitfield is only public through the HTTP-API wrapper, which is just a session handle.
        let haves = Api::new(self.session.clone(), None)
            .api_dump_haves(TorrentIdOrHash::Id(id))
            .map(|(bf, n)| (0..n as usize).map(|i| bf[i]).collect())
            .unwrap_or_default();
        Some(details(&h, haves))
    }

    /// An engine on a fresh offline session in `dir`, without the background tasks or the user's settings.
    #[cfg(test)]
    pub fn offline(dir: PathBuf) -> Self {
        let rt = Runtime::new().unwrap();
        let opts = SessionOptions {
            dht: None,
            listen: None,
            persistence: None,
            ..Default::default()
        };
        let session = rt
            .block_on(Session::new_with_opts(dir.clone(), opts))
            .unwrap();
        let settings = Arc::new(Mutex::new(Settings::default()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let retries = Retries::default();
        let verifying = Arc::new(Mutex::new(HashMap::new()));
        let changed = Arc::new(Notify::new());
        let ops = Ops {
            rt: rt.handle().clone(),
            session: session.clone(),
            slots: Default::default(),
            verifying: verifying.clone(),
            reloading_dir: dir.join("reloading"),
            retries: retries.clone(),
            settings: settings.clone(),
            errors: errors.clone(),
            changed: changed.clone(),
        };
        let started_with = settings.lock().unwrap().network();
        Self {
            rt,
            session,
            errors,
            pending: Default::default(),
            reviews: Default::default(),
            duplicates: Default::default(),
            retries,
            stalls: Default::default(),
            ops,
            busy: Default::default(),
            speeds: Default::default(),
            verifying,
            changed,
            pending_seq: Default::default(),
            next_id: Default::default(),
            session_dir: dir,
            started_with,
            settings,
        }
    }

    /// Flush resume state before the process exits.
    pub fn stop(&self) {
        self.rt.block_on(self.session.stop());
    }
}

fn report(errors: &Mutex<Vec<String>>, e: String) {
    let mut errors = errors.lock().unwrap();
    if !errors.contains(&e) {
        errors.push(e);
    }
}

/// Replaces `path` with `bytes` through a temporary file and a rename, so a crash never leaves it half-written.
/// `private` files are readable by this user only, from their first byte.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut temp = path.as_os_str().to_owned();
    temp.push(".part");
    let temp = PathBuf::from(temp);
    match std::fs::remove_file(&temp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(if private { 0o600 } else { 0o644 })
        .open(&temp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    std::fs::rename(&temp, path)
}

/// What moving a torrent with output folder `out` into `dir` moves, as (from, to) paths, and its new output folder.
/// A torrent with its own folder moves that folder; a single file moves on its own.
fn move_plan(
    out: &Path,
    name: &str,
    files: &[PathBuf],
    dir: &Path,
) -> (Vec<(PathBuf, PathBuf)>, PathBuf) {
    let base = plugins::torrent_dir(out, name);
    match out.strip_prefix(&base) {
        Ok(sub) if !sub.as_os_str().is_empty() => {
            (vec![(out.to_owned(), dir.join(sub))], dir.join(sub))
        }
        _ => (
            files.iter().map(|f| (out.join(f), dir.join(f))).collect(),
            dir.to_owned(),
        ),
    }
}

/// What [`start`] did.
#[derive(Debug, PartialEq)]
enum Started {
    /// Added to the session under this id.
    Added(usize),
    /// Already in the session under this id.
    Already(usize),
}

/// Adds a torrent whose metadata is already resolved.
async fn start(
    session: &Arc<Session>,
    next_id: &Mutex<usize>,
    s: &Settings,
    meta: ListOnlyResponse,
    folder: PathBuf,
    only_files: Option<Vec<usize>>,
    paused: bool,
    reserved: &Mutex<HashMap<usize, Reloading>>,
) -> anyhow::Result<Started> {
    let folder = folder.to_string_lossy().into_owned();
    // A full queue: the download waits its turn, paused, until `watch` starts it.
    let queue = !paused && s.queue_enabled && {
        let stats: Vec<_> = session.with_torrents(|it| it.map(|(id, h)| (id, h.stats())).collect());
        busy(
            stats.iter().map(|(id, st)| (*id, st)),
            &HashSet::new(),
            &HashSet::new(),
        ) >= s.queue_size
    };
    let paused = paused || queue;
    loop {
        // librqbit's JSON persistence hands out "highest saved id + 1", so concurrent adds collide
        // and all but one come back as AlreadyManaged. Hand out ids ourselves.
        let floor = session.with_torrents(|it| it.map(|(id, _)| id + 1).max().unwrap_or(0));
        // Ids of torrents briefly out of the session for a re-check: librqbit would call a collision
        // with one of those "already managed" and the re-add would be dropped.
        let held = reserved
            .lock()
            .unwrap()
            .keys()
            .map(|id| id + 1)
            .max()
            .unwrap_or(0);
        let floor = floor.max(held);
        let id = {
            let mut n = next_id.lock().unwrap();
            *n = (*n).max(floor) + 1;
            *n - 1
        };
        let opts = AddTorrentOptions {
            // Reuse data already on disk (it gets verified).
            overwrite: true,
            output_folder: Some(folder.clone()),
            only_files: only_files.clone(),
            peer_limit: Some(s.peer_limit_per_torrent),
            initial_peers: Some(meta.seen_peers.clone()),
            preferred_id: Some(id),
            paused,
            ..Default::default()
        };
        let bytes = AddTorrent::from_bytes(meta.torrent_bytes.clone());
        match session.add_torrent(bytes, Some(opts)).await? {
            // The id belonged to a torrent still being restored from disk; try the next one.
            AddTorrentResponse::AlreadyManaged(_, h) if h.info_hash() != meta.info_hash => continue,
            AddTorrentResponse::Added(id, h) => {
                if queue {
                    let mut q = QUEUE.lock().unwrap();
                    q.push(h.info_hash().as_string());
                    save_queue(&q);
                }
                date(h.info_hash().as_string(), false);
                plugins::run(plugins::ADDED, id, &h, s);
                return Ok(Started::Added(id));
            }
            AddTorrentResponse::AlreadyManaged(id, _) => return Ok(Started::Already(id)),
            AddTorrentResponse::ListOnly(_) => anyhow::bail!("unexpected list-only reply"),
        }
    }
}

fn details(h: &ManagedTorrent, haves: Vec<bool>) -> Details {
    let progress = h.stats().file_progress;
    let only = h.only_files();
    let (pieces, piece_len, files) = h
        .with_metadata(|m| {
            let files = m
                .file_infos
                .iter()
                .enumerate()
                .filter(|(_, f)| !f.attrs.padding)
                .map(|(i, f)| FileRow {
                    index: i,
                    name: f.relative_filename.to_string_lossy().into_owned(),
                    len: f.len,
                    done: progress.get(i).copied().unwrap_or(0),
                    wanted: only.as_ref().is_none_or(|o| o.contains(&i)),
                })
                .collect();
            (
                m.info.lengths().total_pieces(),
                m.info.lengths().default_piece_length(),
                files,
            )
        })
        .unwrap_or((0, 0, vec![]));
    let peers = h.live().map_or_else(Vec::new, |live| {
        live.per_peer_stats_snapshot(Default::default())
            .peers
            .into_iter()
            .map(|(addr, p)| PeerRow {
                flag: crate::format::peer_flag(&addr),
                addr,
                client: p.client_name.unwrap_or_default(),
                kind: p
                    .conn_kind
                    .map(|k| format!("{k:?}").to_uppercase())
                    .unwrap_or_default(),
                downloaded: p.counters.fetched_bytes,
                uploaded: p.counters.uploaded_bytes,
            })
            .collect()
    });
    Details {
        info_hash: h.info_hash().as_string(),
        folder: h.output_folder().to_owned(),
        pieces,
        piece_len,
        files,
        peers,
        trackers: trackers(h),
        haves,
    }
}

/// A torrent's tracker URLs, sorted.
pub fn trackers(h: &ManagedTorrent) -> Vec<String> {
    let mut trackers: Vec<String> = h.shared().trackers.iter().map(|u| u.to_string()).collect();
    trackers.sort();
    trackers
}

/// With `blocklist`, loads the downloaded blocklist if it's on.
fn options(s: &Settings, port: u16, blocklist: bool) -> SessionOptions {
    let blocklist = (blocklist && s.blocklist_enabled)
        .then(blocklist_path)
        .filter(|p| p.exists())
        .and_then(|p| url::Url::from_file_path(p).ok())
        .map(String::from);
    SessionOptions {
        blocklist_url: blocklist,
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(config_dir().join("session")),
        }),
        peer_id: Some(generate_azereus_style(*b"TO", (0, 1, 0, 0))),
        client_name_and_version: Some(format!("Torrie {}", env!("CARGO_PKG_VERSION"))),
        peer_limit: Some(s.peer_limit_per_torrent),
        dht: s.dht.then(Default::default),
        disable_local_service_discovery: !s.lsd,
        listen: Some(ListenerOptions {
            // librqbit still calls uTP not stable, hence the switch.
            mode: if s.utp {
                ListenerMode::TcpAndUtp
            } else {
                ListenerMode::TcpOnly
            },
            listen_addr: SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
            enable_upnp_port_forwarding: s.port_forwarding,
            ..Default::default()
        }),
        ratelimits: s.limits(),
        ..Default::default()
    }
}

/// Adds a sample of byte counters and returns (down, up) bytes/s over [`SPEED_WINDOW`], once it spans a second.
fn average(
    samples: &mut VecDeque<(Instant, u64, u64)>,
    now: Instant,
    down: u64,
    up: u64,
) -> Option<(f64, f64)> {
    // Counters start over when a transfer restarts.
    if samples.back().is_some_and(|&(_, d, u)| down < d || up < u) {
        samples.clear();
    }
    samples.retain(|&(at, ..)| now - at <= SPEED_WINDOW);
    if samples
        .back()
        .is_none_or(|&(at, ..)| now - at >= Duration::from_millis(250))
    {
        samples.push_back((now, down, up));
    }
    let &(at, d, u) = samples.front()?;
    let secs = (now - at).as_secs_f64();
    (secs >= 1.0).then(|| ((down - d) as f64 / secs, (up - u) as f64 / secs))
}

/// Restarts downloads that stopped making progress: a pause/resume drops dead connections and asks
/// trackers and the DHT for fresh peers.
async fn unstick(session: Arc<Session>, stalls: Stalls, ops: Ops) {
    let mut every = tokio::time::interval(Duration::from_secs(15));
    loop {
        every.tick().await;
        let live: Vec<_> = session.with_torrents(|it| {
            it.filter_map(|(id, h)| {
                let st = h.stats();
                (matches!(st.state, TorrentStatsState::Live) && !st.finished)
                    .then_some((id, st.progress_bytes))
            })
            .collect()
        });
        let now = Instant::now();
        let mut due = vec![];
        {
            let mut last = stalls.lock().unwrap();
            let ids: HashSet<usize> = live.iter().map(|(id, _)| *id).collect();
            last.retain(|id, _| ids.contains(id));
            for (id, bytes) in live {
                let (seen, since, kicks) = last.entry(id).or_insert((bytes, now, 0));
                if *seen != bytes {
                    (*seen, *since, *kicks) = (bytes, now, 0);
                // The rest start on the next pass, so a mass stall doesn't kick everything at once.
                } else if due.len() < KICKS_PER_PASS
                    && now - *since >= backoff(STALL, *kicks, STALL_CAP)
                {
                    (*since, *kicks) = (now, *kicks + 1);
                    due.push(id);
                }
            }
        }
        for id in due {
            ops.submit(id, fsm::Cmd::Kick);
        }
    }
}

/// Saves a settings change and applies the live parts (speed limits).
fn update(
    session: &Session,
    settings: &Mutex<Settings>,
    f: impl FnOnce(&mut Settings),
) -> anyhow::Result<()> {
    let mut s = settings.lock().unwrap();
    f(&mut s);
    s.sanitize();
    let limits = s.limits();
    session.ratelimits.set_download_bps(limits.download_bps);
    session.ratelimits.set_upload_bps(limits.upload_bps);
    s.save()
}

/// Advances every torrent's retry state; returns the errored torrents to restart now, taking a slot from `free` for
/// each one that needs one (an unfinished download waits for the queue).
fn retry_due(
    retries: &mut HashMap<usize, Retry>,
    torrents: impl Iterator<Item = (usize, TorrentStatsState, bool)>,
    now: Instant,
    free: &mut usize,
) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut due = vec![];
    for (id, state, needs_slot) in torrents {
        seen.insert(id);
        match state {
            TorrentStatsState::Error => {
                let r = retries.entry(id).or_insert(Retry {
                    next: Some(now + RETRY_FIRST),
                    ..Default::default()
                });
                r.ok_since = None;
                if r.next.is_some_and(|at| now >= at) {
                    // No slot: it stays due, unspent, until the queue has room.
                    if needs_slot && *free == 0 {
                        continue;
                    }
                    r.tries += 1;
                    r.next = (r.tries < RETRY_MAX)
                        .then(|| now + backoff(RETRY_FIRST, r.tries, Duration::MAX));
                    if needs_slot {
                        *free -= 1;
                    }
                    due.push(id);
                }
            }
            TorrentStatsState::Paused => _ = retries.remove(&id),
            TorrentStatsState::Live => {
                if let Some(r) = retries.get_mut(&id)
                    && now - *r.ok_since.get_or_insert(now) >= RETRY_HEALTHY
                {
                    retries.remove(&id);
                }
            }
            TorrentStatsState::Initializing { .. } => {}
        }
    }
    retries.retain(|id, _| seen.contains(id));
    due
}

/// Downloads using a slot of the download queue: running or checking, unfinished, and not `stalled` (no progress
/// for minutes, so a dead torrent doesn't hold up the line). `running` ids count whatever their state: a peer
/// refresh reads as paused for a moment but is still a running download.
fn busy<'a>(
    torrents: impl Iterator<Item = (usize, &'a librqbit::TorrentStats)>,
    stalled: &HashSet<usize>,
    running: &HashSet<usize>,
) -> usize {
    torrents
        .filter(|(id, st)| {
            !st.finished
                && (running.contains(id)
                    || matches!(
                        st.state,
                        TorrentStatsState::Live | TorrentStatsState::Initializing { .. }
                    ))
                && !stalled.contains(id)
        })
        .count()
}

/// Downloads waiting for a slot in the download queue, by info hash, first in line first. They wait paused.
static QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn queue_path() -> PathBuf {
    config_dir().join("queue.json")
}

fn load_queue() {
    *QUEUE.lock().unwrap() = std::fs::read(queue_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
}

fn save_queue(q: &[String]) {
    let res = serde_json::to_vec(q)
        .map_err(Into::into)
        .and_then(|b| write_atomic(&queue_path(), &b, false));
    if let Err(e) = res {
        eprintln!("Torrie: saving the download queue: {e}");
    }
}

/// Whether a torrent waits in the download queue.
pub fn queued(hash: &str) -> bool {
    QUEUE.lock().unwrap().iter().any(|h| h == hash)
}

/// 1-based place in the download queue.
pub fn queue_position(hash: &str) -> Option<usize> {
    QUEUE
        .lock()
        .unwrap()
        .iter()
        .position(|h| h == hash)
        .map(|i| i + 1)
}

fn unqueue(hash: &str) {
    let mut q = QUEUE.lock().unwrap();
    if let Some(i) = q.iter().position(|h| h == hash) {
        q.remove(i);
        save_queue(&q);
    }
}

/// Moves queued torrents to the `top`, `up` one, `down` one or to the `bottom` of the line.
pub fn queue_move(hashes: &HashSet<String>, how: &str) {
    let mut q = QUEUE.lock().unwrap();
    shift(&mut q, hashes, how);
    save_queue(&q);
}

fn shift(q: &mut [String], hashes: &HashSet<String>, how: &str) {
    let hit = |h: &String| hashes.contains(h);
    match how {
        "top" => q.sort_by_key(|h| !hit(h)),
        "bottom" => q.sort_by_key(hit),
        "up" => {
            for i in 1..q.len() {
                if hit(&q[i]) && !hit(&q[i - 1]) {
                    q.swap(i, i - 1);
                }
            }
        }
        "down" => {
            for i in (0..q.len().saturating_sub(1)).rev() {
                if hit(&q[i]) && !hit(&q[i + 1]) {
                    q.swap(i, i + 1);
                }
            }
        }
        _ => {}
    }
}

/// Takes up to `free` hashes off the front of the queue that are paused (`paused(hash)` is `Some(true)`), to
/// start. Drops ones that started some other way or are gone (`Some(false)`); keeps ones the caller says to wait
/// for (`None`: mid-verify or move).
fn dequeue(q: &mut Vec<String>, free: usize, paused: impl Fn(&str) -> Option<bool>) -> Vec<String> {
    let mut next = vec![];
    q.retain(|h| match paused(h) {
        Some(false) => false,
        Some(true) if next.len() < free => {
            next.push(h.clone());
            false
        }
        _ => true,
    });
    next
}

pub fn local_now() -> libc::tm {
    // SAFETY: localtime_r only writes into `tm`, and an all-zero tm is a valid value.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

/// Bytes uploaded ever, by info hash: (from earlier runs, librqbit's counter when [`watch`] last saw it).
/// librqbit's counter restarts at 0 whenever a torrent starts, and reads 0 while it's stopped, so `watch` banks it.
// Up to 2 s of upload before a pause goes uncounted; bank in `set_paused` if that ever matters.
static UPLOADED: Mutex<BTreeMap<String, (u64, u64)>> = Mutex::new(BTreeMap::new());

fn uploaded_path() -> PathBuf {
    config_dir().join("uploaded.json")
}

/// Milliseconds spent seeding ever, by info hash; saved and loaded with [`UPLOADED`].
static SEEDED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

fn seeded_path() -> PathBuf {
    config_dir().join("seeded.json")
}

/// When each torrent was added and when its download last finished, by info hash, in Unix seconds (0: unknown).
/// Torrents from before these were kept have neither.
static DATES: Mutex<BTreeMap<String, (u64, u64)>> = Mutex::new(BTreeMap::new());

fn dates_path() -> PathBuf {
    config_dir().join("dates.json")
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// (added, completed) of torrent `hash`.
pub fn dates(hash: &str) -> (u64, u64) {
    DATES.lock().unwrap().get(hash).copied().unwrap_or_default()
}

/// Notes that torrent `hash` was added (kept if it already was, as on a re-check's re-add) or finished now.
fn date(hash: String, completed: bool) {
    let now = unix_now();
    {
        let mut d = DATES.lock().unwrap();
        let e = d.entry(hash).or_default();
        if completed {
            e.1 = now;
        } else if e.0 == 0 {
            e.0 = now;
        } else {
            return;
        }
    }
    save_dates();
}

fn save_dates() {
    // Tests run against the real config folder; they'd overwrite the user's dates.
    if cfg!(test) {
        return;
    }
    let res = serde_json::to_vec(&*DATES.lock().unwrap())
        .map_err(Into::into)
        .and_then(|b| write_atomic(&dates_path(), &b, false));
    if let Err(e) = res {
        eprintln!("Torrie: saving dates: {e}");
    }
}

/// Lifetime upload of torrent `hash`, given librqbit's counter `now`.
pub fn uploaded(hash: &str, now: u64) -> u64 {
    lifetime(
        UPLOADED
            .lock()
            .unwrap()
            .get(hash)
            .copied()
            .unwrap_or_default(),
        now,
    )
}

/// A counter below the one last seen has restarted since, after reaching at least `last`.
fn lifetime((base, last): (u64, u64), now: u64) -> u64 {
    base + if now >= last { now } else { last + now }
}

/// Records counter `now`; whether anything changed.
fn bank(map: &mut BTreeMap<String, (u64, u64)>, hash: String, now: u64) -> bool {
    let e = map.entry(hash).or_default();
    let new = (lifetime(*e, now) - now, now);
    std::mem::replace(e, new) != new
}

fn load_uploaded() {
    *SEEDED.lock().unwrap() = std::fs::read(seeded_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    *DATES.lock().unwrap() = std::fs::read(dates_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let totals: BTreeMap<String, u64> = std::fs::read(uploaded_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    *UPLOADED.lock().unwrap() = totals.into_iter().map(|(h, n)| (h, (n, 0))).collect();
}

/// Saves the lifetime totals; [`watch`] calls it once a minute while they change, and quitting calls it too.
pub fn save_uploaded() {
    let totals: BTreeMap<String, u64> = UPLOADED
        .lock()
        .unwrap()
        .iter()
        .map(|(h, &(base, last))| (h.clone(), base + last))
        .collect();
    let res = serde_json::to_vec(&totals)
        .map_err(Into::into)
        .and_then(|b| write_atomic(&uploaded_path(), &b, false));
    if let Err(e) = res {
        eprintln!("Torrie: saving upload totals: {e}");
    }
    let res = serde_json::to_vec(&*SEEDED.lock().unwrap())
        .map_err(Into::into)
        .and_then(|b| write_atomic(&seeded_path(), &b, false));
    if let Err(e) = res {
        eprintln!("Torrie: saving seeding times: {e}");
    }
}

fn pending_path() -> PathBuf {
    config_dir().join("pending.json")
}

fn load_pending_from(path: &Path) -> Vec<SavedPending> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_pending_to(path: &Path, list: &[Pending]) {
    let saved: Vec<&SavedPending> = list.iter().filter_map(|p| p.saved.as_ref()).collect();
    let res = serde_json::to_vec(&saved)
        .map_err(Into::into)
        .and_then(|b| write_atomic(path, &b, false));
    if let Err(e) = res {
        eprintln!("Torrie: saving pending magnets: {e}");
    }
}

fn save_pending(list: &[Pending]) {
    if cfg!(test) {
        return;
    }
    save_pending_to(&pending_path(), list);
}

fn reloading_dir() -> PathBuf {
    config_dir().join("reloading")
}

fn save_reload(dir: &Path, record: &SavedReload, torrent: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    write_atomic(
        &dir.join(format!("{}.torrent", record.hash)),
        torrent,
        false,
    )?;
    let json = serde_json::to_vec(record)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_atomic(&dir.join(format!("{}.json", record.hash)), &json, false)
}

fn clear_reload(dir: &Path, hash: &str) {
    _ = std::fs::remove_file(dir.join(format!("{hash}.json")));
    _ = std::fs::remove_file(dir.join(format!("{hash}.torrent")));
}

/// Picks the folder a recovered reload should point at: if any source path still exists, the move didn't
/// finish (or was killed mid-copy across volumes, leaving the source intact), so keep `from_folder`.
fn recovery_folder(record: &SavedReload) -> &Path {
    if record.moves.iter().any(|(from, _)| from.exists()) {
        &record.from_folder
    } else {
        &record.to_folder
    }
}

/// Puts back any torrent whose verify or move was cut short by a quit or crash.
async fn recover_reloads(
    dir: &Path,
    session: &Arc<Session>,
    s: &Settings,
    errors: &Mutex<Vec<String>>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<SavedReload>(&bytes) else {
            _ = std::fs::remove_file(&path);
            continue;
        };
        if session.with_torrents(|it| {
            it.map(|(_, h)| h.info_hash().as_string() == record.hash)
                .any(|found| found)
        }) {
            clear_reload(dir, &record.hash);
            continue;
        }
        let torrent_path = dir.join(format!("{}.torrent", record.hash));
        let Ok(torrent) = std::fs::read(&torrent_path) else {
            clear_reload(dir, &record.hash);
            continue;
        };
        let folder = recovery_folder(&record).to_string_lossy().into_owned();
        let make_opts = |preferred_id| AddTorrentOptions {
            overwrite: true,
            output_folder: Some(folder.clone()),
            only_files: record.only_files.clone(),
            trackers: Some(record.trackers.clone()),
            peer_limit: Some(s.peer_limit_per_torrent),
            preferred_id,
            paused: record.paused,
            ..Default::default()
        };
        let mut res = session
            .add_torrent(
                AddTorrent::from_bytes(torrent.clone()),
                Some(make_opts(Some(record.id))),
            )
            .await;
        if let Ok(AddTorrentResponse::AlreadyManaged(_, ref h)) = res
            && h.info_hash().as_string() != record.hash
        {
            res = session
                .add_torrent(AddTorrent::from_bytes(torrent), Some(make_opts(None)))
                .await;
        }
        match res {
            Ok(AddTorrentResponse::Added(..)) => clear_reload(dir, &record.hash),
            Ok(AddTorrentResponse::AlreadyManaged(_, h))
                if h.info_hash().as_string() == record.hash =>
            {
                clear_reload(dir, &record.hash);
            }
            Ok(_) => report(
                errors,
                format!(
                    "Recovering “{}” after an interrupted move/verify failed",
                    record.name
                ),
            ),
            Err(e) => report(
                errors,
                format!(
                    "Recovering “{}” after an interrupted move/verify: {e:#}",
                    record.name
                ),
            ),
        }
    }
}

/// Whether the alternative speed schedule transitioned since `last` and should flip `alt_speed_enabled`.
/// Returns `Some(on)` when it should flip; `None` when nothing changed (so a manual toggle sticks).
fn alt_schedule_flip(last: Option<bool>, now: Option<bool>) -> Option<bool> {
    now.filter(|_| last != now)
}

/// Tracks unfinished torrents in `incomplete`; returns `true` when `id` just transitioned from unfinished to
/// finished. Torrents only ever seen `Initializing` (e.g. re-hashing on launch or added already complete) are
/// never added to `incomplete`, so they don't fire falsely.
fn check_completed(
    incomplete: &mut HashSet<usize>,
    id: usize,
    state: TorrentStatsState,
    finished: bool,
) -> bool {
    if matches!(state, TorrentStatsState::Initializing { .. }) {
        return false;
    }
    if !finished {
        incomplete.insert(id);
        false
    } else {
        incomplete.remove(&id)
    }
}

/// Session-wide housekeeping every 2 s, whether or not a window is open:
/// - `torrent-done` plugins when a download finishes. Only torrents seen downloading count, so torrents
///   restored already complete (or re-checked on launch) don't fire again.
/// - Lifetime upload totals (see [`UPLOADED`]), saved once a minute while they change.
/// - The ratio and seeding time limits (on lifetime upload and lifetime seeding time); stopping exactly once also runs the
///   `torrent-done-seeding` plugins. Resuming a stopped torrent by hand keeps it seeding, as does one already past
///   the limit at launch.
/// - The download queue: the next paused torrents start while fewer than `queue_size` downloads use a slot.
/// - Automatic retries of errored torrents (see [`Retry`]) that have a download slot, or need none to seed.
/// - The alternative speed schedule. It only flips the switch when the schedule
///   changes, so switching by hand in between sticks.
/// - Keep awake: `caffeinate` runs while anything downloads, and dies with Torrie even if Torrie crashes.
async fn watch(
    session: Arc<Session>,
    settings: Arc<Mutex<Settings>>,
    retries: Retries,
    stalls: Stalls,
    ops: Ops,
) {
    let mut downloading: HashSet<usize> = HashSet::new();
    // Stopped once, or past the limit when first seen (resumed by hand before a relaunch): left seeding.
    let mut ratio_stopped: HashSet<usize> = HashSet::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let (mut unsaved, mut saved) = (false, Instant::now());
    let mut scheduled: Option<bool> = settings.lock().unwrap().alt_speed_scheduled;
    let mut caffeinate: Option<tokio::process::Child> = None;
    let mut last_pass = Instant::now();
    let mut every = tokio::time::interval(Duration::from_secs(2));
    loop {
        every.tick().await;
        let pass_ms = std::mem::replace(&mut last_pass, Instant::now())
            .elapsed()
            .as_millis() as u64;
        let s = settings.lock().unwrap().clone();

        let now = s.alt_speed_time_enabled.then(|| {
            let tm = local_now();
            s.alt_scheduled((tm.tm_hour * 60 + tm.tm_min) as u16, tm.tm_wday as u32)
        });
        if scheduled != now {
            let flip = alt_schedule_flip(scheduled, now);
            if let Err(e) = update(&session, &settings, |s| {
                if let Some(on) = flip {
                    s.alt_speed_enabled = on;
                }
                s.alt_speed_scheduled = now;
            }) {
                eprintln!("Torrie: saving settings: {e:#}");
            }
            scheduled = now;
        }

        // Stats once per torrent per pass: each copies the torrent's per-file progress.
        let torrents: Vec<_> =
            session.with_torrents(|it| it.map(|(id, h)| (id, h.clone(), h.stats())).collect());
        // A kicked torrent was running a moment ago and is again a moment later.
        let kicked: HashSet<usize> = {
            let slots = ops.slots.lock().unwrap();
            slots
                .iter()
                .filter(|(_, slot)| slot.kicking())
                .map(|(id, _)| *id)
                .collect()
        };
        let limit = if s.queue_enabled {
            s.queue_size
        } else {
            usize::MAX
        };
        let stalled: HashSet<usize> = (stalls.lock().unwrap().iter())
            .filter(|(_, st)| st.2 > 0)
            .map(|(id, _)| *id)
            .collect();
        let mut free = limit.saturating_sub(busy(
            torrents.iter().map(|(id, _, st)| (*id, st)),
            &stalled,
            &kicked,
        ));
        // An errored torrent that needs a slot takes one from `free` as it starts.
        let states = torrents.iter().map(|(id, _, st)| {
            (
                *id,
                if kicked.contains(id) {
                    TorrentStatsState::Live
                } else {
                    st.state
                },
                !st.finished,
            )
        });
        let due = retry_due(
            &mut retries.lock().unwrap(),
            states,
            Instant::now(),
            &mut free,
        );
        for id in due {
            ops.submit(id, fsm::Cmd::Resume(fsm::Source::Retry));
        }
        let awake = s.keep_awake
            && torrents.iter().any(|(id, _, st)| {
                !st.finished && (kicked.contains(id) || matches!(st.state, TorrentStatsState::Live))
            });
        if awake && caffeinate.is_none() {
            // -i holds off idle sleep only; the display still sleeps. -w exits with Torrie.
            caffeinate = tokio::process::Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &std::process::id().to_string()])
                .kill_on_drop(true)
                .spawn()
                .inspect_err(|e| eprintln!("Torrie: keep awake: {e}"))
                .ok();
        } else if !awake {
            caffeinate = None;
        }

        // The download queue: the next in line start while fewer than `queue_size` downloads use a slot.
        let paused: HashMap<String, bool> = (torrents.iter())
            .map(|(id, h, st)| {
                // Mid refresh it reads as paused, but it's running.
                let p = matches!(st.state, TorrentStatsState::Paused) && !kicked.contains(id);
                (h.info_hash().as_string(), p)
            })
            .collect();
        let verifying_snapshot: Vec<(usize, String, bool)> = ops
            .verifying
            .lock()
            .unwrap()
            .iter()
            .map(|(&id, r)| (id, r.hash.clone(), r.incomplete))
            .collect();
        let verifying: HashSet<String> = verifying_snapshot
            .iter()
            .map(|(_, h, _)| h.clone())
            .collect();
        let verifying_ids: HashSet<usize> =
            verifying_snapshot.iter().map(|(id, _, _)| *id).collect();
        for &(id, _, incomplete) in &verifying_snapshot {
            if incomplete {
                downloading.insert(id);
            }
        }
        let next = {
            let mut q = QUEUE.lock().unwrap();
            let before = q.len();
            let next = dequeue(&mut q, free, |h| match paused.get(h) {
                Some(&p) => Some(p),
                None if verifying.contains(h) => None,
                None => Some(false),
            });
            if q.len() != before {
                save_queue(&q);
            }
            next
        };
        for (id, h, _) in torrents.iter() {
            if next.contains(&h.info_hash().as_string()) {
                ops.submit(*id, fsm::Cmd::Resume(fsm::Source::Queue));
            }
        }

        let ids: HashSet<usize> = torrents.iter().map(|(id, ..)| *id).collect();
        downloading.retain(|id| ids.contains(id) || verifying_ids.contains(id));
        ratio_stopped.retain(|id| ids.contains(id) || verifying_ids.contains(id));
        seen.retain(|id| ids.contains(id) || verifying_ids.contains(id));
        for (id, h, st) in torrents {
            let hash = h.info_hash().as_string();
            unsaved |= bank(
                &mut UPLOADED.lock().unwrap(),
                hash.clone(),
                st.uploaded_bytes,
            );
            let ratio = if st.total_bytes == 0 {
                0.0
            } else {
                uploaded(&hash, st.uploaded_bytes) as f64 / st.total_bytes as f64
            };
            let seeded_ms = SEEDED
                .lock()
                .unwrap()
                .get(&hash)
                .copied()
                .unwrap_or_default();
            let over = (s.ratio_limit_enabled && ratio >= s.ratio_limit)
                || (s.seed_time_limit_enabled
                    && seeded_ms >= u64::from(s.seed_time_limit) * 60_000);
            if seen.insert(id) && over {
                ratio_stopped.insert(id);
            }
            if check_completed(&mut downloading, id, st.state, st.finished) {
                date(hash.clone(), true);
                if s.notify_done {
                    let name = h.name().unwrap_or_else(|| h.info_hash().as_string());
                    crate::macos::notify(&h.info_hash().as_string(), "Download Complete", &name);
                }
                plugins::run(plugins::DONE, id, &h, &s);
            }
            if !matches!(st.state, TorrentStatsState::Live) || !st.finished {
                continue;
            }
            *SEEDED.lock().unwrap().entry(hash).or_default() += pass_ms;
            unsaved = true;
            if over
                && !ratio_stopped.contains(&id)
                && ops.submit(id, fsm::Cmd::Pause(fsm::Source::Ratio)) != fsm::Decision::Drop
            {
                ratio_stopped.insert(id);
            }
        }
        if unsaved && saved.elapsed() >= Duration::from_secs(60) {
            save_uploaded();
            (unsaved, saved) = (false, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_survives_restarts() {
        let mut m = BTreeMap::new();
        let total = |m: &BTreeMap<String, (u64, u64)>, now| lifetime(m["h"], now);
        assert!(bank(&mut m, "h".into(), 100));
        assert!(!bank(&mut m, "h".into(), 100), "unchanged");
        assert_eq!(total(&m, 150), 150);
        // Paused: librqbit's counter reads 0, then restarts from 0 on resume.
        assert_eq!(total(&m, 0), 100, "between a pause and the next pass");
        bank(&mut m, "h".into(), 0);
        bank(&mut m, "h".into(), 30);
        assert_eq!(total(&m, 30), 130);
        // Saved as base + last, loaded as (total, 0).
        m.insert("h".into(), (130, 0));
        assert_eq!(total(&m, 5), 135);
    }

    /// What lifetime upload totals cost, next to what a row already cost. 10,000 saved totals, a real torrent.
    /// `cargo test --release bench_upload_totals -- --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    async fn bench_upload_totals() {
        const N: u32 = 100_000;
        let dir = std::env::temp_dir().join(format!("torrie-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut torrent =
            b"d4:infod6:lengthi16384e4:name5:a.bin12:piece lengthi16384e6:pieces20:".to_vec();
        torrent.extend([7u8; 20]);
        torrent.extend(b"ee");
        let opts = SessionOptions {
            dht: None,
            listen: None,
            ..Default::default()
        };
        let session = Session::new_with_opts(dir.clone(), opts).await.unwrap();
        let add = AddTorrentOptions {
            paused: true,
            ..Default::default()
        };
        let (id, h) = match session
            .add_torrent(AddTorrent::from_bytes(torrent), Some(add))
            .await
            .unwrap()
        {
            AddTorrentResponse::Added(id, h) => (id, h),
            _ => panic!("not added"),
        };
        *UPLOADED.lock().unwrap() = (0..10_000u64)
            .map(|i| (format!("{i:040x}"), (i, 0)))
            .chain([(h.info_hash().as_string(), (5, 0))])
            .collect();
        let time = |label: &str, f: &mut dyn FnMut()| {
            let t = Instant::now();
            for _ in 0..N {
                f();
            }
            println!(
                "{label:<34} {:>7.0} ns",
                t.elapsed().as_nanos() as f64 / N as f64
            );
        };
        time("h.stats() (already in every row)", &mut || {
            std::hint::black_box(h.stats());
        });
        time("Row::new, with lifetime upload", &mut || {
            std::hint::black_box(Row::new(id, &h));
        });
        time("added to Row::new: uploaded()", &mut || {
            std::hint::black_box(uploaded(&h.info_hash().as_string(), 0));
        });
        time("added to watch, per torrent", &mut || {
            let hash = h.info_hash().as_string();
            bank(&mut UPLOADED.lock().unwrap(), hash.clone(), 0);
            std::hint::black_box(uploaded(&hash, 0));
        });
        let file = dir.join("uploaded.json");
        let t = Instant::now();
        for _ in 0..100 {
            let totals: BTreeMap<String, u64> = UPLOADED
                .lock()
                .unwrap()
                .iter()
                .map(|(h, &(base, last))| (h.clone(), base + last))
                .collect();
            std::fs::write(&file, serde_json::to_vec(&totals).unwrap()).unwrap();
        }
        println!(
            "save, 10,001 totals ({} KB)        {:>7.0} µs",
            std::fs::metadata(&file).unwrap().len() / 1000,
            t.elapsed().as_micros() as f64 / 100.0
        );
        let t = Instant::now();
        let totals: BTreeMap<String, u64> =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        std::hint::black_box(
            totals
                .into_iter()
                .map(|(h, n)| (h, (n, 0)))
                .collect::<BTreeMap<_, _>>(),
        );
        println!(
            "load, 10,001 totals                {:>7.0} µs",
            t.elapsed().as_micros()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The cached blocklist lives under "Application Support": its file URL must survive the space.
    #[tokio::test(flavor = "multi_thread")]
    async fn blocklist_loads_from_a_path_with_spaces() {
        let dir = std::env::temp_dir().join(format!("torrie bl {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let list = dir.join("blocklist");
        std::fs::write(&list, "Some ISP:1.2.3.0-1.2.3.255\nOther:5.6.7.8-5.6.7.8\n").unwrap();
        let opts = SessionOptions {
            dht: None,
            listen: None,
            blocklist_url: Some(url::Url::from_file_path(&list).unwrap().into()),
            ..Default::default()
        };
        let session = Session::new_with_opts(dir.clone(), opts).await.unwrap();
        assert_eq!(session.blocklist.len(), 2);
        session.stop().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A seeded single-file torrent moves to another folder and keeps its id and data.
    #[test]
    fn relocate_moves_data() {
        let root = std::env::temp_dir().join(format!("torrie-move-{}", std::process::id()));
        let (from, to) = (root.join("from"), root.join("to dir"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let file = from.join("a.bin");
        std::fs::write(&file, vec![7u8; 100_000]).unwrap();
        let e = Engine::offline(from.clone());
        let id = e.rt.block_on(async {
            let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
            let t = librqbit::create_torrent(&file, Default::default(), &spawner)
                .await
                .unwrap();
            let opts = AddTorrentOptions {
                overwrite: true,
                output_folder: Some(from.to_string_lossy().into_owned()),
                ..Default::default()
            };
            match e
                .session
                .add_torrent(AddTorrent::from_bytes(t.as_bytes().unwrap()), Some(opts))
                .await
                .unwrap()
            {
                AddTorrentResponse::Added(id, _) => id,
                _ => panic!("not added"),
            }
        });
        let wait = |done: &dyn Fn() -> bool| {
            for _ in 0..100 {
                if done() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("timed out");
        };
        let ready = || {
            e.session
                .get(TorrentIdOrHash::Id(id))
                .is_some_and(|h| matches!(h.stats().state, TorrentStatsState::Live))
        };
        wait(&ready);
        e.relocate(id, to.clone(), true);
        wait(&|| {
            e.ops.slots.lock().unwrap().is_empty()
                && e.verifying.lock().unwrap().is_empty()
                && ready()
        });
        assert!(e.errors.lock().unwrap().is_empty(), "{:?}", e.errors);
        assert!(!file.exists() && to.join("a.bin").exists());
        let h = e.session.get(TorrentIdOrHash::Id(id)).unwrap();
        assert_eq!(h.output_folder(), to);
        assert!(h.stats().finished);
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn wait_for(done: impl Fn() -> bool) {
        for _ in 0..100 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("timed out");
    }

    /// Remove lands after a verify's re-add and doesn't get lost in its gap.
    #[test]
    fn remove_during_verify_waits_then_removes() {
        let root = std::env::temp_dir().join(format!("torrie-remove-{}", std::process::id()));
        let from = root.join("from");
        std::fs::create_dir_all(&from).unwrap();
        let file = from.join("a.bin");
        std::fs::write(&file, vec![7u8; 100_000]).unwrap();
        let e = Engine::offline(from.clone());
        let id = e.rt.block_on(async {
            let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
            let t = librqbit::create_torrent(&file, Default::default(), &spawner)
                .await
                .unwrap();
            let opts = AddTorrentOptions {
                overwrite: true,
                output_folder: Some(from.to_string_lossy().into_owned()),
                ..Default::default()
            };
            match e
                .session
                .add_torrent(AddTorrent::from_bytes(t.as_bytes().unwrap()), Some(opts))
                .await
                .unwrap()
            {
                AddTorrentResponse::Added(id, _) => id,
                _ => panic!("not added"),
            }
        });
        let ready = || {
            e.session
                .get(TorrentIdOrHash::Id(id))
                .is_some_and(|h| matches!(h.stats().state, TorrentStatsState::Live))
        };
        wait_for(ready);
        e.verify(id);
        e.remove(id, false);
        wait_for(|| {
            e.ops.slots.lock().unwrap().is_empty() && e.verifying.lock().unwrap().is_empty()
        });
        assert!(e.session.get(TorrentIdOrHash::Id(id)).is_none());
        assert!(e.errors.lock().unwrap().is_empty(), "{:?}", e.errors);
        assert!(file.exists(), "removed without its files");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A pause during a verify runs after its re-add, so the torrent ends up stopped.
    #[test]
    fn pause_during_verify_sticks() {
        let root = std::env::temp_dir().join(format!("torrie-pause-{}", std::process::id()));
        let from = root.join("from");
        std::fs::create_dir_all(&from).unwrap();
        let file = from.join("a.bin");
        std::fs::write(&file, vec![7u8; 100_000]).unwrap();
        let e = Engine::offline(from.clone());
        let id = e.rt.block_on(async {
            let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
            let t = librqbit::create_torrent(&file, Default::default(), &spawner)
                .await
                .unwrap();
            let opts = AddTorrentOptions {
                overwrite: true,
                output_folder: Some(from.to_string_lossy().into_owned()),
                ..Default::default()
            };
            match e
                .session
                .add_torrent(AddTorrent::from_bytes(t.as_bytes().unwrap()), Some(opts))
                .await
                .unwrap()
            {
                AddTorrentResponse::Added(id, _) => id,
                _ => panic!("not added"),
            }
        });
        let ready = || {
            e.session
                .get(TorrentIdOrHash::Id(id))
                .is_some_and(|h| matches!(h.stats().state, TorrentStatsState::Live))
        };
        wait_for(ready);
        e.verify(id);
        e.set_paused(id, true);
        wait_for(|| {
            e.ops.slots.lock().unwrap().is_empty()
                && e.verifying.lock().unwrap().is_empty()
                && e.session.get(TorrentIdOrHash::Id(id)).is_some()
        });
        let h = e.session.get(TorrentIdOrHash::Id(id)).unwrap();
        assert!(h.is_paused());
        assert!(e.errors.lock().unwrap().is_empty(), "{:?}", e.errors);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// What Create Torrent does when it seeds: a torrent made from a folder, added with the folder's parent,
    /// finds its data in place and is complete.
    #[test]
    fn created_torrent_seeds_in_place() {
        let root = std::env::temp_dir().join(format!("torrie-create-{}", std::process::id()));
        let src = root.join("data").join("My Show");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.bin"), vec![1u8; 300_000]).unwrap();
        std::fs::write(src.join("sub/b.bin"), vec![2u8; 5_000]).unwrap();
        let e = Engine::offline(root.join("session"));
        let bytes = e.rt.block_on(async {
            let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
            let t = librqbit::create_torrent(&src, Default::default(), &spawner)
                .await
                .unwrap();
            t.as_bytes().unwrap()
        });
        e.add(
            AddTorrent::from_bytes(bytes),
            "My Show".into(),
            Some(root.join("data")),
            false,
            false,
        );
        let done = || {
            e.session.with_torrents(|it| {
                it.filter(|(_, h)| h.stats().finished && h.output_folder() == src)
                    .count()
                    > 0
            })
        };
        for _ in 0..100 {
            if done() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(done(), "{:?}", e.errors);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn queue_lines_up() {
        let mut q: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let set = |hs: &[&str]| hs.iter().map(|h| h.to_string()).collect::<HashSet<_>>();
        shift(&mut q, &set(&["c"]), "top");
        assert_eq!(q, ["c", "a", "b", "d"]);
        shift(&mut q, &set(&["c", "b"]), "bottom");
        assert_eq!(q, ["a", "d", "c", "b"]);
        shift(&mut q, &set(&["c"]), "up");
        assert_eq!(q, ["a", "c", "d", "b"]);
        shift(&mut q, &set(&["a"]), "down");
        assert_eq!(q, ["c", "a", "d", "b"]);
        // c started by hand, a mid-verify, d and b paused: one slot starts d, b keeps waiting.
        let state = |h: &str| match h {
            "c" => Some(false),
            "a" => None,
            _ => Some(true),
        };
        assert_eq!(dequeue(&mut q, 1, state), ["d"]);
        assert_eq!(q, ["a", "b"]);
        assert!(dequeue(&mut q, 0, state).is_empty());
    }

    #[test]
    fn moves_a_folder_or_a_file() {
        let p = PathBuf::from;
        let (moves, folder) = move_plan(
            &p("/dl/Show"),
            "Show",
            &[p("a.mkv"), p("sub/b.srt")],
            &p("/new"),
        );
        assert_eq!(moves, vec![(p("/dl/Show"), p("/new/Show"))]);
        assert_eq!(folder, p("/new/Show"));
        let (moves, folder) = move_plan(&p("/dl"), "x.iso", &[p("x.iso")], &p("/new"));
        assert_eq!(moves, vec![(p("/dl/x.iso"), p("/new/x.iso"))]);
        assert_eq!(folder, p("/new"));
    }

    #[test]
    fn average_spans_lulls() {
        let (mut s, t0) = (VecDeque::new(), Instant::now());
        let at = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(average(&mut s, at(0), 0, 0), None);
        assert_eq!(average(&mut s, at(500), 500, 0), None);
        // 2 MB in the first second, then a 2 s lull: still 1 MB/s, not 0.
        assert_eq!(average(&mut s, at(1000), 2_000_000, 0), Some((2e6, 0.0)));
        assert_eq!(average(&mut s, at(2000), 2_000_000, 0), Some((1e6, 0.0)));
        // A restart resets the counters.
        assert_eq!(average(&mut s, at(2500), 10, 0), None);
        // Samples older than the window drop out.
        assert_eq!(average(&mut s, at(9000), 20, 0), None);
    }

    #[test]
    fn alt_schedule() {
        let mut s = Settings {
            alt_speed_begin: 9 * 60,
            alt_speed_end: 17 * 60,
            alt_speed_days: 0b011_1110,
            ..Default::default()
        };
        assert!(s.alt_scheduled(9 * 60, 1)); // Monday 9:00
        assert!(!s.alt_scheduled(17 * 60, 1)); // ends at 17:00
        assert!(!s.alt_scheduled(12 * 60, 0)); // not on Sunday
        (s.alt_speed_begin, s.alt_speed_end) = (22 * 60, 6 * 60); // overnight
        assert!(
            s.alt_scheduled(23 * 60, 2) && s.alt_scheduled(60, 2) && !s.alt_scheduled(12 * 60, 2)
        );
        s.alt_speed_end = s.alt_speed_begin;
        assert!(s.alt_scheduled(0, 3));
    }

    #[test]
    fn backoff_doubles_up_to_its_cap() {
        let m = |n: u64| Duration::from_secs(60 * n);
        let waits: Vec<_> = (0..7).map(|n| backoff(m(1), n, m(16))).collect();
        assert_eq!(waits, [m(1), m(2), m(4), m(8), m(16), m(16), m(16)]);
        assert_eq!(
            backoff(m(3), 1000, STALL_CAP),
            STALL_CAP,
            "huge counts don't overflow"
        );
    }

    #[test]
    fn errored_torrents_retry_with_backoff_then_stop() {
        use TorrentStatsState::*;
        let mut r = HashMap::new();
        let t0 = Instant::now();
        let min = |m: u64| t0 + Duration::from_secs(60 * m);
        let tick = |r: &mut HashMap<usize, Retry>, s: TorrentStatsState, at: Instant| {
            let mut free = usize::MAX;
            retry_due(r, [(1, s, true)].into_iter(), at, &mut free)
        };
        assert!(
            tick(&mut r, Error, t0).is_empty(),
            "first try waits a minute"
        );
        assert_eq!(tick(&mut r, Error, min(1)), vec![1]);
        assert!(tick(&mut r, Error, min(2)).is_empty(), "then two minutes");
        assert_eq!(tick(&mut r, Error, min(3)), vec![1]);
        // Briefly running doesn't reset the count…
        tick(&mut r, Live, min(4));
        assert_eq!(r[&1].tries, 2);
        // …and after the sixth try it gives up (1+2+4+8+16 minutes after the first).
        let mut at = min(3);
        for _ in 0..4 {
            at += backoff(RETRY_FIRST, r[&1].tries, Duration::MAX);
            assert_eq!(tick(&mut r, Error, at), vec![1]);
        }
        assert_eq!((r[&1].tries, r[&1].next), (RETRY_MAX, None));
        assert!(tick(&mut r, Error, at + Duration::from_secs(86_400)).is_empty());
        // Running healthily for ten minutes clears it; so does pausing or removal.
        tick(&mut r, Live, at);
        tick(&mut r, Live, at + RETRY_HEALTHY);
        assert!(r.is_empty());
        tick(&mut r, Error, at);
        tick(&mut r, Paused, at);
        assert!(r.is_empty());
        tick(&mut r, Error, at);
        let mut free = usize::MAX;
        retry_due(&mut r, std::iter::empty(), at, &mut free);
        assert!(r.is_empty());
    }

    #[test]
    fn retries_wait_for_a_queue_slot() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(86_400);
        let retry = || Retry {
            tries: 1,
            next: Some(t0),
            ..Default::default()
        };
        // With no slot, an unfinished download waits and its try isn't spent.
        let mut r = HashMap::from([(1, retry())]);
        let mut free = 0;
        let due = retry_due(
            &mut r,
            [(1, TorrentStatsState::Error, true)].into_iter(),
            later,
            &mut free,
        );
        assert!(due.is_empty());
        assert_eq!((r[&1].tries, r[&1].next), (1, Some(t0)));
        // A finished one seeds without a download slot.
        let due = retry_due(
            &mut r,
            [(1, TorrentStatsState::Error, false)].into_iter(),
            later,
            &mut free,
        );
        assert_eq!(due, vec![1]);
        assert_eq!(free, 0, "seeding takes no slot");
        // One slot starts exactly one of two.
        let mut r = HashMap::from([(1, retry()), (2, retry())]);
        let mut free = 1;
        let due = retry_due(
            &mut r,
            [
                (1, TorrentStatsState::Error, true),
                (2, TorrentStatsState::Error, true),
            ]
            .into_iter(),
            later,
            &mut free,
        );
        assert_eq!(due, vec![1]);
        assert_eq!(free, 0);
    }

    #[test]
    fn errored_torrents_stopped_by_hand_stay_stopped() {
        // What `set_paused(id, true)` leaves for an errored torrent.
        let mut r = HashMap::from([(1, Retry::default())]);
        let day = Instant::now() + Duration::from_secs(86_400);
        let mut free = usize::MAX;
        assert!(
            retry_due(
                &mut r,
                [(1, TorrentStatsState::Error, true)].into_iter(),
                day,
                &mut free
            )
            .is_empty()
        );
    }

    #[test]
    fn alt_limits_replace_normal_ones() {
        let mut s = Settings {
            speed_limit_down_enabled: true,
            speed_limit_down_kbps: 500,
            ..Default::default()
        };
        assert_eq!(s.limits().download_bps.map(|b| b.get()), Some(500_000));
        assert_eq!(s.limits().upload_bps, None);
        s.alt_speed_enabled = true;
        assert_eq!(s.limits().download_bps.map(|b| b.get()), Some(50_000));
        assert_eq!(s.limits().upload_bps.map(|b| b.get()), Some(50_000));
    }

    #[test]
    fn atomic_write_replaces_and_hides() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("torrie-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let part = dir.join("settings.json.part");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        write_atomic(&path, b"first", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert_eq!(mode(&path), 0o600);
        assert!(!part.exists(), "no temp file left behind");

        // A crashed earlier write leaves its temp behind; the next one clears it.
        std::fs::write(&part, b"half").unwrap();
        write_atomic(&path, b"second", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(mode(&path), 0o600);
        assert!(!part.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sanitize_resets_relative_folders() {
        let mut s = Settings {
            download_dir: "rel".into(),
            watch_dir: "x/y".into(),
            ..Default::default()
        };
        s.sanitize();
        let downloads = home().join("Downloads");
        assert_eq!(s.download_dir, downloads);
        assert_eq!(s.watch_dir, downloads);

        let mut s = Settings {
            download_dir: "/tmp/torrie-downloads".into(),
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.download_dir, Path::new("/tmp/torrie-downloads"));
    }

    /// Ids held by torrents out for a re-check aren't handed to a torrent added meanwhile: librqbit
    /// would report a collision as "already managed" and the re-add would be lost.
    #[test]
    fn reserved_ids_are_skipped() {
        let root = std::env::temp_dir().join(format!("torrie-reserved-{}", std::process::id()));
        let (src, folder) = (root.join("src"), root.join("dl"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let file = src.join("a.bin");
        std::fs::write(&file, vec![7u8; 20_000]).unwrap();
        let e = Engine::offline(folder.clone());
        let meta = e.rt.block_on(async {
            let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
            let t = librqbit::create_torrent(&file, Default::default(), &spawner)
                .await
                .unwrap();
            let opts = AddTorrentOptions {
                list_only: true,
                ..Default::default()
            };
            match e
                .session
                .add_torrent(AddTorrent::from_bytes(t.as_bytes().unwrap()), Some(opts))
                .await
                .unwrap()
            {
                AddTorrentResponse::ListOnly(meta) => meta,
                _ => panic!("not listed"),
            }
        });
        let reserved: Mutex<HashMap<usize, Reloading>> = Mutex::new(
            (0..=4)
                .map(|id| {
                    (
                        id,
                        Reloading {
                            name: String::new(),
                            hash: String::new(),
                            incomplete: false,
                        },
                    )
                })
                .collect(),
        );
        let s = Settings::default();
        let started =
            e.rt.block_on(start(
                &e.session, &e.next_id, &s, meta, folder, None, true, &reserved,
            ))
            .unwrap();
        assert!(
            matches!(&started, Started::Added(id) if *id >= 5),
            "{started:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A verify's remove/re-add gap has no torrent in the session; its row must still be there, or the window
    /// drops the selection when the id disappears for one refresh.
    #[test]
    fn rows_lists_verify_gaps_and_pending_adds() {
        let dir = std::env::temp_dir().join(format!("torrie-rows-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let e = Engine::offline(dir.clone());
        e.verifying.lock().unwrap().insert(
            42,
            Reloading {
                name: "Some Show".into(),
                hash: "abc".into(),
                incomplete: false,
            },
        );
        let rows = e.rows();
        let row = rows.iter().find(|r| r.id == 42).expect("verify gap row");
        assert_eq!(row.state, State::Checking);
        assert_eq!(row.name, "Some Show");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pending_magnets_survive_restarts() {
        let dir = std::env::temp_dir().join(format!("torrie-pending-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pending.json");
        let rt = Runtime::new().unwrap();
        let make = |id, saved| Pending {
            id,
            name: format!("item-{id}"),
            hash: String::new(),
            dir: dir.clone(),
            task: rt.spawn(async {}).abort_handle(),
            tries: 0,
            next: Instant::now(),
            retry_now: Arc::new(Notify::new()),
            starting: false,
            saved,
        };
        let magnet = SavedPending {
            url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            name: "Ubuntu".into(),
            dir: PathBuf::from("/tmp/dl"),
            paused: true,
            review: false,
        };
        // Only URL adds are persisted; .torrent byte adds (saved: None) are skipped.
        let list = vec![make(1, Some(magnet.clone())), make(2, None)];
        save_pending_to(&path, &list);
        assert_eq!(load_pending_from(&path), vec![magnet]);
        save_pending_to(&path, &[]);
        assert!(load_pending_from(&path).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn interrupted_reload_recovers_torrent() {
        let root = std::env::temp_dir().join(format!("torrie-recover-{}", std::process::id()));
        let (from, to, journal) = (root.join("from"), root.join("to"), root.join("reloading"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let file = from.join("a.bin");
        std::fs::write(&file, vec![7u8; 64_000]).unwrap();
        let e = Engine::offline(from.clone());
        let (bytes, hash) = e.rt.block_on(async {
            let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
            let t = librqbit::create_torrent(&file, Default::default(), &spawner)
                .await
                .unwrap();
            (t.as_bytes().unwrap(), t.info_hash().as_string())
        });
        // Case 1: quit mid-move while source still exists -> recovers at `from_folder`.
        let record = SavedReload {
            id: 7,
            name: "a.bin".into(),
            hash: hash.clone(),
            from_folder: from.clone(),
            to_folder: to.clone(),
            moves: vec![(file.clone(), to.join("a.bin"))],
            only_files: None,
            trackers: vec![],
            paused: true,
        };
        save_reload(&journal, &record, &bytes).unwrap();
        let s = Settings::default();
        let errors = Mutex::new(Vec::new());
        e.rt.block_on(recover_reloads(&journal, &e.session, &s, &errors));
        assert!(errors.lock().unwrap().is_empty(), "{:?}", errors);
        let h = e.session.get(TorrentIdOrHash::Id(7)).expect("recovered");
        assert_eq!(h.output_folder(), from);
        assert!(h.is_paused());
        assert!(!journal.join(format!("{hash}.json")).exists());
        assert!(!journal.join(format!("{hash}.torrent")).exists());

        // Case 2: move completed before quit (source gone, dest present) -> recovers at `to_folder`.
        e.rt.block_on(e.session.delete(TorrentIdOrHash::Id(7), false))
            .unwrap();
        std::fs::rename(&file, to.join("a.bin")).unwrap();
        save_reload(&journal, &record, &bytes).unwrap();
        e.rt.block_on(recover_reloads(&journal, &e.session, &s, &errors));
        assert!(errors.lock().unwrap().is_empty(), "{:?}", errors);
        let h = e.session.get(TorrentIdOrHash::Id(7)).expect("recovered");
        assert_eq!(h.output_folder(), to);
        assert!(!journal.join(format!("{hash}.json")).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn alt_schedule_manual_toggle_survives_restart() {
        // Already inside the window before restart: manual override stays untouched.
        assert_eq!(alt_schedule_flip(Some(true), Some(true)), None);
        assert_eq!(alt_schedule_flip(Some(false), Some(false)), None);
        // Window opened or closed while Torrie was closed: flips.
        assert_eq!(alt_schedule_flip(Some(false), Some(true)), Some(true));
        assert_eq!(alt_schedule_flip(Some(true), Some(false)), Some(false));
        // Schedule switched off: leaves alt_speed_enabled alone.
        assert_eq!(alt_schedule_flip(Some(true), None), None);
        // Schedule switched on: applies immediately.
        assert_eq!(alt_schedule_flip(None, Some(true)), Some(true));
        // Older settings.json without alt_speed_scheduled deserializes to None.
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.alt_speed_scheduled, None);
    }

    #[test]
    fn recheck_finding_complete_fires_done() {
        use TorrentStatsState::*;
        let mut inc = HashSet::new();
        // Restored already complete (direct or re-hashing on launch): never fires.
        assert!(!check_completed(&mut inc, 1, Live, true));
        assert!(!check_completed(
            &mut inc,
            2,
            Initializing { paused: false },
            false
        ));
        assert!(!check_completed(&mut inc, 2, Live, true));
        // Normal download finishes once.
        assert!(!check_completed(&mut inc, 3, Live, false));
        assert!(check_completed(&mut inc, 3, Live, true));
        assert!(!check_completed(&mut inc, 3, Live, true));
        // Re-check of a live incomplete download finds it complete: fires.
        assert!(!check_completed(&mut inc, 4, Live, false));
        assert!(!check_completed(
            &mut inc,
            4,
            Initializing { paused: false },
            false
        ));
        assert!(check_completed(&mut inc, 4, Live, true));
        // Re-check of a paused incomplete download finds it complete: fires even while paused.
        assert!(!check_completed(&mut inc, 5, Paused, false));
        assert!(!check_completed(
            &mut inc,
            5,
            Initializing { paused: true },
            false
        ));
        assert!(check_completed(&mut inc, 5, Paused, true));
        // Re-check of an already-complete torrent does not fire again.
        assert!(!check_completed(&mut inc, 6, Live, true));
        assert!(!check_completed(
            &mut inc,
            6,
            Initializing { paused: false },
            false
        ));
        assert!(!check_completed(&mut inc, 6, Live, true));
    }
}
