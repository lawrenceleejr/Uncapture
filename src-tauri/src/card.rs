//! Rescuing photos from a memory card: Uncapture's own version of what
//! sd-rescue does with PhotoRec. The card is read once, start to end, and
//! every photo on it, deleted or not, is found by `carve`. `CardSource`
//! shows them in the same viewer as the Photos library; the ones kept are
//! copied off the card into a folder or into Photos (server.rs, /api/rescue).
//!
//! Nothing is ever written to the card. It's unmounted first, so macOS
//! doesn't write to it either, and opened read-only: on a Mac through
//! `authopen`, which asks for an administrator's password, as reading a whole
//! disk needs. A disk image (`--card FILE`, or one made with `dd`) works the
//! same way, and is what the tests use.
//!
//! What was read is kept in Application Support/Uncapture/card/<card>/:
//! the list of photos found (so a card read once opens at once, and a read
//! that was stopped goes on where it stopped) and thumbnails.

use crate::carve::{self, Pic, ReadAt};
use crate::source::*;
use chrono::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Instant;

/* ------------------------------------------------------------ the card's bytes */

const BLOCK: u64 = 1 << 20;
const CACHE_BLOCKS: usize = 96;
/// Files start on a sector: only these places are looked at.
const SECTOR: u64 = 512;

/// The card (or an image of it), read in aligned megabytes (a raw device
/// takes nothing else), the last few kept. A sector that can't be read is
/// taken as zeros and counted; after a run of them the rest of the megabyte
/// is skipped, as ddrescue does, so a failing card is still read through.
pub struct Disk {
    file: File,
    size: u64,
    sector: u64,
    cache: Mutex<(HashMap<u64, Arc<Vec<u8>>>, VecDeque<u64>)>,
    bad: AtomicU64,
}

impl Disk {
    pub fn new(file: File, size: u64, sector: u64) -> Disk {
        Disk { file, size, sector: sector.clamp(512, 1 << 16), cache: Mutex::new((HashMap::new(), VecDeque::new())), bad: AtomicU64::new(0) }
    }

    /// Bytes that couldn't be read.
    pub fn bad(&self) -> u64 {
        self.bad.load(Ordering::Relaxed)
    }

    fn pread(&self, buf: &mut [u8], off: u64) -> bool {
        use std::os::unix::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            match self.file.read_at(&mut buf[done..], off + done as u64) {
                Ok(0) => {
                    buf[done..].fill(0);
                    return true;
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        true
    }

    fn block(&self, i: u64) -> Arc<Vec<u8>> {
        if let Some(b) = self.cache.lock().unwrap().0.get(&i) {
            return b.clone();
        }
        let off = i * BLOCK;
        let len = BLOCK.min(self.size.saturating_sub(off)) as usize;
        let mut buf = vec![0u8; len];
        if !self.pread(&mut buf, off) {
            let s = self.sector as usize;
            let mut fails = 0;
            for k in (0..len).step_by(s) {
                let end = (k + s).min(len);
                if fails >= 8 || !self.pread(&mut buf[k..end], off + k as u64) {
                    buf[k..end].fill(0);
                    self.bad.fetch_add((end - k) as u64, Ordering::Relaxed);
                    fails += 1;
                } else {
                    fails = 0;
                }
            }
        }
        let b = Arc::new(buf);
        let mut c = self.cache.lock().unwrap();
        if c.0.insert(i, b.clone()).is_none() {
            c.1.push_back(i);
        }
        while c.1.len() > CACHE_BLOCKS {
            if let Some(old) = c.1.pop_front() {
                c.0.remove(&old);
            }
        }
        b
    }
}

impl ReadAt for Disk {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize {
        let mut done = 0;
        while done < buf.len() {
            let at = off + done as u64;
            if at >= self.size {
                break;
            }
            let b = self.block(at / BLOCK);
            let k = (at % BLOCK) as usize;
            if k >= b.len() {
                break;
            }
            let n = (b.len() - k).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&b[k..k + n]);
            done += n;
        }
        done
    }
    fn size(&self) -> u64 {
        self.size
    }
}

/* ------------------------------------------------------------ which cards */

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardInfo {
    /// "disk4" (macOS's name for it), or "image-0"
    pub id: String,
    /// the card's volume name, else the reader's
    pub name: String,
    /// "SD card · 64.0 GB · disk4"
    pub detail: String,
    pub size: u64,
    #[serde(skip)]
    pub path: PathBuf,
    #[serde(skip)]
    pub sector: u64,
    /// the whole disk, to unmount (devices only)
    #[serde(skip)]
    pub bsd: Option<String>,
}

pub fn fmt_size(b: u64) -> String {
    if b >= 1_000_000_000 {
        format!("{:.1} GB", b as f64 / 1e9)
    } else {
        format!("{} MB", (b as f64 / 1e6).round().max(1.0))
    }
}

/// The cards (external disks) on this Mac, and the disk images given with
/// `--card`.
pub fn list(images: &[PathBuf]) -> Vec<CardInfo> {
    let mut out = devices();
    for (i, p) in images.iter().enumerate() {
        let Ok(md) = fs::metadata(p) else { continue };
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "disk image".into());
        out.push(CardInfo { id: format!("image-{}", i), name, detail: format!("disk image · {}", fmt_size(md.len())), size: md.len(), path: p.clone(), sector: 512, bsd: None });
    }
    out
}

