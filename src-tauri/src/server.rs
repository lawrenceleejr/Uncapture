//! Local HTTP server: serves the UI and a small JSON API on 127.0.0.1. Shared
//! by the app window (Tauri) and the terminal/browser mode (`--serve`).

use crate::card::{self, CardSource};
use crate::cluster::{self, Filter, Ymd};
use crate::source::*;
use chrono::{Datelike, TimeZone};
use include_dir::{include_dir, Dir};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use tiny_http::{Header, Method, Request, Response, StatusCode};

static WEB: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../web");

pub type WindowCtl = Box<dyn Fn(&str, &Value) -> Value + Send + Sync>;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub window: u32,
    pub clusters_only: bool,
    pub daily: bool,
    /// iCloud Shared Library photos (off: deleting one removes it for everyone)
    pub include_shared: bool,
    pub videos_only: bool,
    pub screenshots_only: bool,
    /// date range, "YYYY-MM-DD", inclusive
    pub from: Option<String>,
    pub to: Option<String>,
}
impl Default for Settings {
    fn default() -> Self {
        Settings { window: cluster::DEFAULT_WINDOW, clusters_only: true, daily: false, include_shared: false, videos_only: false, screenshots_only: false, from: None, to: None }
    }
}

/// Saved in `~/Library/Application Support/Uncapture/state.json`. Marks are
/// keyed by `localIdentifier`, so they survive any change of ids or order.
#[derive(Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct State {
    keep: Vec<String>,
    del: Vec<String>,
    settings: Settings,
    /// the last day daily cleanup was finished, "YYYY-MM-DD"
    daily_done: Option<String>,
    /// daily cleanup, by day of the year ("MM-DD"): each time photos of that
    /// day were deleted from daily cleanup, when and how many
    daily_log: std::collections::BTreeMap<String, Vec<DailyEntry>>,
    /// every delete: when, how many, about how many bytes (the space cleared)
    deletions: Vec<Deletion>,
    first_delete_seen: bool,
    /// photos hidden with H (newest last): B shows them again, one by one,
    /// across launches
    hidden: Vec<Hidden>,
    /// a card's photos already copied off it (card/state.json only)
    rescued: Vec<Rescued>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Rescued {
    local: String,
    /// "folder" or "photos"
    to: String,
    /// s since 1970
    at: i64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Hidden {
    local: String,
    /// s since 1970
    at: i64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Deletion {
    /// "YYYY-MM-DD"
    date: String,
    photos: usize,
    bytes: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct DailyEntry {
    /// "YYYY-MM-DD", the day of the cleanup
    date: String,
    deleted: usize,
}

#[derive(Default)]
struct Lib {
    assets: Vec<Asset>,
    by_id: HashMap<String, usize>,
    version: u64,
    loading: bool,
    loaded: bool,
    /// how long the last full read of the library took (the plan's target:
    /// under 2 s for 100,000 assets on an M1)
    fetch_ms: u64,
}

/* Sharp copies for daily cleanup. Display-size images are local only, and
   with "Optimize Mac Storage" many photos only have small renditions on the
   Mac. Opening a day asks for a sharp copy of each of its photos (up to
   SHARP_MAX), downloaded in the background a few at a time and kept on disk;
   /api/img then serves those, resized to the size asked for. */
const SHARP_PX: u32 = 2048;
pub const SHARP_MAX: usize = 300;
const SHARP_WORKERS: usize = 3;
const SHARP_KEEP: usize = 1500;
const SHARP_BYTES: u64 = 1_000_000_000;

#[derive(Default)]
struct Sharp {
    job: u64,
    queue: std::collections::VecDeque<String>,
    total: usize,
    done: usize,
    failed: usize,
    /// ids whose sharp copy is ready, in this job
    ready: Vec<String>,
    workers: usize,
}

// (v2: copies made before pictures were turned upright could be sideways)
fn sharp_dir() -> PathBuf {
    data_dir().join("sharp-v2")
}
fn sharp_file(id: &str) -> PathBuf {
    sharp_dir().join(format!("{}.jpg", id))
}

pub struct App {
    src: Arc<dyn PhotoSource>,
    state_file: PathBuf,
    /// A card's App (its own marks and settings, in card/state.json): the
    /// card. None for the Photos library's.
    card: Option<Arc<CardSource>>,
    /// a card's App: the Photos library, to add rescued photos to
    photos: Option<Arc<dyn PhotoSource>>,
    /// The Photos library's App: the card open now. While there is one, the
    /// API (all but /api/card/) is the card's.
    card_app: RwLock<Option<Arc<App>>>,
    /// disk images to offer as cards (`--card FILE`)
    pub card_images: Mutex<Vec<PathBuf>>,
    card_opening: Mutex<()>,
    /// photos being copied off the card: (done, of)
    rescuing: Mutex<(usize, usize)>,
    /// where the last rescue went (Show in Finder)
    last_rescue: Mutex<Option<PathBuf>>,
    sharp: Mutex<Sharp>,
    /// sharp copies resized for the page: (id, px) → JPEG, a few hundred
    sharp_sized: Mutex<(HashMap<(String, u32), Arc<Vec<u8>>>, std::collections::VecDeque<(String, u32)>)>,
    lib: RwLock<Lib>,
    state: Mutex<State>,
    progress: Mutex<HashMap<String, f64>>,
    sizes: Mutex<HashMap<String, Option<u64>>>,
    refresh: Mutex<(bool, bool)>, // (running, again)
    pub shell: &'static str,
    pub window: Arc<std::sync::OnceLock<WindowCtl>>,
    /// A secret made at each launch. Only the app's own window (or the link
    /// printed by --serve) has it, and every /api request must carry it, so
    /// other programs on this Mac can't use Uncapture's Photos access.
    pub key: String,
    /// copies for undo being made before a delete: (done, of)
    undo_copying: Mutex<(usize, usize)>,
    /// a delete and an undo never run at once
    undo_lock: Mutex<()>,
}

/* Undo of the last delete. Apps can't recover photos from Recently Deleted,
   so before a delete Uncapture keeps its own copy of each photo (its files,
   date, place, heart, albums), in `undo/`, and undo adds them back as new
   items. One batch: the next delete replaces it; it's dropped after a week. */
const UNDO_BYTES: u64 = 4_000_000_000;
const UNDO_DAYS: i64 = 7;

#[derive(Serialize, Deserialize, Default, Clone)]
struct UndoPhoto {
    id: String,
    bytes: u64,
    /// taken on the day a daily cleanup was cleaning up
    of_day: bool,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct UndoBatch {
    /// "YYYY-MM-DD" of the delete, and when (s since 1970)
    date: String,
    at: i64,
    photos: Vec<UndoPhoto>,
    /// deleted but not kept (over the cap, or the copy failed)
    not_kept: usize,
    /// its entry in `deletions`, and in `daily_log[day]`
    deletion: Option<usize>,
    day: Option<String>,
    day_entry: Option<usize>,
}

fn undo_dir() -> PathBuf {
    data_dir().join("undo")
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn undo_batch() -> Option<UndoBatch> {
    let b: UndoBatch = fs::read(undo_dir().join("batch.json")).ok().and_then(|b| serde_json::from_slice(&b).ok())?;
    if b.photos.is_empty() || unix_now() - b.at > UNDO_DAYS * 86_400 {
        let _ = fs::remove_dir_all(undo_dir());
        return None;
    }
    Some(b)
}

fn undo_json(b: &Option<UndoBatch>) -> Value {
    match b {
        Some(b) => json!({ "photos": b.photos.len(), "bytes": b.photos.iter().map(|p| p.bytes).sum::<u64>(), "date": b.date, "notKept": b.not_kept, "at": b.at }),
        None => Value::Null,
    }
}

/// 128 random bits, hex.
fn new_key() -> String {
    let mut b = [0u8; 16];
    if File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_err() {
        // (no /dev/urandom: time and pid, hashed; still unknown to others)
        let seed = format!("{:?}{}", std::time::SystemTime::now(), std::process::id());
        b[..8].copy_from_slice(&u64::from_str_radix(&short_id(&seed), 16).unwrap_or(0).to_le_bytes());
        b[8..].copy_from_slice(&u64::from_str_radix(&short_id(&format!("{}x", seed)), 16).unwrap_or(0).to_le_bytes());
    }
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// Equal without telling how much of it matched by how long it took.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}
pub fn data_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        home().join("Library").join("Application Support").join("Uncapture")
    } else {
        home().join(".uncapture")
    }
}
fn write_atomic(path: &Path, data: &[u8]) -> bool {
    let _ = fs::create_dir_all(path.parent().unwrap());
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data).is_ok() && fs::rename(&tmp, path).is_ok()
}

/// The Mac's UTC offset (minutes) at an instant: daylight saving included.
pub fn local_offset(ms: i64) -> i32 {
    chrono::Local.timestamp_millis_opt(ms).single().map(|d| d.offset().local_minus_utc() / 60).unwrap_or(0)
}

/// Today in local time (`UNCAPTURE_TODAY=YYYY-MM-DD` overrides, for tests).
pub fn today() -> Ymd {
    if let Some(d) = std::env::var("UNCAPTURE_TODAY").ok().and_then(|s| parse_day(&s)) {
        return d;
    }
    let d = chrono::Local::now().date_naive();
    (d.year(), d.month(), d.day())
}
fn parse_day(s: &str) -> Option<Ymd> {
    let d = chrono::NaiveDate::parse_from_str(s.get(..10)?, "%Y-%m-%d").ok()?;
    Some((d.year(), d.month(), d.day()))
}
fn fmt_day(d: Ymd) -> String {
    format!("{:04}-{:02}-{:02}", d.0, d.1, d.2)
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn bare(src: Arc<dyn PhotoSource>, shell: &'static str, key: String, window: Arc<std::sync::OnceLock<WindowCtl>>, state_file: PathBuf, state: State, card: Option<Arc<CardSource>>, photos: Option<Arc<dyn PhotoSource>>) -> App {
        App {
            key,
            src,
            state_file,
            card,
            photos,
            card_app: RwLock::new(None),
            card_images: Mutex::new(Vec::new()),
            card_opening: Mutex::new(()),
            rescuing: Mutex::new((0, 0)),
            last_rescue: Mutex::new(None),
            sharp: Mutex::new(Sharp::default()),
            sharp_sized: Mutex::new((HashMap::new(), Default::default())),
            lib: RwLock::new(Lib::default()),
            state: Mutex::new(state),
            progress: Mutex::new(HashMap::new()),
            sizes: Mutex::new(HashMap::new()),
            refresh: Mutex::new((false, false)),
            shell,
            window,
            undo_copying: Mutex::new((0, 0)),
            undo_lock: Mutex::new(()),
        }
    }

    pub fn new(src: Arc<dyn PhotoSource>, shell: &'static str) -> Arc<App> {
        let state_file = data_dir().join("state.json");
        let state: State = fs::read(&state_file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        // files exported for sharing in an earlier run aren't needed any more,
        // nor sharp copies from before pictures were turned upright
        let _ = fs::remove_dir_all(data_dir().join("share"));
        let _ = fs::remove_dir_all(data_dir().join("sharp"));
        let app = Arc::new(App::bare(src, shell, new_key(), Arc::new(std::sync::OnceLock::new()), state_file, state, None, None));
        // a week-old undo, or one left half-made by a crash, is dropped
        let _ = undo_batch();
        let _ = fs::remove_dir_all(data_dir().join("undo-new"));
        // the asset list cached on disk: the library shows at once, then refreshes
        if app.src.authorization().allowed() {
            if let Some(cached) = fs::read(app.cache_file()).ok().and_then(|b| serde_json::from_slice::<Vec<Asset>>(&b).ok()) {
                app.set_assets(cached, false);
            }
        }
        let weak = Arc::downgrade(&app);
        app.src.on_change(Box::new(move || {
            if let Some(a) = weak.upgrade() {
                a.refresh();
            }
        }));
        app.refresh();
        app
    }

    /// The App for a card just opened: the same key and window, its own
    /// marks and settings (all photos, not only clusters, to start with).
    fn open_card(self: &Arc<Self>, src: Arc<CardSource>) -> Arc<App> {
        let state_file = data_dir().join("card").join("state.json");
        let state: State = fs::read(&state_file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| State {
            settings: Settings { clusters_only: false, ..Default::default() },
            ..Default::default()
        });
        let app = Arc::new(App::bare(src.clone(), self.shell, self.key.clone(), self.window.clone(), state_file, state, Some(src), Some(self.src.clone())));
        let weak = Arc::downgrade(&app);
        app.src.on_change(Box::new(move || {
            if let Some(a) = weak.upgrade() {
                a.refresh();
            }
        }));
        app.refresh();
        app
    }

    /// The card open now, if any.
    fn current_card(&self) -> Option<Arc<App>> {
        self.card_app.read().unwrap().clone()
    }

    fn close_card(&self) {
        if let Some(old) = self.card_app.write().unwrap().take() {
            if let Some(c) = &old.card {
                c.close();
            }
        }
    }

    fn cache_file(&self) -> PathBuf {
        data_dir().join(format!("assets-{}.json", self.src.name()))
    }

    fn save_state(&self) {
        let s = self.state.lock().unwrap();
        write_atomic(&self.state_file, &serde_json::to_vec_pretty(&*s).unwrap_or_default());
    }

    fn set_assets(&self, all: Vec<Asset>, loaded: bool) {
        let shared = self.state.lock().unwrap().settings.include_shared;
        let assets: Vec<Asset> = all.into_iter().filter(|a| !a.hidden && (shared || !a.shared)).collect();
        let mut lib = self.lib.write().unwrap();
        lib.by_id = assets.iter().enumerate().map(|(i, a)| (a.id.clone(), i)).collect();
        lib.assets = assets;
        lib.version += 1;
        lib.loaded |= loaded;
    }

    /// Fetch the asset list again (in the background). Changes that arrive
    /// meanwhile cause one more fetch afterwards, not one each.
    pub fn refresh(self: &Arc<Self>) {
        {
            let mut r = self.refresh.lock().unwrap();
            if r.0 {
                r.1 = true;
                return;
            }
            *r = (true, false);
        }
        self.lib.write().unwrap().loading = true;
        let app = self.clone();
        std::thread::spawn(move || loop {
            if app.src.authorization().allowed() {
                let t0 = std::time::Instant::now();
                let all = app.src.assets();
                let ms = t0.elapsed().as_millis() as u64;
                if app.card.is_none() {
                    println!("  read {} photos and videos in {} ms", all.len(), ms);
                    write_atomic(&app.cache_file(), &serde_json::to_vec(&all).unwrap_or_default());
                }
                app.lib.write().unwrap().fetch_ms = ms;
                app.set_assets(all, true);
            }
            let mut r = app.refresh.lock().unwrap();
            if r.1 {
                r.1 = false;
                continue;
            }
            r.0 = false;
            app.lib.write().unwrap().loading = false;
            return;
        });
    }

    /// The photo's own file, for sharing or dragging out: written once into
    /// Application Support/Uncapture/share/<id>/ (the newest 40 kept).
    fn exported(self: &Arc<Self>, id: &str) -> Option<PathBuf> {
        let dir = data_dir().join("share").join(id);
        if let Some(f) = fs::read_dir(&dir).ok().and_then(|rd| rd.flatten().map(|e| e.path()).find(|p| !p.to_string_lossy().contains(".partial"))) {
            return Some(f);
        }
        let _ = fs::create_dir_all(&dir);
        let pid = id.to_string();
        let prog = self.progress_for(&pid);
        let out = self.src.export_original(&id.to_string(), &dir, prog);
        self.progress.lock().unwrap().remove(&pid);
        if out.is_none() {
            let _ = fs::remove_dir_all(&dir);
        }
        prune_dirs(&data_dir().join("share"), 40);
        out
    }

    fn progress_for(self: &Arc<Self>, id: &str) -> Progress {
        self.progress.lock().unwrap().insert(id.to_string(), 0.0);
        let app = self.clone();
        let key = id.to_string();
        Arc::new(move |p| {
            app.progress.lock().unwrap().insert(key.clone(), p);
        })
    }

    /// A new list of photos to make sharp copies of (it replaces the last).
    fn start_sharp(self: &Arc<Self>, ids: Vec<String>) -> Value {
        let wanted: Vec<String> = {
            let lib = self.lib.read().unwrap();
            ids.into_iter().filter(|id| lib.by_id.get(id).map(|&i| lib.assets[i].kind != Kind::Video).unwrap_or(false)).take(SHARP_MAX).collect()
        };
        let mut s = self.sharp.lock().unwrap();
        s.job += 1;
        s.total = wanted.len();
        s.done = 0;
        s.failed = 0;
        s.ready.clear();
        s.queue.clear();
        for id in wanted {
            if sharp_file(&id).exists() {
                s.done += 1;
                s.ready.push(id);
            } else {
                s.queue.push_back(id);
            }
        }
        while s.workers < SHARP_WORKERS && s.workers < s.queue.len() {
            s.workers += 1;
            let app = self.clone();
            std::thread::spawn(move || app.sharp_worker());
        }
        json!({ "job": s.job, "total": s.total })
    }

    fn sharp_worker(&self) {
        let _ = fs::create_dir_all(sharp_dir());
        loop {
            let (job, id) = {
                let mut s = self.sharp.lock().unwrap();
                match s.queue.pop_front() {
                    Some(id) => (s.job, id),
                    None => {
                        s.workers -= 1;
                        let last = s.workers == 0;
                        drop(s);
                        if last {
                            prune_sharp();
                        }
                        return;
                    }
                }
            };
            let got = self.src.download(&id, SHARP_PX);
            if let Some(b) = &got {
                write_atomic(&sharp_file(&id), b);
            }
            let mut s = self.sharp.lock().unwrap();
            if s.job == job {
                if got.is_some() {
                    s.done += 1;
                    s.ready.push(id);
                } else {
                    s.failed += 1;
                }
            }
        }
    }

    /// The sharp copy of a photo at about `px`, if there is one.
    fn sharp_at(&self, id: &str, px: u32) -> Option<Arc<Vec<u8>>> {
        let key = (id.to_string(), px);
        if let Some(b) = self.sharp_sized.lock().unwrap().0.get(&key) {
            return Some(b.clone());
        }
        let bytes = fs::read(sharp_file(id)).ok()?;
        let out = Arc::new(if px < SHARP_PX * 4 / 5 { crate::resize::resize_jpeg(&bytes, px, 1).unwrap_or(bytes) } else { bytes });
        let mut c = self.sharp_sized.lock().unwrap();
        c.0.insert(key.clone(), out.clone());
        c.1.push_back(key);
        while c.1.len() > 300 {
            if let Some(old) = c.1.pop_front() {
                c.0.remove(&old);
            }
        }
        Some(out)
    }

    fn marks(&self) -> (HashSet<String>, HashSet<String>) {
        let s = self.state.lock().unwrap();
        (s.keep.iter().map(|l| short_id(l)).collect(), s.del.iter().map(|l| short_id(l)).collect())
    }

    /// Everything that would be deleted with this window, over the whole
    /// library (whatever the view's filters): clusters with their deletions.
    /// A card: the clusters with photos to rescue (kept, not rescued yet),
    /// and those photos.
    fn review(&self, window: u32) -> Vec<(Vec<usize>, Vec<usize>)> {
        if self.card.is_some() {
            let rescued: HashSet<String> = self.state.lock().unwrap().rescued.iter().map(|r| short_id(&r.local)).collect();
            let keep: HashSet<String> = self.marks().0.into_iter().filter(|id| !rescued.contains(id)).collect();
            let lib = self.lib.read().unwrap();
            let f = Filter { window, ..Default::default() };
            return cluster::build(&lib.assets, &f, &local_offset)
                .into_iter()
                .filter_map(|c| {
                    let r: Vec<usize> = c.iter().copied().filter(|&i| keep.contains(&lib.assets[i].id)).collect();
                    (!r.is_empty()).then_some((c, r))
                })
                .collect();
        }
        let (keep, del) = self.marks();
        let lib = self.lib.read().unwrap();
        let f = Filter { window, ..Default::default() };
        cluster::build(&lib.assets, &f, &local_offset)
            .into_iter()
            .filter_map(|c| {
                let d = cluster::to_delete(&lib.assets, &c, &keep, &del);
                (!d.is_empty()).then_some((c, d))
            })
            .collect()
    }

    fn delete_count(&self, window: u32) -> usize {
        self.review(window).iter().map(|(_, d)| d.len()).sum()
    }

    /// File sizes for these assets: the source's where it knows, else an
    /// estimate from the pixel count (so every total reads "about").
    fn sizes_of(&self, idx: &[usize]) -> Vec<(String, u64)> {
        let (ids, est): (Vec<String>, Vec<u64>) = {
            let lib = self.lib.read().unwrap();
            idx.iter().map(|&i| (lib.assets[i].id.clone(), lib.assets[i].bytes.unwrap_or_else(|| estimate_bytes(&lib.assets[i])))).unzip()
        };
        let missing: Vec<String> = {
            let cache = self.sizes.lock().unwrap();
            ids.iter().filter(|id| !cache.contains_key(*id)).cloned().collect()
        };
        if !missing.is_empty() {
            let got = self.src.bytes(&missing);
            let mut cache = self.sizes.lock().unwrap();
            for (id, b) in missing.into_iter().zip(got) {
                cache.insert(id, b);
            }
        }
        let cache = self.sizes.lock().unwrap();
        ids.into_iter().zip(est).map(|(id, e)| {
            let b = cache.get(&id).copied().flatten().unwrap_or(e);
            (id, b)
        }).collect()
    }
}

/* ------------------------------------------------------------ http plumbing */

// (a value HTTP can't carry is dropped rather than panicking: a panic aborts the app)
fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap_or_else(|_| Header::from_bytes(k.as_bytes(), &b""[..]).unwrap())
}

/// Content-Disposition for a download: an ASCII name, and the real one.
fn attachment(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect();
    let pct: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"._-".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) }).collect();
    format!("attachment; filename=\"{}\"; filename*=UTF-8''{}", ascii, pct)
}

