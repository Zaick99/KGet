//! Native torrent client using librqbit
//!
//! This module provides a built-in BitTorrent client for downloading
//! magnet links without requiring an external torrent application.

use std::collections::BTreeSet;
use std::error::Error;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, DhtSessionConfig,
    ListOnlyResponse, ListenerOptions, PeerConnectionOptions, Session, SessionOptions,
};

use crate::config::{ProxyConfig, TorrentConfig};
use crate::events::TorrentStats;
use crate::optimization::Optimizer;
use crate::progress::create_progress_bar;
use crate::torrent::selection::{self, FileSelection, SeedLimits, SeedStop};
use crate::torrent::{FileProgressCb, FilesCb, StatsCb, TorrentCallbacks, TorrentOptions};
use crate::utils::print;

// ============================================================================
// Types and Constants
// ============================================================================

type BoxError = Box<dyn Error + Send + Sync>;
type FileInfoList = Vec<(String, u64)>;

const METADATA_TIMEOUT_SECS: u64 = 120;
const PROGRESS_UPDATE_INTERVAL_MS: u64 = 1000;
const PROGRESS_EMIT_THRESHOLD: f32 = 5.0;
/// Status while librqbit checks what is already on disk.
const CHECKING_STATUS: &str = "Checking files...";

/// Ports tried, in order, when the user did not pick one. Every torrent may run
/// in its own process (the macOS app starts one per download), so the first
/// port is often taken by another download.
const DEFAULT_PORTS: std::ops::RangeInclusive<u16> = 6881..=6889;

/// How long to wait for a peer to accept a connection. Most peers trackers and
/// the DHT return are unreachable and never answer; librqbit's default of 10 s
/// lets them hold every connection slot while reachable peers wait in line.
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

/// How long a connected peer may stay silent. Peers make us wait for a free
/// upload slot ("choke") and send nothing meanwhile, often for 30 s or more;
/// the protocol only asks for a keep-alive every 2 minutes. librqbit's default
/// of 10 s drops them while we wait, then retries after 10 s, 1 min, 6 min and
/// up to an hour, so a download soon runs out of good peers and stalls.
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(150);

/// How long a peer may stay silent while we ask for the file list of a magnet
/// link. No one is choked there, so a peer that says nothing is of no use, and
/// librqbit asks only 128 at a time: with `PEER_SILENCE_TIMEOUT`, a few mute
/// peers would keep the good ones waiting for minutes.
const METADATA_SILENCE_TIMEOUT: Duration = Duration::from_secs(8);

/// The search for the file list starts again after each of these. librqbit
/// tries every peer only once per search, so one that was busy or out of reach
/// the first time would otherwise never be asked again, and it has no time
/// limit of its own: the download would stay at 0% for good.
const METADATA_ROUNDS: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(90),
    Duration::from_secs(120),
];

/// Peers connected or being connected to at once, per torrent.
const PEER_LIMIT: usize = 400;
/// librqbit's own default, kept when the system allows few open files.
const PEER_LIMIT_FEW_FILES: usize = 128;
/// Open files wanted for `PEER_LIMIT` peers plus the files of the torrent.
const WANTED_OPEN_FILES: u64 = 4096;

fn peer_connection_options() -> PeerConnectionOptions {
    PeerConnectionOptions {
        connect_timeout: Some(PEER_CONNECT_TIMEOUT),
        read_write_timeout: Some(PEER_SILENCE_TIMEOUT),
        ..Default::default()
    }
}

fn metadata_peer_options() -> PeerConnectionOptions {
    PeerConnectionOptions {
        connect_timeout: Some(PEER_CONNECT_TIMEOUT),
        read_write_timeout: Some(METADATA_SILENCE_TIMEOUT),
        ..Default::default()
    }
}

/// Ports to try for incoming peers; 0 lets the system choose.
fn candidate_ports(configured: Option<u16>) -> Vec<u16> {
    match configured {
        Some(port) => vec![port],
        None => DEFAULT_PORTS.chain([0]).collect(),
    }
}

/// Whether both TCP (peers) and UDP (DHT) can use `port` right now.
fn port_is_free(port: u16) -> bool {
    let addr = (std::net::Ipv4Addr::UNSPECIFIED, port);
    std::net::TcpListener::bind(addr).is_ok() && std::net::UdpSocket::bind(addr).is_ok()
}

/// Raise the soft limit of open files towards `WANTED_OPEN_FILES` and return
/// the limit now in force (`None` = unknown). Apps started by launchd on macOS
/// get only 256, which `PEER_LIMIT` connections would exhaust.
#[cfg(unix)]
fn raise_open_files_limit() -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit that outlives both calls.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return None;
        }
        let wanted = limit.rlim_max.min(WANTED_OPEN_FILES as libc::rlim_t);
        if limit.rlim_cur < wanted {
            let raised = libc::rlimit {
                rlim_cur: wanted,
                rlim_max: limit.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                limit = raised;
            }
        }
    }
    #[allow(clippy::unnecessary_cast)] // rlim_t is not u64 on every Unix
    Some(limit.rlim_cur as u64)
}

/// Sockets do not count against a small per-process limit here.
#[cfg(not(unix))]
fn raise_open_files_limit() -> Option<u64> {
    Some(WANTED_OPEN_FILES)
}

/// Peers to allow with `open_files` files available to the process.
fn peer_limit(open_files: Option<u64>) -> usize {
    match open_files {
        Some(n) if n >= 2 * PEER_LIMIT as u64 => PEER_LIMIT,
        _ => PEER_LIMIT_FEW_FILES,
    }
}

/// librqbit 9 combines DHT enablement and persistence under one option. KGet
/// keeps its sessions ephemeral, while still honouring the user's DHT and port
/// settings for peer discovery.
fn dht_options(enabled: bool, port: Option<u16>) -> Option<DhtSessionConfig> {
    enabled.then(|| DhtSessionConfig {
        port,
        persistence: None,
        ..Default::default()
    })
}

/// Download progress statistics
struct DownloadStats {
    downloaded: u64,
    total: u64,
    speed: f64,
    eta: String,
    progress_pct: f32,
}

impl DownloadStats {
    fn format_sizes(&self) -> (String, String) {
        (
            humansize::format_size(self.downloaded, humansize::BINARY),
            humansize::format_size(self.total, humansize::BINARY),
        )
    }