#[cfg(target_os = "macos")]
fn plist(args: &[&str]) -> Option<Value> {
    use std::process::{Command, Stdio};
    let out = Command::new("/usr/sbin/diskutil").args(args).output().ok()?;
    let mut conv = Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    conv.stdin.take()?.write_all(&out.stdout).ok()?;
    let o = conv.wait_with_output().ok()?;
    serde_json::from_slice(&o.stdout).ok()
}

/// a name diskutil gave, safe to pass back to it
fn bsd_name(s: &str) -> bool {
    s.len() > 4 && s.starts_with("disk") && s[4..].bytes().all(|b| b.is_ascii_digit())
}

#[cfg(target_os = "macos")]
fn devices() -> Vec<CardInfo> {
    let Some(l) = plist(&["list", "-plist", "external", "physical"]) else { return Vec::new() };
    let mut out = Vec::new();
    for d in l["AllDisksAndPartitions"].as_array().cloned().unwrap_or_default() {
        let Some(id) = d["DeviceIdentifier"].as_str().filter(|s| bsd_name(s)).map(String::from) else { continue };
        let info = plist(&["info", "-plist", &id]).unwrap_or(Value::Null);
        let size = info["TotalSize"].as_u64().or_else(|| info["Size"].as_u64()).or_else(|| d["Size"].as_u64()).unwrap_or(0);
        if size == 0 {
            continue; // a reader with no card in it
        }
        let mut vols: Vec<String> = d["Partitions"].as_array().map(|ps| ps.iter().filter_map(|p| p["VolumeName"].as_str()).map(String::from).collect()).unwrap_or_default();
        if let Some(v) = d["VolumeName"].as_str() {
            vols.insert(0, v.to_string());
        }
        let media = info["MediaName"].as_str().unwrap_or("").trim().to_string();
        let kind = match info["BusProtocol"].as_str().unwrap_or("") {
            "Secure Digital" => "SD card",
            "USB" => "USB",
            p if !p.is_empty() => p,
            _ => "disk",
        };
        let name = vols.first().cloned().filter(|v| !v.is_empty()).unwrap_or_else(|| if media.is_empty() { id.clone() } else { media.clone() });
        out.push(CardInfo {
            detail: format!("{} · {} · {}", kind, fmt_size(size), id),
            name,
            size,
            path: PathBuf::from(format!("/dev/r{}", id)),
            sector: info["DeviceBlockSize"].as_u64().unwrap_or(512),
            bsd: Some(id.clone()),
            id,
        });
    }
    out
}

#[cfg(not(target_os = "macos"))]
fn devices() -> Vec<CardInfo> {
    Vec::new()
}

/// Opens the card read-only. A device is unmounted first (macOS would write
/// to it otherwise), then opened by `authopen`, which asks for an
/// administrator's password.
pub fn open(info: &CardInfo) -> Result<Disk, String> {
    if let Some(bsd) = info.bsd.as_deref().filter(|b| bsd_name(b)) {
        unmount(bsd);
    }
    let file = match File::open(&info.path) {
        Ok(f) => f,
        Err(e) if info.bsd.is_none() => return Err(format!("couldn't open {}: {}", info.path.display(), e)),
        Err(_) => authopen(&info.path)?,
    };
    Ok(Disk::new(file, info.size, info.sector))
}

#[cfg(target_os = "macos")]
fn unmount(bsd: &str) {
    let _ = std::process::Command::new("/usr/sbin/diskutil").args(["unmountDisk", &format!("/dev/{}", bsd)]).output();
}
#[cfg(not(target_os = "macos"))]
fn unmount(_bsd: &str) {}