/// Headers on every response: no sniffing types, no referrer sent on.
fn guarded(resp: Response<std::io::Cursor<Vec<u8>>>) -> Response<std::io::Cursor<Vec<u8>>> {
    resp.with_header(header("X-Content-Type-Options", "nosniff")).with_header(header("Referrer-Policy", "no-referrer"))
}

fn send_bytes(req: Request, code: u16, body: Vec<u8>, mime: &str) {
    let resp = guarded(Response::from_data(body).with_status_code(code).with_header(header("Content-Type", mime)).with_header(header("Cache-Control", "no-store")));
    let _ = req.respond(resp);
}

fn send_json(req: Request, code: u16, body: Value) {
    send_bytes(req, code, serde_json::to_vec(&body).unwrap_or_default(), "application/json");
}

fn err(req: Request, code: u16, msg: &str) {
    send_json(req, code, json!({ "error": msg }));
}

// keep the newest few folders in `dir`
fn prune_dirs(dir: &Path, keep: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut ds: Vec<(std::time::SystemTime, PathBuf)> = rd.flatten().filter(|e| e.path().is_dir()).filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    if ds.len() <= keep {
        return;
    }
    ds.sort();
    for (_, d) in &ds[..ds.len() - keep] {
        let _ = fs::remove_dir_all(d);
    }
}