    fn format_speed(&self) -> String {
        humansize::format_size(self.speed as u64, humansize::BINARY)
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

fn format_eta(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

/// Have the chosen files (every file when `selected` is `None`) been
/// downloaded?
///
/// Only once the torrent is past `Initializing` (KGE-119). While librqbit
/// checks what is already on disk, `file_progress` is empty,
/// `progress_bytes` is the bytes checked so far and `total_bytes` is every
/// file: when the check ends the two are equal although nothing was
/// downloaded, and an earlier version stopped there with the chosen files
/// still empty.
fn download_finished(
    stats: &librqbit::TorrentStats,
    file_infos: &FileInfoList,
    selected: Option<&BTreeSet<usize>>,
) -> bool {
    use librqbit::TorrentStatsState as State;
    if !matches!(stats.state, State::Live | State::Paused) {
        return false;
    }
    if file_infos.is_empty() || stats.file_progress.is_empty() {
        // No per-file progress: trust only librqbit's own verdict.
        return stats.finished;
    }
    let (downloaded, total) =
        calculate_progress(file_infos, &stats.file_progress, selected, (0, 0));
    (total > 0 && downloaded >= total) || (stats.finished && selected.is_some())
}

/// Is librqbit still checking what is already on disk?
fn is_checking(stats: &librqbit::TorrentStats) -> bool {
    matches!(
        stats.state,
        librqbit::TorrentStatsState::Initializing { .. }
    )
}

/// Bytes downloaded and total size of the selected files (every file when
/// `selected` is `None`).
fn calculate_progress(
    file_infos: &FileInfoList,
    file_progress: &[u64],
    selected: Option<&BTreeSet<usize>>,
    fallback: (u64, u64),
) -> (u64, u64) {
    if file_infos.is_empty() || file_progress.is_empty() {
        return fallback;
    }
    let wanted = |i: &usize| selected.is_none_or(|s| s.contains(i));
    let downloaded: u64 = file_progress
        .iter()
        .enumerate()
        .filter(|(i, _)| wanted(i))
        .map(|(_, b)| *b)
        .sum();
    let total: u64 = file_infos
        .iter()
        .enumerate()
        .filter(|(i, _)| wanted(i))
        .map(|(_, (_, size))| *size)
        .sum();
    (downloaded, total)
}

/// MiB/s (librqbit's speed unit) to bytes per second.
fn mibps_to_bps(mbps: f64) -> u64 {
    (mbps.max(0.0) * 1024.0 * 1024.0) as u64
}

/// `torrent_stats` payload from librqbit's statistics. librqbit 8 does not
/// tell seeders from leechers nor expose tracker states, so those stay empty.
fn swarm_stats(
    stats: &librqbit::TorrentStats,
    downloaded: u64,
    size: u64,
    files: (Option<usize>, usize),
) -> TorrentStats {
    let (peers, connecting, known, down, up) = match &stats.live {
        Some(live) => {
            let p = &live.snapshot.peer_stats;
            (
                p.live as u64,
                Some(p.connecting as u64),
                Some(p.seen as u64),
                mibps_to_bps(live.download_speed.mbps),
                mibps_to_bps(live.upload_speed.mbps),
            )
        }
        None => (0, None, None, 0, 0),
    };
    TorrentStats {
        peers,
        peers_connecting: connecting,
        peers_known: known,
        download_bps: down,
        upload_bps: up,
        downloaded,
        uploaded: stats.uploaded_bytes,
        size,
        ratio: selection::ratio(stats.uploaded_bytes, size),
        files_selected: Some(files.0.unwrap_or(files.1)),
        files_total: Some(files.1),
        ..Default::default()
    }
}

/// Run `fut`, giving up with [`crate::KgetError::Cancelled`] as soon as
/// `cancel` is set (checked every 200 ms).
async fn cancellable<T>(
    cancel: &AtomicBool,
    fut: impl Future<Output = Result<T, BoxError>>,
) -> Result<T, BoxError> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return r,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Box::new(crate::KgetError::Cancelled));
                }
            }
        }
    }
}

fn is_magnet(source: &str) -> bool {
    source.to_ascii_lowercase().starts_with("magnet:")
}

/// The torrent behind `source`, without downloading its files. For a magnet
/// link this asks the peers, in several rounds (see `METADATA_ROUNDS`).
async fn fetch_torrent(
    session: &Arc<Session>,
    source: &str,
    rounds: &[Duration],
    cancel: &AtomicBool,
) -> Result<ListOnlyResponse, BoxError> {
    for round in rounds {
        let add = add_source(source)?;
        let opts = AddTorrentOptions {
            list_only: true,
            peer_opts: Some(metadata_peer_options()),
            ..Default::default()
        };
        let listed = tokio::time::timeout(
            *round,
            cancellable(cancel, async {
                session
                    .add_torrent(add, Some(opts))
                    .await
                    .map_err(|e| BoxError::from(format!("Failed to read torrent: {e:#}")))
            }),
        )
        .await;
        match listed {
            Ok(Ok(AddTorrentResponse::ListOnly(resp))) => return Ok(resp),
            Ok(Ok(_)) => return Err("Torrent metadata was not returned".into()),
            Ok(Err(e)) => return Err(e),
            Err(_) => {}
        }
    }
    let secs = rounds.iter().sum::<Duration>().as_secs();
    Err(if is_magnet(source) {
        format!("No peer sent the file list of this magnet link in {secs} seconds. Try again later or use another link.")
    } else {
        format!("The torrent file was not received in {secs} seconds")
    }
    .into())
}

/// `AddTorrent` for a magnet link, `http(s)://…/.torrent` URL or local file.
fn add_source(source: &str) -> Result<AddTorrent<'static>, BoxError> {
    let lower = source.to_ascii_lowercase();
    if is_magnet(source) || lower.starts_with("http://") || lower.starts_with("https://") {
        Ok(AddTorrent::from_url(source.to_string()))
    } else {
        let bytes = std::fs::read(source)
            .map_err(|e| format!("Cannot read torrent file '{}': {}", source, e))?;
        Ok(AddTorrent::from_bytes(bytes))
    }
}

/// File names and sizes of a `list_only` response, in torrent order.
fn listed_files(resp: &ListOnlyResponse) -> Result<FileInfoList, BoxError> {
    let files = resp
        .info
        .iter_file_details()
        .map(|fd| (fd.filename.to_string(), fd.len))
        .collect();
    Ok(files)
}