/// authopen opens the device as root, after the password, and hands back
/// the open file over a socket (SCM_RIGHTS): Uncapture itself never runs as
/// root.
#[cfg(target_os = "macos")]
fn authopen(path: &Path) -> Result<File, String> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};
    let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
    let mut child = Command::new("/usr/libexec/authopen")
        .arg("-stdoutpipe")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(theirs)))
        .spawn()
        .map_err(|e| format!("couldn't ask macOS for access: {}", e))?;
    let fd = recv_fd(ours.as_raw_fd());
    let _ = child.wait();
    match fd {
        Some(fd) => Ok(unsafe { File::from_raw_fd(fd) }),
        None => Err("macOS didn't open the card (the password was cancelled, or the card was taken out)".into()),
    }
}

#[cfg(target_os = "macos")]
fn recv_fd(sock: std::os::fd::RawFd) -> Option<std::os::fd::RawFd> {
    unsafe {
        let mut data = [0u8; 64];
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr() as *mut libc::c_void, iov_len: data.len() };
        let space = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        if libc::recvmsg(sock, &mut msg, 0) < 0 {
            return None;
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        if c.is_null() || (*c).cmsg_level != libc::SOL_SOCKET || (*c).cmsg_type != libc::SCM_RIGHTS {
            return None;
        }
        Some(std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const libc::c_int))
    }
}

#[cfg(not(target_os = "macos"))]
fn authopen(path: &Path) -> Result<File, String> {
    Err(format!("{} needs an administrator to read it", path.display()))
}

/* ------------------------------------------------------------ what was found */

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Found {
    pub off: u64,
    pub len: u64,
    pub ext: String,
    /// its pictures, smallest first (absolute offsets)
    pub pics: Vec<Pic>,
    pub orientation: u16,
    /// DateTimeOriginal, "YYYY:MM:DD HH:MM:SS"
    pub date: Option<String>,
    pub tz: Option<i32>,
    pub subsec: u32,
    pub gps: Option<(f64, f64)>,
    pub model: Option<String>,
    pub partial: bool,
}

impl Found {
    fn new(off: u64, c: carve::Carved) -> Found {
        Found {
            off,
            len: c.len,
            ext: c.ext.to_string(),
            pics: c.pics,
            orientation: c.exif.orientation.clamp(1, 8),
            date: c.exif.date,
            tz: c.exif.offset,
            subsec: c.exif.subsec_ms,
            gps: c.exif.gps,
            model: c.exif.model,
            partial: c.partial,
        }
    }
    fn is_jpeg(&self) -> bool {
        self.ext == "JPG"
    }
    /// capture time (ms since 1970, UTC) and its zone, from the camera's clock
    fn time(&self) -> Option<(i64, Option<i32>)> {
        let d = self.date.as_deref()?;
        let naive = chrono::NaiveDateTime::parse_from_str(d.get(..19)?, "%Y:%m:%d %H:%M:%S").ok()?;
        if !(1990..=2100).contains(&chrono::Datelike::year(&naive)) {
            return None; // a camera whose clock was never set
        }
        let ms = naive.and_utc().timestamp_millis() + self.subsec as i64;
        Some(match self.tz {
            Some(off) => (ms - off as i64 * 60_000, Some(off)),
            None => (chrono::Local.from_local_datetime(&naive).earliest().map(|t| t.timestamp_millis() + self.subsec as i64).unwrap_or(ms), None),
        })
    }
}

/// The smallest picture at least `px` on its long side, else the biggest.
fn pick(pics: &[Pic], px: u32) -> Option<Pic> {
    pics.iter().find(|p| p.w.max(p.h) >= px).or(pics.last()).copied()
}

#[derive(Serialize, Deserialize, Default)]
struct Index {
    version: u32,
    size: u64,
    /// read up to here
    read: u64,
    done: bool,
    bad: u64,
    /// when the whole card had been read (s since 1970)
    finished: Option<i64>,
    found: Vec<Found>,
}
const INDEX_VERSION: u32 = 1;

/// One photo as the viewer has it: the file it shows and every file that
/// goes with it (a RAW+JPEG pair is one photo, as in Photos).
#[derive(Clone)]
struct Item {
    show: usize,
    files: Vec<usize>,
    created: i64,
    tz: Option<i32>,
    dated: bool,
}

/* ------------------------------------------------------------ the source */