// keep the newest sharp copies only
// keep the newest sharp copies only: at most SHARP_KEEP, at most SHARP_BYTES
fn prune_sharp() {
    let Ok(rd) = fs::read_dir(sharp_dir()) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> =
        rd.flatten().filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.metadata().ok()?.len(), e.path()))).collect();
    files.sort_by(|a, b| b.0.cmp(&a.0)); // newest first
    let mut total = 0;
    for (i, (_, len, f)) in files.iter().enumerate() {
        total += len;
        if i >= SHARP_KEEP || total > SHARP_BYTES {
            let _ = fs::remove_file(f);
        }
    }
}

fn read_json(req: &mut Request) -> Value {
    let mut buf = Vec::new();
    let _ = req.as_reader().take(20_000_001).read_to_end(&mut buf);
    if buf.len() > 20_000_000 {
        return Value::Null;
    }
    serde_json::from_slice(&buf).unwrap_or(Value::Null)
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                Ok(v) => {
                    out.push(v);
                    i += 2;
                }
                Err(_) => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn split_url(url: &str) -> (String, HashMap<String, String>) {
    let (path, q) = url.split_once('?').unwrap_or((url, ""));
    let mut params = HashMap::new();
    for kv in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        params.insert(pct_decode(k), pct_decode(v));
    }
    (pct_decode(path), params)
}

fn get_header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str())
}

fn flag(params: &HashMap<String, String>, k: &str) -> bool {
    params.get(k).map(|v| v == "1" || v == "true").unwrap_or(false)
}

fn ids_of(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/* ------------------------------------------------------------ server */

pub fn start(app: Arc<App>, port: u16) -> io::Result<u16> {
    let server = tiny_http::Server::http(("127.0.0.1", port))
        .or_else(|_| tiny_http::Server::http(("127.0.0.1", 0)))
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let port = server.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let app = app.clone();
            std::thread::spawn(move || handle(app, req));
        }
    });
    Ok(port)
}