fn emit_files_json(file_infos: &FileInfoList) {
    if file_infos.is_empty() {
        return;
    }
    let v: Vec<_> = file_infos
        .iter()
        .map(|(name, size)| serde_json::json!({ "name": name, "size": size }))
        .collect();
    println!("FILES: {}", serde_json::Value::Array(v));
}

fn emit_file_progress_json(file_infos: &FileInfoList, file_progress: &[u64]) {
    if file_infos.is_empty() || file_progress.is_empty() {
        return;
    }
    let v: Vec<_> = file_infos
        .iter()
        .enumerate()
        .map(|(i, (name, size))| {
            let downloaded = file_progress.get(i).copied().unwrap_or(0);
            let pct = if *size > 0 {
                (downloaded as f64 / *size as f64) * 100.0
            } else {
                100.0
            };
            serde_json::json!({
                "idx": i,
                "name": name,
                "downloaded": downloaded,
                "size": size,
                "pct": (pct * 10.0).round() / 10.0,
            })
        })
        .collect();
    println!("FILE_PROGRESS: {}", serde_json::Value::Array(v));
}

// ============================================================================
// NativeTorrentDownloader
// ============================================================================

/// Native torrent downloader using librqbit
pub struct NativeTorrentDownloader {
    magnet: String,
    output_dir: String,
    quiet: bool,
    proxy: ProxyConfig,
    _optimizer: Optimizer,
    config: TorrentConfig,
    cancel: Arc<AtomicBool>,
    files_cb: Option<FilesCb>,
    file_progress_cb: Option<FileProgressCb>,
    stats_cb: Option<StatsCb>,
    status_cb: Option<Arc<dyn Fn(String) + Send + Sync>>,
    progress_cb: Option<Arc<dyn Fn(f32) + Send + Sync>>,
    selection: FileSelection,
    seed: SeedLimits,
}

/// What the progress and seeding loops need to know about the torrent.
#[derive(Clone, Copy)]
struct LoopCtx<'a> {
    name: &'a str,
    file_infos: &'a FileInfoList,
    /// Indices being downloaded (`None` = every file)
    selected: Option<&'a BTreeSet<usize>>,
    progress_bar: &'a indicatif::ProgressBar,
}

/// What the download loop has reported so far.
#[derive(Default)]
struct Reported {
    /// Bytes downloaded at the previous reading, and when it was taken.
    /// `None` until librqbit has checked the files: what was already on disk
    /// is not download speed.
    last: Option<(u64, Instant)>,
    /// Percentage of the last status message
    status_pct: f32,
    /// [`CHECKING_STATUS`] is the current status
    checking: bool,
}

impl NativeTorrentDownloader {
    pub fn new(
        magnet: String,
        output_dir: String,
        quiet: bool,
        proxy: ProxyConfig,
        optimizer: Optimizer,
    ) -> Self {
        Self {
            magnet,
            output_dir,
            quiet,
            proxy,
            _optimizer: optimizer,
            config: TorrentConfig::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            files_cb: None,
            file_progress_cb: None,
            stats_cb: None,
            status_cb: None,
            progress_cb: None,
            selection: FileSelection::default(),
            seed: SeedLimits::default(),
        }
    }

    /// Download only these files (`--select`, `--select-glob`).
    pub fn set_selection(&mut self, selection: FileSelection) {
        self.selection = selection;
    }

    /// Keep seeding after the download until one of these limits is reached.
    pub fn set_seed_limits(&mut self, seed: SeedLimits) {
        self.seed = seed;
    }

    /// Apply port / DHT settings from the torrent configuration.
    pub fn set_config(&mut self, config: TorrentConfig) {
        self.config = config;
    }

    /// Token that stops the download when set to `true`.
    pub fn set_cancel_token(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = cancel;
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn set_status_callback<F>(&mut self, cb: F)
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        self.status_cb = Some(Arc::new(cb));
    }

    pub fn set_progress_callback<F>(&mut self, cb: F)
    where
        F: Fn(f32) + Send + Sync + 'static,
    {
        self.progress_cb = Some(Arc::new(cb));
    }

    fn emit_status(&self, msg: impl Into<String>) {
        let msg = msg.into();
        if let Some(cb) = &self.status_cb {
            cb(msg.clone());
        }
        if !self.quiet {
            print(&msg, self.quiet);
        }
    }

    fn emit_progress(&self, p: f32) {
        if let Some(cb) = &self.progress_cb {
            cb(p.clamp(0.0, 1.0));
        }
    }

    pub async fn download(&self) -> Result<(), BoxError> {
        self.emit_status(format!("Starting native torrent download: {}", self.magnet));
        self.emit_progress(0.0);

        if self.proxy.enabled {
            self.emit_status(
                "Warning: the native torrent client does not use the configured proxy",
            );
        }

        let output_path = self.ensure_output_dir()?;
        let session = self.create_session(&output_path).await?;
        let handle = self.add_torrent(&session).await?;

        if let Err(e) = self.wait_for_metadata(&handle).await {
            session.stop().await;
            return Err(e);
        }

        let name = handle.name().unwrap_or_else(|| "Torrent".to_string());
        let file_infos = self.extract_file_infos(&handle);
        let selected: Option<BTreeSet<usize>> =
            handle.only_files().map(|v| v.into_iter().collect());

        if let Some(cb) = &self.files_cb {
            cb(file_infos.clone());
        }
        if !self.quiet {
            emit_files_json(&file_infos);
        }

        let (_, size) = calculate_progress(
            &file_infos,
            &vec![0; file_infos.len()],
            selected.as_ref(),
            (0, handle.stats().total_bytes),
        );
        match &selected {
            Some(sel) => self.emit_status(format!(
                "Downloading: {} ({} of {} files, {} bytes)",
                name,
                sel.len(),
                file_infos.len(),
                size
            )),
            None => self.emit_status(format!("Downloading: {} ({} bytes)", name, size)),
        }

        let progress_bar = create_progress_bar(
            self.quiet,
            format!("Downloading {}", name),
            Some(size),
            false,
        );

        let ctx = LoopCtx {
            name: &name,
            file_infos: &file_infos,
            selected: selected.as_ref(),
            progress_bar: &progress_bar,
        };
        if let Err(e) = self.run_download_loop(&handle, &ctx).await {
            drop(handle);
            session.stop().await;
            return Err(e);
        }

        self.emit_progress(1.0);
        progress_bar.finish_with_message(format!("✓ {} downloaded successfully!", name));
        self.emit_status(format!("Download complete: {}", name));

        if self.seed.seeds() {
            self.seed_until_limit(&handle, &ctx, size).await;
        }

        drop(handle);
        session.stop().await;

        Ok(())
    }