pub struct CardSource {
    pub info: CardInfo,
    disk: Arc<Disk>,
    /// this card (its size and first megabyte), for its folder of what was read
    key: String,
    dir: PathBuf,
    idx: RwLock<Index>,
    items: RwLock<HashMap<AssetId, Item>>,
    listeners: Mutex<Vec<Box<dyn Fn() + Send + Sync>>>,
    stop: AtomicBool,
    scanning: AtomicBool,
    /// this session's read: when it started and from where (for the rate)
    since: Mutex<(Instant, u64)>,
    resized: Mutex<(HashMap<(AssetId, u32), Arc<Vec<u8>>>, VecDeque<(AssetId, u32)>)>,
    /// thumbnails made while the card is read, from what was just read
    thumbq: Mutex<VecDeque<usize>>,
    thumbcv: Condvar,
    /// Photos' geocoder, for place names
    places: Option<Arc<dyn PhotoSource>>,
}

pub const TH_PX: u32 = 360;

impl CardSource {
    /// `root`: Application Support/Uncapture/card. Starts reading the card
    /// (or goes on from where the last read stopped).
    pub fn open(info: CardInfo, disk: Disk, root: &Path, places: Option<Arc<dyn PhotoSource>>) -> Arc<CardSource> {
        let disk = Arc::new(disk);
        let first = disk.block(0);
        let mut h: u64 = 0xcbf29ce484222325 ^ disk.size;
        for b in first.iter() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let key = format!("{:016x}", h);
        let dir = root.join(&key);
        let _ = fs::create_dir_all(dir.join("thumbs"));
        let _ = filetime_touch(&dir);
        prune_cards(root, 4);
        let idx: Index = fs::read(dir.join("index.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Index>(&b).ok())
            .filter(|i| i.version == INDEX_VERSION && i.size == disk.size)
            .unwrap_or_else(|| Index { version: INDEX_VERSION, size: disk.size, ..Default::default() });
        let read = idx.read;
        let me = Arc::new(CardSource {
            info,
            disk,
            key,
            dir,
            idx: RwLock::new(idx),
            items: RwLock::new(HashMap::new()),
            listeners: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            scanning: AtomicBool::new(false),
            since: Mutex::new((Instant::now(), read)),
            resized: Mutex::new((HashMap::new(), VecDeque::new())),
            thumbq: Mutex::new(VecDeque::new()),
            thumbcv: Condvar::new(),
            places,
        });
        if !me.idx.read().unwrap().done {
            me.start_scan();
        }
        me
    }

    /// Reads the card again from the start (what was found is found again).
    pub fn rescan(self: &Arc<Self>) {
        if self.scanning.load(Ordering::SeqCst) {
            return;
        }
        {
            let mut i = self.idx.write().unwrap();
            *i = Index { version: INDEX_VERSION, size: self.disk.size, ..Default::default() };
        }
        self.notify();
        self.start_scan();
    }

    fn start_scan(self: &Arc<Self>) {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop.store(false, Ordering::SeqCst);
        *self.since.lock().unwrap() = (Instant::now(), self.idx.read().unwrap().read);
        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).saturating_sub(1).clamp(1, 4);
        for _ in 0..workers {
            let me = self.clone();
            std::thread::spawn(move || me.thumb_worker());
        }
        let me = self.clone();
        std::thread::spawn(move || {
            me.scan();
            me.scanning.store(false, Ordering::SeqCst);
            me.thumbcv.notify_all();
            me.notify();
        });
    }

    /// Stops reading (what was found so far is kept, and the next open goes
    /// on from here).
    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thumbcv.notify_all();
        for _ in 0..200 {
            if !self.scanning.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        self.save();
    }

    fn save(&self) {
        let i = self.idx.read().unwrap();
        if let Ok(b) = serde_json::to_vec(&*i) {
            let tmp = self.dir.join("index.tmp");
            if fs::write(&tmp, b).is_ok() {
                let _ = fs::rename(&tmp, self.dir.join("index.json"));
            }
        }
    }

    fn notify(&self) {
        for f in self.listeners.lock().unwrap().iter() {
            f();
        }
    }

    /// The card, start to end: at every sector, a photo starting there?
    /// One found is skipped over whole (its own previews aren't photos).
    fn scan(&self) {
        let size = self.disk.size;
        let mut pos = self.idx.read().unwrap().read;
        let (mut saved, mut told) = (Instant::now(), Instant::now());
        let mut fresh = false;
        while pos < size && !self.stop.load(Ordering::SeqCst) {
            let bi = pos / BLOCK;
            let blk = self.disk.block(bi);
            let base = bi * BLOCK;
            let mut next = base + blk.len() as u64;
            let mut k = (pos - base) as usize;
            k = (k + SECTOR as usize - 1) / SECTOR as usize * SECTOR as usize;
            while k + 16 <= blk.len() {
                if let Some(sig) = carve::signature(&blk[k..k + 16]) {
                    let at = base + k as u64;
                    if let Some(c) = carve::carve(&*self.disk, at, sig) {
                        let f = Found::new(at, c);
                        // past a whole file (its own previews aren't photos);
                        // not past one that broke off: where it broke isn't sure
                        next = if f.partial { at + SECTOR } else { (at + f.len.max(1) + SECTOR - 1) / SECTOR * SECTOR };
                        let n = {
                            let mut i = self.idx.write().unwrap();
                            i.found.push(f);
                            i.found.len() - 1
                        };
                        let mut q = self.thumbq.lock().unwrap();
                        if q.len() < 400 {
                            q.push_back(n);
                            self.thumbcv.notify_one();
                        }
                        fresh = true;
                        break;
                    }
                }
                k += SECTOR as usize;
            }
            pos = next.max(pos + 1);
            {
                let mut i = self.idx.write().unwrap();
                i.read = pos.min(size);
                i.bad = self.disk.bad();
            }
            if fresh && told.elapsed().as_millis() > 1000 {
                fresh = false;
                told = Instant::now();
                self.notify();
            }
            if saved.elapsed().as_secs() >= 10 {
                saved = Instant::now();
                self.save();
            }
        }
        if !self.stop.load(Ordering::SeqCst) {
            let mut i = self.idx.write().unwrap();
            i.done = true;
            i.read = size;
            i.finished = Some(chrono::Utc::now().timestamp());
        }
        self.save();
    }

    fn thumb_worker(&self) {
        loop {
            let n = {
                let mut q = self.thumbq.lock().unwrap();
                loop {
                    if let Some(n) = q.pop_front() {
                        break n;
                    }
                    if self.stop.load(Ordering::SeqCst) || !self.scanning.load(Ordering::SeqCst) {
                        return;
                    }
                    q = self.thumbcv.wait_timeout(q, std::time::Duration::from_millis(500)).unwrap().0;
                }
            };
            let f = self.idx.read().unwrap().found.get(n).cloned();
            if let Some(f) = f {
                let _ = self.thumb_of(&f, TH_PX);
            }
        }
    }

    /// A thumbnail of one file: made once, kept on disk.
    fn thumb_of(&self, f: &Found, px: u32) -> Option<Vec<u8>> {
        let file = self.dir.join("thumbs").join(format!("{:x}-{}.jpg", f.off, px));
        if let Ok(b) = fs::read(&file) {
            return Some(b);
        }
        let pic = pick(&f.pics, px)?;
        let bytes = self.bytes_at(pic.off, pic.len)?;
        let out = match crate::resize::resize_jpeg(&bytes, px, f.orientation) {
            Some(b) => b,
            // already small and upright; or broken off, which a browser still shows
            None if bytes.len() < 4 << 20 => bytes,
            None => return None,
        };
        let tmp = file.with_extension("tmp");
        if fs::write(&tmp, &out).is_ok() {
            let _ = fs::rename(&tmp, &file);
        }
        Some(out)
    }

    fn bytes_at(&self, off: u64, len: u64) -> Option<Vec<u8>> {
        let b = carve::read_vec(&*self.disk, off, len as usize);
        (b.len() as u64 == len).then_some(b)
    }

    fn item(&self, id: &AssetId) -> Option<(Item, Vec<Found>)> {
        let it = self.items.read().unwrap().get(id).cloned()?;
        let idx = self.idx.read().unwrap();
        let files = it.files.iter().filter_map(|&k| idx.found.get(k).cloned()).collect::<Vec<_>>();
        (files.len() == it.files.len()).then_some((it, files))
    }

    /// How far the read has got, for the page.
    pub fn status(&self) -> Value {
        let i = self.idx.read().unwrap();
        let (t0, from) = *self.since.lock().unwrap();
        let secs = t0.elapsed().as_secs_f64();
        let rate = if secs > 1.0 && i.read > from { (i.read - from) as f64 / secs } else { 0.0 };
        let raws = i.found.iter().filter(|f| !f.is_jpeg()).count();
        // where on the card they were found, in 120 stretches
        let mut bins = vec![0u32; 120];
        for f in &i.found {
            bins[((f.off as u128 * 120 / i.size.max(1) as u128) as usize).min(119)] += 1;
        }
        json!({
            "id": self.info.id, "name": self.info.name, "detail": self.info.detail,
            "size": i.size, "read": i.read, "done": i.done, "scanning": self.scanning.load(Ordering::SeqCst),
            "found": i.found.len(), "raws": raws, "bad": i.bad, "rate": rate.round(), "finished": i.finished, "bins": bins,
        })
    }

    /// The photo's files on the card, named from when it was taken:
    /// (name, offset, length).
    pub fn files_of(&self, id: &AssetId, all: bool) -> Option<Vec<(String, u64, u64)>> {
        let (it, files) = self.item(id)?;
        let base = if it.dated {
            let t = it.created + it.tz.map(|z| z as i64 * 60_000).unwrap_or_else(|| crate::server::local_offset(it.created) as i64 * 60_000);
            chrono::DateTime::from_timestamp_millis(t).map(|d| d.format("%Y-%m-%d %H.%M.%S").to_string()).unwrap_or_default()
        } else {
            format!("Undated {:x}", files[0].off)
        };
        let show_off = self.idx.read().unwrap().found.get(it.show).map(|f| f.off);
        Some(
            files
                .iter()
                .filter(|f| all || Some(f.off) == show_off)
                .map(|f| (format!("{}.{}", base, f.ext), f.off, f.len))
                .collect(),
        )
    }

    /// Copies the photo's files off the card into `dir`, under names not
    /// already taken there (a RAW+JPEG pair keeps one name).
    pub fn write_files(&self, id: &AssetId, dir: &Path, all: bool) -> Result<Vec<PathBuf>, String> {
        let files = self.files_of(id, all).ok_or("not on the card")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let named = |k: usize| -> Vec<PathBuf> {
            files
                .iter()
                .map(|(n, _, _)| {
                    let (stem, ext) = n.rsplit_once('.').unwrap_or((n, ""));
                    dir.join(if k == 1 { n.clone() } else { format!("{} {}.{}", stem, k, ext) })
                })
                .collect()
        };
        let paths = (1..10_000).map(named).find(|ps| ps.iter().all(|p| !p.exists())).ok_or("too many files with that name")?;
        let mut out = Vec::new();
        for ((_, off, len), path) in files.iter().zip(paths) {
            let tmp = path.with_extension("partial");
            let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
            let mut at = *off;
            let end = off + len;
            while at < end {
                let n = (end - at).min(4 << 20) as usize;
                let b = carve::read_vec(&*self.disk, at, n);
                if b.len() != n {
                    let _ = fs::remove_file(&tmp);
                    return Err("the card stopped answering (was it taken out?)".into());
                }
                f.write_all(&b).map_err(|e| e.to_string())?;
                at += n as u64;
            }
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
            out.push(path);
        }
        Ok(out)
    }

    /// What Photos needs to add the photo: its files (a RAW+JPEG pair as
    /// one item, the RAW as the alternate), date and place.
    pub fn for_photos(&self, id: &AssetId, dir: &Path) -> Result<Kept, String> {
        let paths = self.write_files(id, dir, true)?;
        let (it, files) = self.item(id).ok_or("not on the card")?;
        let kinds: Vec<i64> = if paths.len() == 2 { vec![1, 4] } else { vec![1] };
        Ok(Kept {
            files: paths
                .iter()
                .zip(kinds)
                .map(|(p, kind)| {
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    KeptFile { kind, file: name.clone(), name }
                })
                .collect(),
            created: if it.dated { it.created } else { 0 },
            location: files.iter().find_map(|f| f.gps),
            ..Default::default()
        })
    }
}

/// a card's folder was used now (the newest few are kept)
fn filetime_touch(dir: &Path) -> std::io::Result<()> {
    fs::write(dir.join("opened"), chrono::Utc::now().timestamp().to_string())
}

fn prune_cards(root: &Path, keep: usize) {
    let Ok(rd) = fs::read_dir(root) else { return };
    let mut ds: Vec<(std::time::SystemTime, PathBuf)> =
        rd.flatten().filter(|e| e.path().is_dir()).filter_map(|e| Some((fs::metadata(e.path().join("opened")).ok()?.modified().ok()?, e.path()))).collect();
    if ds.len() <= keep {
        return;
    }
    ds.sort();
    for (_, d) in &ds[..ds.len() - keep] {
        let _ = fs::remove_dir_all(d);
    }
}

impl PhotoSource for CardSource {
    fn name(&self) -> &'static str {
        "card"
    }
    fn authorization(&self) -> Auth {
        Auth::Authorized
    }
    fn request_authorization(&self) -> Auth {
        Auth::Authorized
    }