fn handle(app: Arc<App>, req: Request) {
    // Only requests addressed to this machine (blocks DNS rebinding).
    let host = get_header(&req, "Host").unwrap_or("").split(':').next().unwrap_or("").to_string();
    if host != "127.0.0.1" && host != "localhost" {
        return err(req, 403, "forbidden host");
    }
    let (path, params) = split_url(req.url());
    let port = get_header(&req, "Host").and_then(|h| h.rsplit_once(':')).map(|(_, p)| p.to_string()).unwrap_or_default();
    let cookie_name = format!("uncapture_{}", port);
    if path.starts_with("/api/") {
        // Only Uncapture's own page may use the API.
        // 1. Browsers say where a request comes from: only this page itself.
        if let Some(site) = get_header(&req, "Sec-Fetch-Site") {
            if site != "same-origin" && site != "none" {
                return err(req, 403, "forbidden: not from Uncapture's page");
            }
        }
        // 2. The launch's key, as the page's cookie or a header: other
        //    programs on this Mac don't have it.
        let has_key = cookie(&req, &cookie_name).map(|k| same_secret(k, &app.key)).unwrap_or(false)
            || get_header(&req, "X-Uncapture-Key").map(|k| same_secret(k, &app.key)).unwrap_or(false);
        if !has_key {
            return err(req, 401, "open Uncapture from its window, or the link it printed");
        }
        // 3. A page elsewhere can't send this header without a CORS preflight,
        //    which is never granted, and a foreign Origin is refused outright.
        if let Some(origin) = get_header(&req, "Origin") {
            let own = [format!("http://127.0.0.1:{}", port), format!("http://localhost:{}", port)];
            if !own.iter().any(|o| o == origin) {
                return err(req, 403, "forbidden origin");
            }
        }
        if *req.method() != Method::Get && get_header(&req, "X-Uncapture") != Some("1") {
            return err(req, 403, "missing X-Uncapture header");
        }
        if path.starts_with("/api/card/") {
            return card_api(&app, req, &path);
        }
        // a card open: the API is the card's
        let target = app.current_card().unwrap_or(app);
        api(&target, req, &path, &params);
    } else {
        // the page, opened with the launch's key: it gets the key as a cookie
        // (HttpOnly: the page's scripts never see it)
        let cookie = (path == "/" && params.get("key").map(|k| same_secret(k, &app.key)).unwrap_or(false))
            .then(|| format!("{}={}; Path=/; HttpOnly; SameSite=Strict", cookie_name, app.key));
        serve_static(req, &path, cookie);
    }
}

fn cookie<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    get_header(req, "Cookie")?.split(';').filter_map(|kv| kv.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
}

// The page's own rules: its scripts, styles and pictures, nothing else.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; media-src 'self' blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn serve_static(req: Request, path: &str, cookie: Option<String>) {
    let rel = if path == "/" { "index.html" } else { path.trim_start_matches('/') };
    if rel.contains("..") {
        return err(req, 403, "forbidden");
    }
    match WEB.get_file(rel) {
        Some(f) => {
            let mime = match Path::new(rel).extension().and_then(|e| e.to_str()).unwrap_or("") {
                "html" => "text/html; charset=utf-8",
                "js" => "text/javascript; charset=utf-8",
                "css" => "text/css; charset=utf-8",
                "svg" => "image/svg+xml",
                "png" => "image/png",
                _ => "application/octet-stream",
            };
            let mut resp = guarded(Response::from_data(f.contents().to_vec()).with_header(header("Content-Type", mime)).with_header(header("Cache-Control", "no-cache")));
            if mime.starts_with("text/html") {
                resp = resp.with_header(header("Content-Security-Policy", CSP));
            }
            if let Some(c) = cookie {
                resp = resp.with_header(header("Set-Cookie", &c));
            }
            let _ = req.respond(resp);
        }
        None => err(req, 404, "not found"),
    }
}

fn state_json(app: &App) -> Value {
    let s = app.state.lock().unwrap();
    let lib = app.lib.read().unwrap();
    let on_card = app.card.is_some();
    json!({
        "card": app.card.as_ref().map(|c| c.status()),
        "rescued": s.rescued.iter().map(|r| short_id(&r.local)).collect::<Vec<_>>(),
        "photosAuth": app.photos.as_ref().map(|p| p.authorization()),
        "source": app.src.name(),
        "auth": app.src.authorization(),
        "shell": app.shell,
        "platform": std::env::consts::OS.replace("macos", "darwin"),
        "settings": s.settings,
        "dailyDone": s.daily_done,
        "dailyLog": s.daily_log,
        "deletions": s.deletions,
        "today": fmt_day(today()),
        "firstDeleteSeen": s.first_delete_seen,
        "undo": if on_card { Value::Null } else { undo_json(&undo_batch()) },
        "hidden": s.hidden.iter().map(|h| json!({ "id": short_id(&h.local), "at": h.at })).collect::<Vec<_>>(),
        "windows": cluster::WINDOWS,
        "library": { "version": lib.version, "count": lib.assets.len(), "loading": lib.loading, "loaded": lib.loaded, "fetchMs": lib.fetch_ms },
        "marks": {
            "keep": s.keep.iter().map(|l| short_id(l)).collect::<Vec<_>>(),
            "del": s.del.iter().map(|l| short_id(l)).collect::<Vec<_>>(),
        },
    })
}

/// Every asset, compact: [id, time, tz, kind, width, height, duration, flags
/// (, latitude, longitude)].
/// Indices into this list (same `version`) are what /api/library returns.
fn assets_json(lib: &Lib) -> Vec<u8> {
    let mut s = String::with_capacity(lib.assets.len() * 64 + 64);
    let _ = write!(s, "{{\"version\":{},\"assets\":[", lib.version);
    for (i, a) in lib.assets.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let kind = match a.kind {
            Kind::Photo => 0,
            Kind::Video => 1,
            Kind::Live => 2,
        };
        let mut flags = 0u32;
        if a.favorite {
            flags |= 1;
        }
        if a.subtypes & SCREENSHOT != 0 {
            flags |= 2;
        }
        if a.burst_id.is_some() {
            flags |= 4;
        }
        if a.shared {
            flags |= 8;
        }
        // a card's: RAW, RAW+JPEG, no date, broken off
        flags |= a.subtypes & (RAW | RAW_PAIR | UNDATED | PARTIAL);
        let tz = a.tz.map(|t| t.to_string()).unwrap_or_else(|| "null".into());
        let _ = write!(s, "[\"{}\",{},{},{},{},{},{},{}", a.id, a.created, tz, kind, a.width, a.height, (a.duration * 10.0).round() / 10.0, flags);
        match a.location {
            Some((la, lo)) => {
                let _ = write!(s, ",{:.5},{:.5}]", la, lo);
            }
            None => s.push(']'),
        }
    }
    s.push_str("]}");
    s.into_bytes()
}

fn filter_from(params: &HashMap<String, String>, st: &Settings) -> Filter {
    let window = params.get("window").and_then(|w| w.parse().ok()).map(cluster::snap_window).unwrap_or(st.window);
    let daily = params.get("onThisDay").map(|v| v == "1").unwrap_or(st.daily);
    // the day of the year to clean up ("MM-DD"): today unless one is chosen
    let t = today();
    let day = params.get("day").and_then(|d| cluster::parse_md(d)).map(|(m, d)| (t.0, m, d)).unwrap_or(t);
    Filter {
        window,
        clusters_only: params.get("clustersOnly").map(|v| v == "1").unwrap_or(st.clusters_only),
        videos_only: params.get("videosOnly").map(|v| v == "1").unwrap_or(st.videos_only),
        screenshots_only: params.get("screenshotsOnly").map(|v| v == "1").unwrap_or(st.screenshots_only),
        on_this_day: daily.then_some(day),
        from: params.get("from").and_then(|s| parse_day(s)),
        to: params.get("to").and_then(|s| parse_day(s)),
    }
}