    fn ensure_output_dir(&self) -> Result<PathBuf, BoxError> {
        let path = PathBuf::from(&self.output_dir);
        if !path.exists() {
            std::fs::create_dir_all(&path)?;
        }
        Ok(path)
    }

    async fn create_session(
        &self,
        output_path: &std::path::Path,
    ) -> Result<Arc<Session>, BoxError> {
        self.emit_status("Initializing BitTorrent session...");

        let peer_limit = peer_limit(raise_open_files_limit());
        let ports = candidate_ports(self.config.port);
        let mut last_error = None;
        for (i, &port) in ports.iter().enumerate() {
            // Another KGet process may take the port between this check and the
            // session start, so a failure there also moves on to the next one.
            let is_last = i + 1 == ports.len();
            if !is_last && !port_is_free(port) {
                continue;
            }
            let opts = SessionOptions {
                dht: dht_options(self.config.dht_enabled, Some(port)),
                persistence: None,
                // Only map ports automatically when the user did not pick one.
                listen: Some(ListenerOptions {
                    listen_addr: ([0, 0, 0, 0], port).into(),
                    enable_upnp_port_forwarding: self.config.port.is_none(),
                    ..Default::default()
                }),
                connect: Some(ConnectionOptions {
                    peer_opts: Some(peer_connection_options()),
                    ..Default::default()
                }),
                peer_limit: Some(peer_limit),
                ..Default::default()
            };
            match Session::new_with_opts(output_path.to_path_buf(), opts).await {
                Ok(session) => return Ok(session),
                Err(e) => last_error = Some(e),
            }
        }
        Err(match last_error {
            Some(e) => format!("Failed to create torrent session: {e:#}").into(),
            None => "Failed to create torrent session: no port to listen on".into(),
        })
    }

    async fn add_torrent(
        &self,
        session: &Arc<Session>,
    ) -> Result<Arc<librqbit::ManagedTorrent>, BoxError> {
        self.emit_status("Adding torrent...");

        let mut opts = AddTorrentOptions {
            overwrite: true,
            ..Default::default()
        };
        let mut add = add_source(&self.magnet)?;

        if is_magnet(&self.magnet) || !self.selection.is_empty() {
            // Fetch the file list first (the peers seen while resolving a
            // magnet are reused), then add the torrent with only the chosen
            // files, so only they are downloaded. librqbit (9.0.1 and 9.1.0
            // alike) still creates the other files: a piece that crosses into
            // one of them is written there, so it can reach its full length.
            // It is sparse where the file system allows it (KGE-111; see the
            // README and docs/DESKTOP.md).
            self.emit_status("Fetching torrent metadata from peers...");
            let resp = fetch_torrent(session, &self.magnet, &METADATA_ROUNDS, &self.cancel).await?;
            if !self.selection.is_empty() {
                let names: Vec<String> = listed_files(&resp)?.into_iter().map(|f| f.0).collect();
                let only = self.selection.resolve(&names)?;
                if let Some(only) = &only {
                    self.emit_status(format!("Selected {} of {} files", only.len(), names.len()));
                }
                opts.only_files = only;
            }
            opts.initial_peers = Some(resp.seen_peers);
            add = AddTorrent::from_bytes(resp.torrent_bytes);
        }

        let added = cancellable(&self.cancel, async {
            session
                .add_torrent(add, Some(opts))
                .await
                .map_err(|e| BoxError::from(format!("Failed to add torrent: {e}")))
        })
        .await;
        match added {
            Ok(AddTorrentResponse::Added(_, handle)) => Ok(handle),
            Ok(AddTorrentResponse::AlreadyManaged(_, handle)) => {
                self.emit_status("Torrent already exists, resuming...");
                Ok(handle)
            }
            Ok(AddTorrentResponse::ListOnly(_)) => {
                Err("Torrent was added in list-only mode".into())
            }
            Err(e) => Err(e),
        }
    }