    fn assets(&self) -> Vec<Asset> {
        let idx = self.idx.read().unwrap();
        let found = &idx.found;
        // RAW+JPEG: taken at the same instant by the same camera, one of each
        let mut groups: HashMap<(String, u32, String), (Vec<usize>, Vec<usize>)> = HashMap::new();
        for (i, f) in found.iter().enumerate() {
            if let Some(d) = &f.date {
                let g = groups.entry((d.clone(), f.subsec, f.model.clone().unwrap_or_default())).or_default();
                if f.is_jpeg() { g.0.push(i) } else { g.1.push(i) }
            }
        }
        let mut partner: HashMap<usize, usize> = HashMap::new();
        for (j, r) in groups.values() {
            if j.len() == 1 && r.len() == 1 {
                partner.insert(j[0], r[0]);
                partner.insert(r[0], j[0]);
            }
        }
        // no date: next to the photo before it on the card (they're written in turn)
        let times: Vec<Option<(i64, Option<i32>)>> = found.iter().map(|f| f.time()).collect();
        let undated_time = |i: usize| -> i64 {
            if let Some(j) = (0..i).rev().find(|&j| times[j].is_some()) {
                return times[j].unwrap().0 + (i - j) as i64;
            }
            if let Some(j) = (i + 1..found.len()).find(|&j| times[j].is_some()) {
                return times[j].unwrap().0 - (j - i) as i64;
            }
            946_684_800_000 + i as i64 // 1 January 2000
        };
        let mut out = Vec::new();
        let mut items = HashMap::new();
        for i in 0..found.len() {
            let p = partner.get(&i).copied();
            if p.map(|p| p < i).unwrap_or(false) {
                continue; // (the pair is made at its first file, so its id stays)
            }
            let (show, files, sub) = match p {
                Some(p) => {
                    let (j, r) = if found[i].is_jpeg() { (i, p) } else { (p, i) };
                    (j, vec![j, r], RAW | RAW_PAIR)
                }
                None => (i, vec![i], if found[i].is_jpeg() { 0 } else { RAW }),
            };
            let f = &found[show];
            let local = format!("card:{}:{:x}", self.key, found[i].off);
            let id = short_id(&local);
            let (created, tz, dated) = match times[show] {
                Some((t, z)) => (t, z, true),
                None => (undated_time(show), None, false),
            };
            let big = f.pics.last().copied().unwrap_or(Pic { off: f.off, len: f.len, w: 3, h: 2 });
            let (w, h) = if (5..=8).contains(&f.orientation) { (big.h, big.w) } else { (big.w, big.h) };
            let mut subtypes = sub;
            if !dated {
                subtypes |= UNDATED;
            }
            if f.partial {
                subtypes |= PARTIAL;
            }
            out.push(Asset {
                id: id.clone(),
                local_id: local,
                created,
                tz,
                kind: Kind::Photo,
                subtypes,
                width: w.max(1),
                height: h.max(1),
                duration: 0.0,
                favorite: false,
                hidden: false,
                burst_id: None,
                shared: false,
                bytes: Some(files.iter().map(|&k| found[k].len).sum()),
                location: files.iter().find_map(|&k| found[k].gps),
            });
            items.insert(id, Item { show, files, created, tz, dated });
        }
        drop(idx);
        *self.items.write().unwrap() = items;
        out.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.local_id.cmp(&b.local_id)));
        out
    }

    fn thumbnail(&self, id: &AssetId, px: u32) -> Option<Vec<u8>> {
        let (it, _) = self.item(id)?;
        let f = self.idx.read().unwrap().found.get(it.show).cloned()?;
        self.thumb_of(&f, if px <= TH_PX { TH_PX } else { px })
    }

    fn image(&self, id: &AssetId, px: Option<u32>, _progress: Progress) -> Option<Vec<u8>> {
        let (it, _) = self.item(id)?;
        let f = self.idx.read().unwrap().found.get(it.show).cloned()?;
        let Some(px) = px else {
            // the picture itself; a RAW's preview made upright (it has no
            // orientation of its own for the browser to follow)
            let pic = f.pics.last().copied()?;
            let b = self.bytes_at(pic.off, pic.len)?;
            if pic.off != f.off && f.orientation > 1 {
                return crate::resize::resize_jpeg(&b, 1 << 20, f.orientation).or(Some(b));
            }
            return Some(b);
        };
        let key = (id.clone(), px);
        if let Some(b) = self.resized.lock().unwrap().0.get(&key) {
            return Some(b.to_vec());
        }
        let pic = pick(&f.pics, px)?;
        let b = self.bytes_at(pic.off, pic.len)?;
        let out = Arc::new(crate::resize::resize_jpeg(&b, px, f.orientation).unwrap_or(b));
        let mut c = self.resized.lock().unwrap();
        c.0.insert(key.clone(), out.clone());
        c.1.push_back(key);
        while c.1.len() > 200 {
            if let Some(old) = c.1.pop_front() {
                c.0.remove(&old);
            }
        }
        Some(out.to_vec())
    }

    fn video_file(&self, _id: &AssetId, _progress: Progress) -> Option<PathBuf> {
        None
    }

    fn export_original(&self, id: &AssetId, dir: &Path, _progress: Progress) -> Option<PathBuf> {
        self.write_files(id, dir, false).ok()?.into_iter().next()
    }

    fn delete(&self, _ids: &[AssetId]) -> DeleteOutcome {
        DeleteOutcome { error: Some("nothing is deleted from a card".into()), ..Default::default() }
    }

    fn on_change(&self, f: Box<dyn Fn() + Send + Sync>) {
        self.listeners.lock().unwrap().push(f);
    }

    fn set_favorite(&self, _ids: &[AssetId], _on: bool) -> Result<(), String> {
        Err("hearts are for Photos: rescue it first".into())
    }

    fn place(&self, lat: f64, lon: f64) -> Option<String> {
        self.places.as_ref()?.place(lat, lon)
    }

    fn bytes(&self, ids: &[AssetId]) -> Vec<Option<u64>> {
        let items = self.items.read().unwrap();
        let idx = self.idx.read().unwrap();
        ids.iter().map(|id| items.get(id).map(|it| it.files.iter().filter_map(|&k| idx.found.get(k)).map(|f| f.len).sum())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::carve::tests::{jpeg_bytes, raw_bytes};

    fn disk_of(bytes: &[u8], name: &str) -> (CardInfo, Disk, PathBuf) {
        let dir = std::env::temp_dir().join(format!("uncapture-card-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let img = dir.join("card.img");
        fs::write(&img, bytes).unwrap();
        let info = list(&[img.clone()]).pop().unwrap();
        let disk = open(&info).unwrap();
        (info, disk, dir)
    }

    fn wait(c: &CardSource) {
        for _ in 0..500 {
            if c.idx.read().unwrap().done {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the card was never read through");
    }

    #[test]
    fn reads_a_card_pairs_raw_and_jpeg_and_copies_them_off() {
        let a = jpeg_bytes(800, 600, "2024:06:01 10:00:00", 1, "Z6", false);
        let b = jpeg_bytes(800, 600, "2024:06:01 10:00:05", 1, "Z6", false);
        let raw = raw_bytes(&jpeg_bytes(1200, 800, "2024:06:01 10:00:05", 1, "Z6", false), 300_000, "2024:06:01 10:00:05", "Z6", 1);
        let mut card: Vec<u8> = (0..6 << 20).map(|i: usize| (i % 249) as u8).collect();
        let at = [3 * 512usize, 1 << 20, (3 << 20) + 4096];
        for (o, f) in at.iter().zip([&a, &b, &raw]) {
            card[*o..*o + f.len()].copy_from_slice(f);
        }
        let (info, disk, dir) = disk_of(&card, "pairs");
        let c = CardSource::open(info, disk, &dir.join("state"), None);
        wait(&c);
        let assets = c.assets();
        assert_eq!(assets.len(), 2, "a JPEG, and a RAW+JPEG pair as one photo");
        assert_eq!(assets[1].subtypes & RAW_PAIR, RAW_PAIR);
        assert_eq!(assets[1].bytes, Some((b.len() + raw.len()) as u64));
        let out = dir.join("out");
        let paths = c.write_files(&assets[1].id, &out, true).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(fs::read(&paths[0]).unwrap(), b);
        assert_eq!(fs::read(&paths[1]).unwrap(), raw);
        assert!(paths[1].to_string_lossy().ends_with(".NEF"));
        // again: a new name, the files not overwritten
        let again = c.write_files(&assets[1].id, &out, true).unwrap();
        assert_ne!(again[0], paths[0]);
        assert!(c.thumbnail(&assets[0].id, 360).is_some());
        // opened again: what was read is remembered
        let (info2, disk2, _) = (c.info.clone(), open(&c.info).unwrap(), ());
        c.close();
        let c2 = CardSource::open(info2, disk2, &dir.join("state"), None);
        assert!(c2.idx.read().unwrap().done);
        assert_eq!(c2.assets().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_photo_after_empty_space_is_found() {
        let a = jpeg_bytes(640, 480, "2024:06:01 10:00:00", 1, "X", false);
        let mut card = vec![0u8; 3 << 20];
        card[(2 << 20) + 512..(2 << 20) + 512 + a.len()].copy_from_slice(&a);
        let (info, disk, dir) = disk_of(&card, "zeros");
        let c = CardSource::open(info, disk, &dir.join("state"), None);
        wait(&c);
        let assets = c.assets();
        assert_eq!(assets.len(), 1);
        assert_eq!(c.status()["bad"], 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