fn api(app: &Arc<App>, mut req: Request, path: &str, params: &HashMap<String, String>) {
    let method = req.method().clone();
    let get = method == Method::Get;
    let post = method == Method::Post;
    let put = method == Method::Put;

    if get {
        if path == "/api/thumbs" {
            let px = params.get("px").and_then(|v| v.parse().ok()).unwrap_or(320u32).clamp(64, 1024);
            let ids: Vec<String> = params.get("ids").map(|s| s.split(',').take(200).map(String::from).collect()).unwrap_or_default();
            return serve_thumbs(app, req, &ids, px);
        }
        if let Some(id) = path.strip_prefix("/api/img/") {
            let id = id.to_string();
            if !app.lib.read().unwrap().by_id.contains_key(&id) {
                return err(req, 404, "not found");
            }
            let full = flag(params, "full");
            let px = params.get("px").and_then(|v| v.parse().ok()).map(|p: u32| p.clamp(64, 8192));
            let bytes = if full {
                app.progress.lock().unwrap().insert(id.clone(), 0.0);
                let a = app.clone();
                let pid = id.clone();
                let out = app.src.image(&id, None, Arc::new(move |p| {
                    a.progress.lock().unwrap().insert(pid.clone(), p);
                }));
                app.progress.lock().unwrap().remove(&id);
                out
            } else {
                let px = px.unwrap_or(1600);
                // a sharp copy downloaded for daily cleanup, else what's on the Mac
                app.sharp_at(&id, px).map(|b| b.to_vec()).or_else(|| app.src.image(&id, Some(px), Arc::new(|_| {})))
            };
            return match bytes {
                Some(b) => {
                    let resp = Response::from_data(b).with_header(header("Content-Type", "image/jpeg")).with_header(header("Cache-Control", "private, max-age=3600"));
                    let _ = req.respond(resp);
                }
                None => err(req, 404, "not available"),
            };
        }
        if let Some(id) = path.strip_prefix("/api/video/") {
            let id = id.to_string();
            if !app.lib.read().unwrap().by_id.contains_key(&id) {
                return err(req, 404, "not found");
            }
            app.progress.lock().unwrap().insert(id.clone(), 0.0);
            let a = app.clone();
            let pid = id.clone();
            let file = app.src.video_file(&id, Arc::new(move |p| {
                a.progress.lock().unwrap().insert(pid.clone(), p);
            }));
            app.progress.lock().unwrap().remove(&id);
            return match file {
                Some(f) => serve_video(req, &f),
                None => err(req, 404, "not available"),
            };
        }
        if let Some(id) = path.strip_prefix("/api/original/") {
            // the photo's own file, to save (the browser's stand-in for Share)
            let id = id.to_string();
            if !app.lib.read().unwrap().by_id.contains_key(&id) {
                return err(req, 404, "not found");
            }
            return match app.exported(&id) {
                Some(f) => {
                    let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                    let mime = match ext.as_str() {
                        "jpg" | "jpeg" => "image/jpeg",
                        "heic" => "image/heic",
                        "png" => "image/png",
                        "mov" => "video/quicktime",
                        "mp4" | "m4v" => "video/mp4",
                        _ => "application/octet-stream",
                    };
                    match File::open(&f) {
                        Ok(file) => {
                            let len = file.metadata().map(|m| m.len() as usize).ok();
                            let headers = vec![header("Content-Type", mime), header("Content-Disposition", &attachment(&name)), header("X-Content-Type-Options", "nosniff")];
                            let _ = req.respond(Response::new(StatusCode(200), headers, file, len, None));
                        }
                        Err(_) => err(req, 404, "not available"),
                    }
                }
                None => err(req, 404, "not available"),
            };
        }
        if let Some(id) = path.strip_prefix("/api/progress/") {
            let p = app.progress.lock().unwrap().get(id).copied();
            return send_json(req, 200, json!({ "downloading": p.is_some(), "progress": p.unwrap_or(1.0) }));
        }
    }

    if app.card.is_some()
        && post
        && matches!(path, "/api/delete" | "/api/undo" | "/api/hide" | "/api/unhide" | "/api/favorite" | "/api/sharp" | "/api/daily-done" | "/api/authorize")
    {
        return err(req, 400, "that's for the Photos library: nothing on the card changes");
    }

    match (path, get, post, put) {
        ("/api/state", true, _, _) => send_json(req, 200, state_json(app)),
        ("/api/rescue", true, _, _) => {
            let (done, of) = *app.rescuing.lock().unwrap();
            send_json(req, 200, json!({ "rescuing": [done, of] }))
        }
        ("/api/rescue", _, true, _) => {
            let Some(card) = app.card.clone() else { return err(req, 400, "no card is open") };
            let body = read_json(&mut req);
            let window = body["window"].as_u64().map(|w| cluster::snap_window(w as u32)).unwrap_or(app.state.lock().unwrap().settings.window);
            let to_photos = body["to"].as_str() == Some("photos");
            let wanted: HashSet<String> = ids_of(&body["ids"]).into_iter().collect();
            // only what Review shows: kept, not rescued yet (re-derived here)
            let targets: Vec<(String, String, usize)> = {
                let groups = app.review(window);
                let lib = app.lib.read().unwrap();
                groups.iter().flat_map(|(_, r)| r.iter().map(|&i| (lib.assets[i].id.clone(), lib.assets[i].local_id.clone(), i))).filter(|(id, _, _)| wanted.contains(id)).collect()
            };
            let photos = app.photos.clone();
            if to_photos && !photos.as_ref().map(|p| p.authorization().allowed()).unwrap_or(false) {
                return err(req, 400, "Uncapture isn't allowed to add to Photos yet: allow it on the Photos side first, or save to a folder");
            }
            let dir = if to_photos { data_dir().join("card").join("import") } else { rescue_dir(&card.info.name) };
            let sizes: HashMap<String, u64> = app.sizes_of(&targets.iter().map(|t| t.2).collect::<Vec<_>>()).into_iter().collect();
            let _one = app.undo_lock.lock().unwrap();
            let n = targets.len();
            *app.rescuing.lock().unwrap() = (0, n);
            let (mut done, mut bytes, mut error) = (Vec::new(), 0u64, None);
            for (k, (id, local, _)) in targets.iter().enumerate() {
                let r = if to_photos {
                    let tmp = dir.join(id);
                    let _ = fs::remove_dir_all(&tmp);
                    let r = card.for_photos(id, &tmp).and_then(|kept| photos.as_ref().ok_or_else(|| "no Photos library".to_string())?.restore(&tmp, &kept)).map(|_| ());
                    let _ = fs::remove_dir_all(&tmp);
                    r
                } else {
                    card.write_files(id, &dir, true).map(|_| ())
                };
                match r {
                    Ok(()) => {
                        done.push(local.clone());
                        bytes += sizes.get(id).copied().unwrap_or(0);
                    }
                    Err(e) => error = Some(e),
                }
                *app.rescuing.lock().unwrap() = (k + 1, n);
            }
            *app.rescuing.lock().unwrap() = (0, 0);
            {
                let mut s = app.state.lock().unwrap();
                s.keep.retain(|l| !done.contains(l));
                s.rescued.retain(|r| !done.contains(&r.local));
                let at = unix_now();
                s.rescued.extend(done.iter().map(|l| Rescued { local: l.clone(), to: if to_photos { "photos" } else { "folder" }.into(), at }));
            }
            app.save_state();
            if !to_photos && !done.is_empty() {
                *app.last_rescue.lock().unwrap() = Some(dir.clone());
            }
            let shown = dir.strip_prefix(home()).map(|p| format!("~/{}", p.display())).unwrap_or_else(|_| dir.display().to_string());
            send_json(
                req,
                200,
                json!({
                    "rescued": done.len(), "failed": n - done.len(), "error": error, "bytes": bytes,
                    "to": if to_photos { "photos" } else { "folder" }, "folder": if to_photos { Value::Null } else { json!(shown) },
                    "toDelete": app.delete_count(window),
                }),
            )
        }
        ("/api/authorize", _, true, _) => {
            let before = app.src.authorization();
            let auth = app.src.request_authorization();
            if auth.allowed() && !before.allowed() {
                app.refresh();
            }
            send_json(req, 200, json!({ "auth": auth }))
        }
        ("/api/assets", true, _, _) => {
            let body = assets_json(&app.lib.read().unwrap());
            send_bytes(req, 200, body, "application/json")
        }
        ("/api/library", true, _, _) => {
            let f = filter_from(params, &app.state.lock().unwrap().settings);
            let lib = app.lib.read().unwrap();
            let t0 = std::time::Instant::now();
            let cs = cluster::build(&lib.assets, &f, &local_offset);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let photos: usize = cs.iter().map(|c| c.len()).sum();
            // daily cleanup: clusters per year, for the header
            let mut years: Vec<(i32, usize)> = Vec::new();
            if f.on_this_day.is_some() {
                for c in &cs {
                    let y = cluster::local_day(&lib.assets[c[0]], &local_offset).0;
                    match years.last_mut() {
                        Some(last) if last.0 == y => last.1 += 1,
                        _ => years.push((y, 1)),
                    }
                }
            }
            let version = lib.version;
            drop(lib);
            let to_delete = app.delete_count(f.window);
            send_json(
                req,
                200,
                json!({
                    "version": version, "window": f.window, "clusters": cs, "photos": photos,
                    "years": years, "today": fmt_day(today()), "ms": (ms * 10.0).round() / 10.0,
                    "toDelete": to_delete,
                }),
            )
        }
        ("/api/review", true, _, _) => {
            let window = params.get("window").and_then(|w| w.parse().ok()).map(cluster::snap_window).unwrap_or(app.state.lock().unwrap().settings.window);
            let groups = app.review(window);
            let all: Vec<usize> = groups.iter().flat_map(|(_, d)| d.iter().copied()).collect();
            let sizes = app.sizes_of(&all);
            let bytes: u64 = sizes.iter().map(|(_, b)| b).sum();
            let sizes: serde_json::Map<String, Value> = sizes.into_iter().map(|(id, b)| (id, json!(b))).collect();
            let lib = app.lib.read().unwrap();
            let id = |i: &usize| lib.assets[*i].id.clone();
            let favorites = all.iter().filter(|&&i| lib.assets[i].favorite).count();
            let clusters: Vec<Value> = groups.iter().map(|(c, d)| json!({ "ids": c.iter().map(id).collect::<Vec<_>>(), "del": d.iter().map(id).collect::<Vec<_>>() })).collect();
            send_json(req, 200, json!({ "window": window, "version": lib.version, "clusters": clusters, "count": all.len(), "bytes": bytes, "sizes": sizes, "favorites": favorites }))
        }
        ("/api/marks", _, _, true) => {
            let body = read_json(&mut req);
            {
                let lib = app.lib.read().unwrap();
                let to_local = |ids: Vec<String>| -> Vec<String> { ids.iter().filter_map(|id| lib.by_id.get(id)).map(|&i| lib.assets[i].local_id.clone()).collect() };
                let keep = to_local(ids_of(&body["keep"]));
                let del = to_local(ids_of(&body["del"]));
                let mut s = app.state.lock().unwrap();
                // marks on photos not in the library right now stay as they were
                let known = |l: &String| lib.by_id.contains_key(&short_id(l));
                let mut nk: Vec<String> = s.keep.iter().filter(|l| !known(l)).cloned().collect();
                let mut nd: Vec<String> = s.del.iter().filter(|l| !known(l)).cloned().collect();
                nk.extend(keep);
                nd.extend(del);
                s.keep = nk;
                s.del = nd;
            }
            app.save_state();
            let window = body["window"].as_u64().map(|w| cluster::snap_window(w as u32)).unwrap_or(app.state.lock().unwrap().settings.window);
            send_json(req, 200, json!({ "toDelete": app.delete_count(window) }))
        }
        ("/api/settings", _, _, true) => {
            let body = read_json(&mut req);
            let shared_changed;
            {
                let mut s = app.state.lock().unwrap();
                let before = s.settings.include_shared;
                let mut cur = serde_json::to_value(&s.settings).unwrap_or(Value::Null);
                if let (Some(c), Some(b)) = (cur.as_object_mut(), body.as_object()) {
                    for (k, v) in b {
                        c.insert(k.clone(), v.clone());
                    }
                }
                if let Ok(mut st) = serde_json::from_value::<Settings>(cur) {
                    st.window = cluster::snap_window(st.window);
                    s.settings = st;
                }
                shared_changed = before != s.settings.include_shared;
            }
            app.save_state();
            if shared_changed {
                app.refresh();
            }
            let st = app.state.lock().unwrap().settings.clone();
            send_json(req, 200, json!({ "settings": st }))
        }
        ("/api/daily-done", _, true, _) => {
            let d = fmt_day(today());
            app.state.lock().unwrap().daily_done = Some(d.clone());
            app.save_state();
            send_json(req, 200, json!({ "dailyDone": d }))
        }
        ("/api/delete", _, true, _) => {
            let body = read_json(&mut req);
            let window = body["window"].as_u64().map(|w| cluster::snap_window(w as u32)).unwrap_or(app.state.lock().unwrap().settings.window);
            let wanted: HashSet<String> = ids_of(&body["ids"]).into_iter().collect();
            // only what is both shown in Review and still marked: the server
            // re-derives the deletions rather than trusting the page
            let marked: HashSet<String> = {
                let groups = app.review(window);
                let lib = app.lib.read().unwrap();
                groups.iter().flat_map(|(_, d)| d.iter().map(|&i| lib.assets[i].id.clone())).collect()
            };
            let targets: Vec<String> = wanted.iter().filter(|id| marked.contains(*id)).cloned().collect();
            let skipped = wanted.len() - targets.len();
            if targets.is_empty() {
                return send_json(req, 200, json!({ "deleted": 0, "missing": 0, "skipped": skipped, "cancelled": false, "error": null }));
            }
            let local: HashMap<String, String> = {
                let lib = app.lib.read().unwrap();
                targets.iter().filter_map(|id| lib.by_id.get(id).map(|&i| (id.clone(), lib.assets[i].local_id.clone()))).collect()
            };
            // deleting from daily cleanup: which of these were taken on that day of the year
            let daily_day = body["day"].as_str().and_then(cluster::parse_md);
            let of_day: HashSet<String> = match daily_day {
                Some(md) => {
                    let lib = app.lib.read().unwrap();
                    let year = today().0;
                    targets
                        .iter()
                        .filter(|id| lib.by_id.get(*id).map(|&i| cluster::same_day_of_year(cluster::local_day(&lib.assets[i], &local_offset), md, year)).unwrap_or(false))
                        .cloned()
                        .collect()
                }
                None => HashSet::new(),
            };
            // the space they take, measured before they go
            let sizes: HashMap<String, u64> = {
                let idx: Vec<usize> = {
                    let lib = app.lib.read().unwrap();
                    targets.iter().filter_map(|id| lib.by_id.get(id).copied()).collect()
                };
                app.sizes_of(&idx).into_iter().collect()
            };
            let _one = app.undo_lock.lock().unwrap();
            // copies for undo first (up to UNDO_BYTES): they become the undo
            // batch only if the delete happens
            let staging = data_dir().join("undo-new");
            let _ = fs::remove_dir_all(&staging);
            let mut kept: Vec<UndoPhoto> = Vec::new();
            if body["undo"].as_bool().unwrap_or(true) {
                let mut total = 0u64;
                *app.undo_copying.lock().unwrap() = (0, targets.len());
                for (k, id) in targets.iter().enumerate() {
                    let size = sizes.get(id).copied().unwrap_or(0);
                    let dir = staging.join(id);
                    let copy = if total + size <= UNDO_BYTES { app.src.keep_copy(id, &dir) } else { None };
                    match copy.and_then(|c| serde_json::to_vec(&c).ok()) {
                        Some(meta) if write_atomic(&dir.join("kept.json"), &meta) => {
                            total += size;
                            kept.push(UndoPhoto { id: id.clone(), bytes: size, of_day: of_day.contains(id) });
                        }
                        _ => {
                            let _ = fs::remove_dir_all(&dir);
                        }
                    }
                    *app.undo_copying.lock().unwrap() = (k + 1, targets.len());
                }
            }
            *app.undo_copying.lock().unwrap() = (0, 0);
            // macOS shows its own confirmation here; this waits for the answer
            let out = app.src.delete(&targets);
            let bytes: u64 = out.deleted.iter().filter_map(|id| sizes.get(id)).sum();
            if !out.deleted.is_empty() || !out.missing.is_empty() {
                let gone: HashSet<&String> = out.deleted.iter().chain(out.missing.iter()).filter_map(|id| local.get(id)).collect();
                let mut s = app.state.lock().unwrap();
                s.keep.retain(|l| !gone.contains(l));
                s.del.retain(|l| !gone.contains(l));
                s.first_delete_seen = true;
                let n = out.deleted.iter().filter(|id| of_day.contains(*id)).count();
                let mut day_entry = None;
                if let (Some((m, d)), true) = (daily_day, n > 0) {
                    let log = s.daily_log.entry(format!("{:02}-{:02}", m, d)).or_default();
                    log.push(DailyEntry { date: fmt_day(today()), deleted: n });
                    day_entry = Some(log.len() - 1);
                }
                if !out.deleted.is_empty() {
                    s.deletions.push(Deletion { date: fmt_day(today()), photos: out.deleted.len(), bytes });
                    // the copies of what went are the new undo batch
                    let gone: HashSet<&String> = out.deleted.iter().collect();
                    for p in kept.iter().filter(|p| !gone.contains(&p.id)) {
                        let _ = fs::remove_dir_all(staging.join(&p.id));
                    }
                    kept.retain(|p| gone.contains(&p.id));
                    let batch = UndoBatch {
                        date: fmt_day(today()),
                        at: unix_now(),
                        not_kept: out.deleted.len() - kept.len(),
                        photos: std::mem::take(&mut kept),
                        deletion: Some(s.deletions.len() - 1),
                        day: day_entry.map(|_| daily_day.map(|(m, d)| format!("{:02}-{:02}", m, d))).flatten(),
                        day_entry,
                    };
                    let _ = fs::remove_dir_all(undo_dir());
                    if !batch.photos.is_empty() && write_atomic(&staging.join("batch.json"), &serde_json::to_vec(&batch).unwrap_or_default()) {
                        let _ = fs::rename(&staging, undo_dir());
                    }
                }
            }
            let _ = fs::remove_dir_all(&staging);
            let (all_photos, all_bytes) = {
                let s = app.state.lock().unwrap();
                (s.deletions.iter().map(|d| d.photos).sum::<usize>(), s.deletions.iter().map(|d| d.bytes).sum::<u64>())
            };
            app.save_state();
            app.refresh();
            send_json(
                req,
                200,
                json!({
                    "deleted": out.deleted.len(), "missing": out.missing.len(), "skipped": skipped, "cancelled": out.cancelled, "error": out.error,
                    "bytes": bytes, "allPhotos": all_photos, "allBytes": all_bytes, "undo": undo_json(&undo_batch()),
                }),
            )
        }
        ("/api/undo", true, _, _) => {
            let (done, of) = *app.undo_copying.lock().unwrap();
            send_json(req, 200, json!({ "undo": undo_json(&undo_batch()), "copying": [done, of] }))
        }
        ("/api/undo", _, true, _) => {
            // the last delete's photos, added back from Uncapture's copies
            let _one = app.undo_lock.lock().unwrap();
            let Some(mut batch) = undo_batch() else { return err(req, 404, "nothing to undo") };
            let (mut restored, mut bytes, mut of_day) = (0usize, 0u64, 0usize);
            let mut left = Vec::new();
            let mut error = None;
            let mut back: Vec<String> = Vec::new();
            for p in std::mem::take(&mut batch.photos) {
                let dir = undo_dir().join(&p.id);
                let kept: Option<Kept> = fs::read(dir.join("kept.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
                match kept.ok_or_else(|| "the copy is missing".to_string()).and_then(|k| app.src.restore(&dir, &k)) {
                    Ok(local) => {
                        back.push(local);
                        restored += 1;
                        bytes += p.bytes;
                        of_day += p.of_day as usize;
                        let _ = fs::remove_dir_all(&dir);
                    }
                    Err(e) => {
                        error = Some(e);
                        left.push(p);
                    }
                }
            }
            // what came back no longer counts as cleared; it's marked to keep
            // (beside its cluster's keeper it would be marked to go again)
            {
                let mut s = app.state.lock().unwrap();
                for l in back.into_iter().filter(|l| !l.is_empty()) {
                    s.del.retain(|d| d != &l);
                    if !s.keep.contains(&l) {
                        s.keep.push(l);
                    }
                }
                if let Some(d) = batch.deletion.and_then(|i| s.deletions.get_mut(i)) {
                    d.photos = d.photos.saturating_sub(restored);
                    d.bytes = d.bytes.saturating_sub(bytes);
                }
                if let (Some(day), Some(i)) = (&batch.day, batch.day_entry) {
                    if let Some(e) = s.daily_log.get_mut(day).and_then(|l| l.get_mut(i)) {
                        e.deleted = e.deleted.saturating_sub(of_day);
                    }
                }
                if left.is_empty() {
                    s.deletions.retain(|d| d.photos > 0);
                    for l in s.daily_log.values_mut() {
                        l.retain(|e| e.deleted > 0);
                    }
                    s.daily_log.retain(|_, l| !l.is_empty());
                }
            }
            batch.photos = left;
            if batch.photos.is_empty() {
                let _ = fs::remove_dir_all(undo_dir());
            } else {
                write_atomic(&undo_dir().join("batch.json"), &serde_json::to_vec(&batch).unwrap_or_default());
            }
            let (all_photos, all_bytes) = {
                let s = app.state.lock().unwrap();
                (s.deletions.iter().map(|d| d.photos).sum::<usize>(), s.deletions.iter().map(|d| d.bytes).sum::<u64>())
            };
            app.save_state();
            app.refresh();
            send_json(
                req,
                200,
                json!({ "restored": restored, "failed": batch.photos.len(), "error": error, "bytes": bytes, "allPhotos": all_photos, "allBytes": all_bytes, "undo": undo_json(&undo_batch()) }),
            )
        }
        ("/api/hide", _, true, _) => {
            // H: hidden in Photos at once, and out of the clusters at once
            // (the library is read again in the background)
            let body = read_json(&mut req);
            let local: Vec<(String, String)> = {
                let lib = app.lib.read().unwrap();
                ids_of(&body["ids"]).into_iter().filter_map(|id| lib.by_id.get(&id).map(|&i| (id, lib.assets[i].local_id.clone()))).collect()
            };
            if local.is_empty() {
                return err(req, 404, "not found");
            }
            let locals: Vec<String> = local.iter().map(|(_, l)| l.clone()).collect();
            if let Err(e) = app.src.set_hidden(&locals, true) {
                return err(req, 500, &e);
            }
            {
                let mut lib = app.lib.write().unwrap();
                for (id, _) in &local {
                    if let Some(&i) = lib.by_id.get(id) {
                        lib.assets[i].hidden = true;
                    }
                }
            }
            {
                let mut s = app.state.lock().unwrap();
                s.hidden.retain(|h| !locals.contains(&h.local));
                s.hidden.extend(locals.iter().map(|l| Hidden { local: l.clone(), at: unix_now() }));
            }
            app.save_state();
            app.refresh();
            let window = app.state.lock().unwrap().settings.window;
            send_json(req, 200, json!({ "hidden": local.len(), "toDelete": app.delete_count(window) }))
        }
        ("/api/unhide", _, true, _) => {
            // B after H: photos Uncapture hid (these ids, else the last one),
            // shown again
            let body = read_json(&mut req);
            let ids = ids_of(&body["ids"]);
            let locals: Vec<String> = {
                let s = app.state.lock().unwrap();
                if ids.is_empty() {
                    s.hidden.last().map(|h| h.local.clone()).into_iter().collect()
                } else {
                    s.hidden.iter().filter(|h| ids.contains(&short_id(&h.local))).map(|h| h.local.clone()).collect()
                }
            };
            if locals.is_empty() {
                return err(req, 404, "nothing hidden to show again");
            }
            if let Err(e) = app.src.set_hidden(&locals, false) {
                return err(req, 500, &e);
            }
            app.state.lock().unwrap().hidden.retain(|h| !locals.contains(&h.local));
            app.save_state();
            app.refresh();
            send_json(req, 200, json!({ "unhidden": locals.len(), "ids": locals.iter().map(|l| short_id(l)).collect::<Vec<_>>() }))
        }
        ("/api/favorite", _, true, _) => {
            // the heart in Photos: written to the library straight away
            let body = read_json(&mut req);
            let ids: Vec<String> = ids_of(&body["ids"]).into_iter().filter(|id| app.lib.read().unwrap().by_id.contains_key(id)).collect();
            let on = body["on"].as_bool().unwrap_or(true);
            if ids.is_empty() {
                return err(req, 404, "not found");
            }
            match app.src.set_favorite(&ids, on) {
                Ok(()) => {
                    let mut lib = app.lib.write().unwrap();
                    for id in &ids {
                        if let Some(&i) = lib.by_id.get(id) {
                            lib.assets[i].favorite = on;
                        }
                    }
                    drop(lib);
                    let window = app.state.lock().unwrap().settings.window;
                    send_json(req, 200, json!({ "favorite": on, "toDelete": app.delete_count(window) }))
                }
                Err(e) => err(req, 500, &e),
            }
        }
        ("/api/place", true, _, _) => {
            // a place name for a geotag, rounded to ~1 km and kept on disk, so
            // each spot is asked about once
            let (Some(lat), Some(lon)) = (params.get("lat").and_then(|v| v.parse::<f64>().ok()), params.get("lon").and_then(|v| v.parse::<f64>().ok())) else {
                return err(req, 400, "lat and lon");
            };
            if !lat.is_finite() || !lon.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
                return err(req, 400, "not a place on Earth");
            }
            let key = format!("{:.2},{:.2}", lat, lon);
            let file = data_dir().join("places.json");
            let mut cache: serde_json::Map<String, Value> = fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            if let Some(v) = cache.get(&key) {
                return send_json(req, 200, json!({ "place": v }));
            }
            let (rl, ro): (f64, f64) = (key.split(',').next().unwrap().parse().unwrap_or(lat), key.split(',').nth(1).unwrap().parse().unwrap_or(lon));
            let place = app.src.place(rl, ro);
            if let Some(p) = &place {
                cache.insert(key, json!(p));
                write_atomic(&file, &serde_json::to_vec(&cache).unwrap_or_default());
            }
            send_json(req, 200, json!({ "place": place }))
        }
        ("/api/share", _, true, _) | ("/api/drag", _, true, _) => {
            // Share: the system share sheet beside the photo. Drag: the photo's
            // file dragged out of the window. Both need the app window; in a
            // browser, Share is a download and drag isn't offered.
            let body = read_json(&mut req);
            let id = body["id"].as_str().unwrap_or("").to_string();
            if !app.lib.read().unwrap().by_id.contains_key(&id) {
                return err(req, 404, "not found");
            }
            let share = path == "/api/share";
            let Some(win) = app.window.get() else {
                return send_json(req, 200, if share { json!({ "download": format!("/api/original/{}", id) }) } else { json!({ "unavailable": true }) });
            };
            let Some(file) = app.exported(&id) else { return err(req, 404, "Photos couldn't give this one's file") };
            let mut cmd = json!({ "path": file.to_string_lossy(), "x": body["x"], "y": body["y"] });
            if !share {
                // the picture under the cursor while dragging: the thumbnail
                let thumb = data_dir().join("share").join(format!("{}.drag.jpg", id));
                if !thumb.exists() {
                    if let Some(t) = app.src.thumbnail(&id, 256) {
                        let _ = fs::write(&thumb, t);
                    }
                }
                cmd["icon"] = json!(thumb.to_string_lossy());
            }
            let out = win(if share { "share" } else { "drag" }, &cmd);
            send_json(req, 200, out)
        }
        ("/api/sharp", _, true, _) => {
            let body = read_json(&mut req);
            send_json(req, 200, app.start_sharp(ids_of(&body["ids"])))
        }
        ("/api/sharp", true, _, _) => {
            let s = app.sharp.lock().unwrap();
            send_json(req, 200, json!({ "job": s.job, "total": s.total, "done": s.done, "failed": s.failed, "ready": s.ready, "running": !s.queue.is_empty() || s.workers > 0 }))
        }
        ("/api/first-delete-seen", _, true, _) => {
            app.state.lock().unwrap().first_delete_seen = true;
            app.save_state();
            send_json(req, 200, json!({}))
        }
        ("/api/preheat", _, true, _) => {
            let px = params.get("px").and_then(|v| v.parse().ok()).unwrap_or(1600u32).clamp(64, 4096);
            let ids: Vec<String> = params.get("ids").map(|s| s.split(',').take(100).map(String::from).collect()).unwrap_or_default();
            let a = app.clone();
            std::thread::spawn(move || a.src.preheat(&ids, px));
            send_json(req, 200, json!({}))
        }
        ("/api/open", _, true, _) => {
            let body = read_json(&mut req);
            match body["what"].as_str() {
                Some("privacy") => open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_Photos"),
                Some("photos") => open_app("Photos"),
                // the folder the last rescue went to, in the Finder
                Some("rescued") => match app.last_rescue.lock().unwrap().clone() {
                    Some(d) => open_url(&d.to_string_lossy()),
                    None => return err(req, 404, "nothing rescued to a folder yet"),
                },
                _ => return err(req, 400, "unknown"),
            }
            send_json(req, 200, json!({}))
        }
        ("/api/window", _, true, _) => {
            let body = read_json(&mut req);
            // the page asks only about full screen; share and drag (which carry a
            // file path) go through /api/share and /api/drag, never from here
            let cmd = body["cmd"].as_str().unwrap_or("");
            if cmd != "fullscreen" && cmd != "state" {
                return err(req, 400, "unknown");
            }
            let out = match app.window.get() {
                Some(w) => w(cmd, &body),
                None => json!({}),
            };
            send_json(req, 200, out)
        }
        _ => err(req, 404, "not found"),
    }
}

/// Where photos rescued from a card go: ~/Pictures/Rescued/<card> <date>.
fn rescue_dir(card: &str) -> PathBuf {
    let name: String = card.chars().filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':')).take(60).collect();
    let name = name.trim().trim_start_matches('.').trim();
    let name = if name.is_empty() { "Card" } else { name };
    home().join("Pictures").join("Rescued").join(format!("{} {}", name, fmt_day(today())))
}