    async fn wait_for_metadata(
        &self,
        handle: &Arc<librqbit::ManagedTorrent>,
    ) -> Result<(), BoxError> {
        self.emit_status("Fetching torrent metadata from peers...");

        let timeout = Duration::from_secs(METADATA_TIMEOUT_SECS);
        let start = Instant::now();

        loop {
            if start.elapsed() > timeout {
                return Err("Timeout waiting for torrent metadata. No peers found.".into());
            }
            if self.is_cancelled() {
                return Err(Box::new(crate::KgetError::Cancelled));
            }

            let stats = handle.stats();

            if let Some(error) = &stats.error {
                return Err(format!("Torrent error: {}", error).into());
            }

            if stats.total_bytes > 0 {
                return Ok(());
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    fn extract_file_infos(&self, handle: &Arc<librqbit::ManagedTorrent>) -> FileInfoList {
        handle
            .with_metadata(|meta| {
                meta.file_infos
                    .iter()
                    .map(|f| (f.relative_filename.to_string_lossy().to_string(), f.len))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn run_download_loop(
        &self,
        handle: &Arc<librqbit::ManagedTorrent>,
        ctx: &LoopCtx<'_>,
    ) -> Result<(), BoxError> {
        let mut reported = Reported::default();

        loop {
            if self.is_cancelled() {
                ctx.progress_bar.abandon_with_message("Cancelled");
                return Err(Box::new(crate::KgetError::Cancelled));
            }
            let stats = handle.stats();
            self.report(&stats, ctx, &mut reported);

            if download_finished(&stats, ctx.file_infos, ctx.selected) {
                break;
            }

            if let Some(error) = &stats.error {
                ctx.progress_bar
                    .abandon_with_message(format!("Error: {}", error));
                return Err(format!("Download failed: {}", error).into());
            }

            tokio::time::sleep(Duration::from_millis(PROGRESS_UPDATE_INTERVAL_MS)).await;
        }

        Ok(())
    }

    /// Report one reading of librqbit's statistics: callbacks, progress bar
    /// and `PROGRESS:` line.
    fn report(&self, stats: &librqbit::TorrentStats, ctx: &LoopCtx<'_>, reported: &mut Reported) {
        let LoopCtx {
            name,
            file_infos,
            selected,
            progress_bar,
        } = *ctx;
        let checking = is_checking(stats);
        let download_stats = self.compute_stats(stats, file_infos, selected, reported.last);
        reported.last = (!checking).then(|| (download_stats.downloaded, Instant::now()));

        let (downloaded_str, total_str) = download_stats.format_sizes();
        let msg = format!(
            "{} - {:.1}% ({}/{})",
            name, download_stats.progress_pct, downloaded_str, total_str
        );
        progress_bar.set_position(download_stats.downloaded);
        progress_bar.set_message(if checking {
            format!("{name} - {CHECKING_STATUS}")
        } else {
            msg.clone()
        });

        // Nothing changes during the check, and frontends replace the status
        // text on every progress update: report the 0% once, before the status.
        if !(checking && reported.checking) {
            self.emit_progress(download_stats.progress_pct / 100.0);
            if let Some(cb) = &self.stats_cb {
                cb(self.with_limits(swarm_stats(
                    stats,
                    download_stats.downloaded,
                    download_stats.total,
                    (selected.map(|s| s.len()), file_infos.len()),
                )));
            }
        }
        if let Some(cb) = &self.file_progress_cb
            && !stats.file_progress.is_empty()
        {
            cb(stats.file_progress.clone());
        }

        // Line-oriented output for external parsers (never in quiet/JSONL mode)
        if !self.quiet {
            progress_bar.suspend(|| {
                println!(
                    "PROGRESS: {:.1}% ({}/{}) SPEED: {}/s ETA: {}",
                    download_stats.progress_pct,
                    downloaded_str,
                    total_str,
                    download_stats.format_speed(),
                    download_stats.eta
                );
                emit_file_progress_json(file_infos, &stats.file_progress);
            });
        }

        if checking {
            if !reported.checking {
                self.emit_status(CHECKING_STATUS);
            }
        } else if reported.checking
            || (download_stats.progress_pct - reported.status_pct).abs() >= PROGRESS_EMIT_THRESHOLD
        {
            self.emit_status(msg);
            reported.status_pct = download_stats.progress_pct;
        }
        reported.checking = checking;
    }

    /// Add the configured seeding limits to a stats payload.
    fn with_limits(&self, mut s: TorrentStats) -> TorrentStats {
        s.seed_ratio_limit = self.seed.ratio;
        s.seed_time_limit_secs = self.seed.time.map(|t| t.as_secs());
        s
    }

    /// Keep the torrent running after the download until a seeding limit is
    /// reached or the job is cancelled (either way the download succeeded).
    async fn seed_until_limit(
        &self,
        handle: &Arc<librqbit::ManagedTorrent>,
        ctx: &LoopCtx<'_>,
        size: u64,
    ) {
        let mut limits = Vec::new();
        if let Some(r) = self.seed.ratio {
            limits.push(format!("ratio {r}"));
        }
        if let Some(t) = self.seed.time {
            limits.push(format_eta(t.as_secs_f64()));
        }
        self.emit_status(format!("Seeding until {}", limits.join(" or ")));
        let start = Instant::now();
        loop {
            if self.is_cancelled() {
                self.emit_status("Seeding stopped");
                return;
            }
            let stats = handle.stats();
            if let Some(error) = &stats.error {
                self.emit_status(format!("Seeding stopped: {error}"));
                return;
            }
            let mut s = self.with_limits(swarm_stats(
                &stats,
                size,
                size,
                (ctx.selected.map(|s| s.len()), ctx.file_infos.len()),
            ));
            s.seeding = true;
            s.seeding_secs = Some(start.elapsed().as_secs());
            let up = humansize::format_size(s.upload_bps, humansize::BINARY);
            ctx.progress_bar.set_message(format!(
                "{} - seeding, ratio {:.2}, {} peers, up {}/s",
                ctx.name, s.ratio, s.peers, up
            ));
            if !self.quiet {
                ctx.progress_bar.suspend(|| {
                    println!(
                        "SEEDING: ratio {:.2} UP: {}/s PEERS: {}",
                        s.ratio, up, s.peers
                    )
                });
            }
            if let Some(cb) = &self.stats_cb {
                cb(s);
            }
            match self
                .seed
                .should_stop(stats.uploaded_bytes, size, start.elapsed())
            {
                Some(SeedStop::Ratio) => {
                    self.emit_status("Seed ratio reached");
                    return;
                }
                Some(SeedStop::Time) => {
                    self.emit_status("Seeding time limit reached");
                    return;
                }
                None => {}
            }
            tokio::time::sleep(Duration::from_millis(PROGRESS_UPDATE_INTERVAL_MS)).await;
        }
    }

    /// While librqbit checks the files, `progress_bytes` counts the bytes
    /// checked, not downloaded, so nothing counts as downloaded (KGE-120).
    /// 100% means every chosen byte is there, never a rounded 99.99%.
    fn compute_stats(
        &self,
        stats: &librqbit::TorrentStats,
        file_infos: &FileInfoList,
        selected: Option<&BTreeSet<usize>>,
        last: Option<(u64, Instant)>,
    ) -> DownloadStats {
        let (downloaded, total) = if is_checking(stats) {
            let none = vec![0; file_infos.len()];
            calculate_progress(file_infos, &none, selected, (0, stats.total_bytes))
        } else {
            calculate_progress(
                file_infos,
                &stats.file_progress,
                selected,
                (stats.progress_bytes, stats.total_bytes),
            )
        };

        let progress_pct = if total == 0 {
            0.0
        } else if downloaded >= total {
            100.0
        } else {
            ((downloaded as f64 / total as f64 * 100.0) as f32).min(99.9)
        };

        let speed = match last {
            Some((bytes, at)) if at.elapsed() > Duration::ZERO => {
                downloaded.saturating_sub(bytes) as f64 / at.elapsed().as_secs_f64()
            }
            _ => 0.0,
        };

        let eta = if speed > 0.0 && total > downloaded {
            format_eta((total - downloaded) as f64 / speed)
        } else {
            "--".to_string()
        };

        DownloadStats {
            downloaded,
            total,
            speed,
            eta,
            progress_pct,
        }
    }
}

// ============================================================================
// Public API
// ============================================================================

/// Download a magnet link or `.torrent` using the native torrent client
pub fn download_magnet_native(
    magnet: &str,
    output_dir: &str,
    quiet: bool,
    proxy: ProxyConfig,
    optimizer: Optimizer,
    callbacks: TorrentCallbacks,
    opts: TorrentOptions,
) -> Result<(), BoxError> {
    let mut downloader = NativeTorrentDownloader::new(
        magnet.to_string(),
        output_dir.to_string(),
        quiet,
        proxy,
        optimizer,
    );
    downloader.set_config(opts.config);
    if let Some(cancel) = opts.cancel {
        downloader.set_cancel_token(cancel);
    }
    downloader.files_cb = opts.on_files;
    downloader.file_progress_cb = opts.on_file_progress;
    downloader.stats_cb = opts.on_stats;
    downloader.set_selection(opts.selection);
    downloader.set_seed_limits(opts.seed);

    if let Some(status) = callbacks.status {
        downloader.set_status_callback(move |s| status(s));
    }

    if let Some(progress) = callbacks.progress {
        downloader.set_progress_callback(move |p| progress(p));
    }

    tokio::runtime::Runtime::new()?.block_on(downloader.download())
}

/// Fetch the metadata of a magnet link or `.torrent` and return its files
/// `(path, size)` in torrent order, without downloading anything.
pub fn list_files_native(
    source: &str,
    config: &TorrentConfig,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Vec<(String, u64)>, BoxError> {
    let cancel = cancel.unwrap_or_default();
    tokio::runtime::Runtime::new()?.block_on(async {
        let opts = SessionOptions {
            dht: dht_options(config.dht_enabled, config.port),
            persistence: None,
            ..Default::default()
        };
        let session = Session::new_with_opts(std::env::temp_dir(), opts)
            .await
            .map_err(|e| format!("Failed to create torrent session: {}", e))?;
        let listed = fetch_torrent(&session, source, &METADATA_ROUNDS, &cancel).await;
        session.stop().await;
        listed_files(&listed?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit::TorrentStatsState as State;

    fn stats(state: State, file_progress: Vec<u64>, finished: bool) -> librqbit::TorrentStats {
        librqbit::TorrentStats {
            state,
            file_progress,
            error: None,
            progress_bytes: 0,
            uploaded_bytes: 0,
            total_bytes: 0,
            finished,
            live: None,
        }
    }

    #[test]
    fn a_configured_port_is_the_only_one_tried() {
        assert_eq!(candidate_ports(Some(51413)), [51413]);
        assert_eq!(candidate_ports(Some(0)), [0]);
    }

    #[test]
    fn default_ports_end_with_one_chosen_by_the_system() {
        let ports = candidate_ports(None);
        assert_eq!(ports.first(), Some(&6881));
        assert_eq!(ports.last(), Some(&0));
    }

    #[test]
    fn a_port_in_use_is_not_free() {
        let any = (std::net::Ipv4Addr::UNSPECIFIED, 0);
        let tcp = std::net::TcpListener::bind(any).unwrap();
        assert!(!port_is_free(tcp.local_addr().unwrap().port()));
        let udp = std::net::UdpSocket::bind(any).unwrap();
        assert!(!port_is_free(udp.local_addr().unwrap().port()));
    }

    #[test]
    fn silent_peers_are_kept_past_the_keep_alive_interval() {
        let opts = peer_connection_options();
        assert!(opts.read_write_timeout.unwrap() > Duration::from_secs(120));
        assert!(opts.connect_timeout.unwrap() < Duration::from_secs(10));
    }

    #[test]
    fn mute_peers_do_not_hold_up_the_file_list() {
        let opts = metadata_peer_options();
        assert!(opts.read_write_timeout.unwrap() <= Duration::from_secs(10));
        assert!(opts.connect_timeout.unwrap() < Duration::from_secs(10));
    }

    /// Peers that take the connection and never say a word, as many as
    /// librqbit asks at once. Returns their ports; they live as long as the
    /// returned listeners.
    async fn mute_peers(count: usize) -> Vec<tokio::net::TcpListener> {
        let mut peers = Vec::new();
        for _ in 0..count {
            peers.push(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
        }
        peers
    }

    /// A tracker that answers every announce with `ports` on this machine.
    async fn tracker(ports: &[u16]) -> wiremock::MockServer {
        let mut body = format!("d8:intervali1800e5:peers{}:", ports.len() * 6).into_bytes();
        for port in ports {
            body.extend([127, 0, 0, 1]);
            body.extend(port.to_be_bytes());
        }
        body.push(b'e');
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
        server
    }

    async fn local_session(dir: &std::path::Path) -> Arc<Session> {
        let opts = SessionOptions {
            dht: None,
            persistence: None,
            listen: Some(ListenerOptions {
                listen_addr: ([127, 0, 0, 1], 0).into(),
                ..Default::default()
            }),
            // As in a download, where silent peers are kept for long.
            connect: Some(ConnectionOptions {
                peer_opts: Some(peer_connection_options()),
                ..Default::default()
            }),
            ..Default::default()
        };
        Session::new_with_opts(dir.to_path_buf(), opts)
            .await
            .unwrap()
    }

    /// A session that has the whole of a small file, and its torrent.
    async fn seeder(dir: &std::path::Path) -> (Arc<Session>, Vec<u8>, String) {
        let file = dir.join("free.bin");
        std::fs::write(&file, vec![7u8; 100_000]).unwrap();
        let torrent = librqbit::create_torrent(
            &file,
            Default::default(),
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let hash = torrent.info_hash().as_string();
        let bytes = torrent.as_bytes().unwrap().to_vec();
        let session = local_session(dir).await;
        let handle = add(&session, bytes.clone(), dir, Vec::new()).await;
        handle.wait_until_completed().await.unwrap();
        (session, bytes, hash)
    }

    async fn add(
        session: &Arc<Session>,
        torrent: Vec<u8>,
        dir: &std::path::Path,
        peers: Vec<std::net::SocketAddr>,
    ) -> Arc<librqbit::ManagedTorrent> {
        let opts = AddTorrentOptions {
            overwrite: true,
            output_folder: Some(dir.to_string_lossy().into_owned()),
            initial_peers: Some(peers),
            ..Default::default()
        };
        session
            .add_torrent(AddTorrent::from_bytes(torrent), Some(opts))
            .await
            .unwrap()
            .into_handle()
            .unwrap()
    }

    /// The only peer with the file list waits behind 128 mute ones, which is
    /// every slot librqbit has. With the 150 s of a download this took minutes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_magnet_gets_its_file_list_from_behind_mute_peers() {
        let shared = tempfile::tempdir().unwrap();
        let (seeder, _, hash) = seeder(shared.path()).await;

        let mute = mute_peers(128).await;
        let mut ports: Vec<u16> = mute
            .iter()
            .map(|p| p.local_addr().unwrap().port())
            .collect();
        ports.push(seeder.listen_addr().unwrap().port());
        let tracker = tracker(&ports).await;
        let magnet = format!("magnet:?xt=urn:btih:{hash}&tr={}/announce", tracker.uri());

        let dir = tempfile::tempdir().unwrap();
        let session = local_session(dir.path()).await;
        let found = fetch_torrent(
            &session,
            &magnet,
            &[Duration::from_secs(40)],
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert_eq!(
            listed_files(&found).unwrap(),
            [("free.bin".to_string(), 100_000)]
        );
        session.stop().await;
        seeder.stop().await;
    }

    /// A peer that takes an encrypted connection and then waits in silence,
    /// but has everything for those who come without encryption.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_silent_to_encryption_is_tried_without() {
        let shared = tempfile::tempdir().unwrap();
        let (seeder, torrent, _) = seeder(shared.path()).await;
        let target = seeder.listen_addr().unwrap();
        let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = peer.local_addr().unwrap();
        tokio::spawn(async move {
            let mut silent = Vec::new();
            loop {
                let (mut stream, _) = peer.accept().await.unwrap();
                let mut start = [0u8; 20];
                let mut len = 0;
                while len < start.len() {
                    len = stream.peek(&mut start).await.unwrap();
                }
                if &start == b"\x13BitTorrent protocol" {
                    tokio::spawn(async move {
                        let mut to = tokio::net::TcpStream::connect(target).await.unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut to).await;
                    });
                } else {
                    silent.push(stream);
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let session = local_session(dir.path()).await;
        let handle = add(&session, torrent, dir.path(), vec![addr]).await;
        tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
            .await
            .expect("the peer was not tried without encryption")
            .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("free.bin")).unwrap(),
            vec![7u8; 100_000]
        );
        session.stop().await;
        seeder.stop().await;
    }

    /// Every unchoke makes us send our requests again: a peer that does only
    /// that must be dropped, not answered for ever.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_chokes_in_a_loop_is_dropped() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let shared = tempfile::tempdir().unwrap();
        let (seeder, torrent, _) = seeder(shared.path()).await;
        seeder.stop().await;
        let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = peer.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let session = local_session(dir.path()).await;
        let pieces = 100_000usize.div_ceil(
            librqbit::torrent_from_bytes(&torrent)
                .unwrap()
                .info
                .data
                .piece_length as usize,
        );
        let _handle = add(&session, torrent, dir.path(), vec![addr]).await;

        let looping = async {
            let mut hello = [0u8; 68];
            let mut stream = loop {
                let (mut stream, _) = peer.accept().await.unwrap();
                stream.read_exact(&mut hello).await.unwrap();
                if hello[0] == 19 {
                    break stream;
                }
            };
            hello[20..28].fill(0); // no extensions
            hello[48..].fill(b'x'); // our own peer id
            stream.write_all(&hello).await.unwrap();
            let bitfield = pieces.div_ceil(8);
            let mut start = (bitfield as u32 + 1).to_be_bytes().to_vec();
            start.push(5);
            for byte in 0..bitfield {
                let bits = (pieces - byte * 8).min(8);
                start.push(0xFFu8 << (8 - bits));
            }
            start.extend([0, 0, 0, 1, 1]);
            stream.write_all(&start).await.unwrap();
            let (mut read, mut write) = stream.split();
            let mut sink = tokio::io::sink();
            let drain = tokio::io::copy(&mut read, &mut sink);
            let choke = async {
                // Slow enough for the requests to be out before each choke.
                while write
                    .write_all(&[0, 0, 0, 1, 0, 0, 0, 0, 1, 1])
                    .await
                    .is_ok()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::select! { _ = drain => {}, _ = choke => {} }
        };
        tokio::time::timeout(Duration::from_secs(20), looping)
            .await
            .expect("the peer is still connected");
        session.stop().await;
    }

    /// With nobody to ask, a magnet ends with an error instead of staying at
    /// 0% for good, after asking the tracker once per round.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_magnet_without_peers_gives_up_after_the_last_round() {
        let dir = tempfile::tempdir().unwrap();
        let session = local_session(dir.path()).await;
        let mute = mute_peers(1).await;
        let tracker = tracker(&[mute[0].local_addr().unwrap().port()]).await;
        let magnet = format!(
            "magnet:?xt=urn:btih:{}&tr={}/announce",
            "0".repeat(40),
            tracker.uri()
        );
        let rounds = [Duration::from_secs(1); 2];
        let error = fetch_torrent(&session, &magnet, &rounds, &AtomicBool::new(false))
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("in 2 seconds"), "{error}");
        assert_eq!(tracker.received_requests().await.unwrap().len(), 2);
        session.stop().await;
    }

    #[test]
    fn few_open_files_keep_the_small_peer_limit() {
        assert_eq!(peer_limit(None), PEER_LIMIT_FEW_FILES);
        assert_eq!(peer_limit(Some(256)), PEER_LIMIT_FEW_FILES);
        assert_eq!(peer_limit(Some(WANTED_OPEN_FILES)), PEER_LIMIT);
    }

    /// The macOS app runs one process per torrent: a second session must start
    /// while the first one holds its port.
    #[tokio::test]
    async fn two_sessions_with_the_default_port_start_together() {
        let dir = tempfile::tempdir().unwrap();
        let config = TorrentConfig {
            dht_enabled: false,
            ..Default::default()
        };
        let mut downloader = NativeTorrentDownloader::new(
            "magnet:?xt=urn:btih:0000000000000000000000000000000000000000".to_string(),
            dir.path().to_string_lossy().into_owned(),
            true,
            ProxyConfig::default(),
            Optimizer::new(),
        );
        downloader.set_config(config);
        let first = downloader.create_session(dir.path()).await.unwrap();
        let second = downloader.create_session(dir.path()).await.unwrap();
        assert_ne!(
            first.announce_port().unwrap(),
            second.announce_port().unwrap()
        );
        first.stop().await;
        second.stop().await;
    }

    /// KGE-119: the moment librqbit has checked every byte on disk but is
    /// still Initializing. progress_bytes == total_bytes then, and the old
    /// fallback took that for a finished download.
    #[test]
    fn the_initial_check_is_not_a_finished_download() {
        let files: FileInfoList = vec![
            ("c_small.txt".into(), 100_000),
            ("b_big.bin".into(), 40_000_000),
            ("a_small.txt".into(), 100_000),
        ];
        let sel: BTreeSet<usize> = [2].into();
        let mut checking = stats(State::Initializing { paused: false }, Vec::new(), false);
        checking.progress_bytes = 40_200_000;
        checking.total_bytes = 40_200_000;
        // What the old loop computed: 40200000 of 40200000, "complete".
        let (downloaded, total) = calculate_progress(
            &files,
            &checking.file_progress,
            Some(&sel),
            (checking.progress_bytes, checking.total_bytes),
        );
        assert!(downloaded >= total && total > 0);
        assert!(!download_finished(&checking, &files, Some(&sel)));
        assert!(!download_finished(&checking, &files, None));
        // Even if librqbit said finished while initializing.
        checking.finished = true;
        assert!(!download_finished(&checking, &files, Some(&sel)));

        // Live with nothing downloaded yet (0 peers).
        let started = stats(State::Live, vec![0, 0, 0], false);
        assert!(!download_finished(&started, &files, Some(&sel)));
        // The neighbor's shared piece is not the chosen file.
        let neighbor = stats(State::Live, vec![0, 262_144, 0], false);
        assert!(!download_finished(&neighbor, &files, Some(&sel)));
        // The chosen file is complete.
        let done = stats(State::Live, vec![0, 262_144, 100_000], false);
        assert!(download_finished(&done, &files, Some(&sel)));
        assert!(!download_finished(&done, &files, None));
        // librqbit's verdict for a selection.
        let finished = stats(State::Live, vec![0, 0, 99_000], true);
        assert!(download_finished(&finished, &files, Some(&sel)));
        // A failed torrent is not a finished one.
        let failed = stats(State::Error, vec![100_000, 40_000_000, 100_000], true);
        assert!(!download_finished(&failed, &files, None));
        // Without per-file progress, only librqbit's verdict counts.
        assert!(!download_finished(
            &stats(State::Live, Vec::new(), false),
            &files,
            None
        ));
        assert!(download_finished(
            &stats(State::Paused, Vec::new(), true),
            &files,
            None
        ));
    }

    /// KGE-120: librqbit checking 40200000 of 40200000 bytes was shown as
    /// 100%, then the progress fell back to what was really downloaded.
    #[test]
    fn the_initial_check_is_reported_as_zero_percent() {
        use std::sync::Mutex;
        let files: FileInfoList = vec![
            ("c_small.txt".into(), 100_000),
            ("b_big.bin".into(), 40_000_000),
            ("a_small.txt".into(), 100_000),
        ];
        let sel: BTreeSet<usize> = [0, 2].into();
        let events: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut dl = NativeTorrentDownloader::new(
            "magnet:?".into(),
            ".".into(),
            true,
            ProxyConfig::default(),
            Optimizer::default(),
        );
        let log = events.clone();
        dl.set_progress_callback(move |p| log.lock().unwrap().push(format!("progress {p}")));
        let log = events.clone();
        dl.set_status_callback(move |s| log.lock().unwrap().push(format!("status {s}")));
        let log = events.clone();
        dl.stats_cb = Some(Arc::new(move |s: TorrentStats| {
            let line = format!("stats {}/{}", s.downloaded, s.size);
            log.lock().unwrap().push(line);
        }));
        let bar = indicatif::ProgressBar::hidden();
        let ctx = LoopCtx {
            name: "t",
            file_infos: &files,
            selected: Some(&sel),
            progress_bar: &bar,
        };
        let mut reported = Reported::default();
        let mut tick = |s: &librqbit::TorrentStats| {
            dl.report(s, &ctx, &mut reported);
            std::mem::take(&mut *events.lock().unwrap())
        };

        let mut checking = stats(State::Initializing { paused: false }, Vec::new(), false);
        checking.total_bytes = 40_200_000;
        checking.progress_bytes = 20_000_000;
        // The status comes last: frontends show the latest text.
        assert_eq!(
            tick(&checking),
            ["progress 0", "stats 0/200000", "status Checking files..."]
        );
        checking.progress_bytes = 40_200_000;
        assert!(tick(&checking).is_empty());
        assert_eq!(bar.position(), 0);

        // Half was already on disk. The status replaces "Checking files...".
        let resumed = tick(&stats(State::Live, vec![100_000, 262_144, 0], false));
        assert_eq!(resumed[..2], ["progress 0.5", "stats 100000/200000"]);
        assert!(resumed[2].starts_with("status t - 50.0%"), "{resumed:?}");
        let done = tick(&stats(State::Live, vec![100_000, 0, 100_000], true));
        assert_eq!(done[..2], ["progress 1", "stats 200000/200000"]);
    }

    /// The line and callbacks share these numbers.
    #[test]
    fn only_a_complete_download_is_100_percent_and_disk_content_is_not_speed() {
        let dl = NativeTorrentDownloader::new(
            "magnet:?".into(),
            ".".into(),
            true,
            ProxyConfig::default(),
            Optimizer::default(),
        );
        let size = 100_000_000_000;
        let files: FileInfoList = vec![("big.bin".into(), size)];
        let almost = stats(State::Live, vec![size - 1], false);
        let s = dl.compute_stats(&almost, &files, None, None);
        assert_eq!((s.progress_pct, s.speed), (99.9, 0.0));
        let done = stats(State::Live, vec![size], true);
        assert_eq!(
            dl.compute_stats(&done, &files, None, None).progress_pct,
            100.0
        );
    }

    #[test]
    fn progress_counts_only_selected_files() {
        let files: FileInfoList = vec![("a".into(), 100), ("b".into(), 50), ("c".into(), 10)];
        let done = [100, 25, 0];
        assert_eq!(calculate_progress(&files, &done, None, (0, 0)), (125, 160));
        let sel: BTreeSet<usize> = [1, 2].into();
        assert_eq!(
            calculate_progress(&files, &done, Some(&sel), (0, 0)),
            (25, 60)
        );
        assert_eq!(calculate_progress(&Vec::new(), &[], None, (7, 9)), (7, 9));
        assert_eq!(mibps_to_bps(1.0), 1_048_576);
    }

    #[test]
    fn eta_uses_integer_division() {
        assert_eq!(format_eta(119.0), "1m 59s");
        assert_eq!(format_eta(5.4), "5s");
        assert_eq!(format_eta(3_661.0), "1h 1m");
    }
}