/// Cards: which there are, opening one (the API is then the card's), closing it.
fn card_api(root: &Arc<App>, mut req: Request, path: &str) {
    let get = *req.method() == Method::Get;
    match (path, get) {
        ("/api/card/list", true) => {
            let cards = card::list(&root.card_images.lock().unwrap());
            let open = root.current_card().and_then(|a| a.card.as_ref().map(|c| c.info.id.clone()));
            send_json(req, 200, json!({ "cards": cards, "open": open }))
        }
        ("/api/card/open", false) => {
            let body = read_json(&mut req);
            let id = body["id"].as_str().unwrap_or("").to_string();
            let _one = root.card_opening.lock().unwrap();
            let images = root.card_images.lock().unwrap().clone();
            let Some(info) = card::list(&images).into_iter().find(|c| c.id == id) else {
                return err(req, 404, "that card isn't there any more");
            };
            root.close_card();
            // (on a Mac this waits for the administrator's password)
            match card::open(&info) {
                Ok(disk) => {
                    let src = CardSource::open(info, disk, &data_dir().join("card"), Some(root.src.clone()));
                    let app = root.open_card(src);
                    *root.card_app.write().unwrap() = Some(app);
                    send_json(req, 200, json!({ "open": id }))
                }
                Err(e) => err(req, 500, &e),
            }
        }
        ("/api/card/close", false) => {
            root.close_card();
            send_json(req, 200, json!({ "open": null }))
        }
        ("/api/card/rescan", false) => match root.current_card().and_then(|a| a.card.clone()) {
            Some(c) => {
                c.rescan();
                send_json(req, 200, json!({ "card": c.status() }))
            }
            None => err(req, 400, "no card is open"),
        },
        ("/api/card/status", true) => {
            let st = root.current_card().and_then(|a| a.card.as_ref().map(|c| c.status()));
            send_json(req, 200, json!({ "card": st }))
        }
        _ => err(req, 404, "not found"),
    }
}

/// Thumbnails in one response, as Brackit's /api/thumbs: a JSON index line
/// `[[id, length], …]`, a newline, then the JPEGs back to back.
fn serve_thumbs(app: &Arc<App>, req: Request, ids: &[String], px: u32) {
    let known: Vec<String> = {
        let lib = app.lib.read().unwrap();
        ids.iter().filter(|id| lib.by_id.contains_key(*id)).cloned().collect()
    };
    let mut index = Vec::with_capacity(known.len());
    let mut body = Vec::new();
    for id in &known {
        if let Some(jpg) = app.src.thumbnail(id, px) {
            index.push(json!([id, jpg.len()]));
            body.extend_from_slice(&jpg);
        }
    }
    let mut out = serde_json::to_vec(&index).unwrap_or_default();
    out.push(b'\n');
    out.extend_from_slice(&body);
    send_bytes(req, 200, out, "application/octet-stream");
}

// Byte ranges, so <video> can seek (WebKit requires it).
fn serve_video(req: Request, file: &Path) {
    let Ok(mut f) = File::open(file) else { return err(req, 404, "not found") };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let lower = file.to_string_lossy().to_ascii_lowercase();
    let mime = if lower.ends_with(".mov") && cfg!(target_os = "macos") { "video/quicktime" } else { "video/mp4" };
    let range = get_header(&req, "Range").and_then(|r| r.strip_prefix("bytes=")).map(String::from);
    let mut headers = vec![header("Content-Type", mime), header("Accept-Ranges", "bytes")];
    let Some(r) = range else {
        let _ = req.respond(Response::new(StatusCode(200), headers, f, Some(size as usize), None));
        return;
    };
    let (a, b) = r.split_once('-').unwrap_or((&r, ""));
    let start: u64 = a.parse().unwrap_or(0);
    let end: u64 = b.parse().unwrap_or(size.saturating_sub(1)).min(size.saturating_sub(1));
    if start > end || start >= size {
        return err(req, 416, "bad range");
    }
    let _ = f.seek(SeekFrom::Start(start));
    headers.push(header("Content-Range", &format!("bytes {}-{}/{}", start, end, size)));
    let len = end - start + 1;
    let _ = req.respond(Response::new(StatusCode(206), headers, f.take(len), Some(len as usize), None));
}

pub fn open_url(u: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(u).spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(u).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd").args(["/C", "start", "", u]).spawn();
}

fn open_app(_name: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").args(["-a", _name]).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    // a name HTTP can't carry as is (it used to abort the app)
    #[test]
    fn download_names_any_language() {
        assert_eq!(attachment("B1.JPG"), "attachment; filename=\"B1.JPG\"; filename*=UTF-8''B1.JPG");
        let h = attachment("Café \"1\".jpg");
        assert_eq!(h, "attachment; filename=\"Caf_ _1_.jpg\"; filename*=UTF-8''Caf%C3%A9%20%221%22.jpg");
        assert!(Header::from_bytes(&b"Content-Disposition"[..], h.as_bytes()).is_ok());
        let _ = header("X-Bad", "line\nbreak"); // no panic
    }

    #[test]
    fn keys_are_random_and_compared_whole() {
        let (a, b) = (new_key(), new_key());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(same_secret(&a, &a.clone()));
        assert!(!same_secret(&a, &b));
        assert!(!same_secret(&a, &a[..31]));
    }
}
