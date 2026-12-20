//! Finding photos in the raw bytes of a memory card, the way PhotoRec does
//! ("carving"): JPEGs, TIFF-based RAW files (CR2, NEF, ARW, DNG, ORF, RW2,
//! PEF…), Fujifilm RAF and Canon CR3, each where it starts on a sector
//! boundary, its length worked out from its own structure. A card's file
//! system forgets a deleted file, but its bytes stay until they're written
//! over, so deleted photos are found as well as the rest.
//!
//! Everything here reads through `ReadAt`, so the tests run on bytes in
//! memory; `card.rs` gives it the card (or an image of one).

use crate::exif::{self, Exif};

pub trait ReadAt: Send + Sync {
    /// Fills `buf` from `off`; how many bytes there were (fewer at the end).
    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize;
    fn size(&self) -> u64;
}

impl ReadAt for Vec<u8> {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize {
        if off >= self.len() as u64 {
            return 0;
        }
        let s = &self[off as usize..];
        let n = s.len().min(buf.len());
        buf[..n].copy_from_slice(&s[..n]);
        n
    }
    fn size(&self) -> u64 {
        self.len() as u64
    }
}

pub fn read_vec(r: &dyn ReadAt, off: u64, n: usize) -> Vec<u8> {
    let mut b = vec![0; n];
    let k = r.read_at(off, &mut b);
    b.truncate(k);
    b
}

/// The biggest JPEG and RAW file taken seriously.
pub const MAX_JPEG: u64 = 128 << 20;
pub const MAX_RAW: u64 = 512 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sig {
    Jpeg,
    Tiff,
    Raf,
    Cr3,
}

/// What kind of photo starts with these bytes (at least 16), if any.
pub fn signature(b: &[u8]) -> Option<Sig> {
    if b.len() < 16 {
        return None;
    }
    if b[0] == 0xff && b[1] == 0xd8 && b[2] == 0xff && matches!(b[3], 0xe0..=0xef | 0xdb | 0xc0 | 0xc2 | 0xc4 | 0xfe) {
        return Some(Sig::Jpeg);
    }
    match &b[0..4] {
        b"II*\0" | b"MM\0*" | b"IIRO" | b"IIRS" | b"IIU\0" => return Some(Sig::Tiff),
        _ => {}
    }
    if &b[0..16] == b"FUJIFILMCCD-RAW " {
        return Some(Sig::Raf);
    }
    if &b[4..12] == b"ftypcrx " {
        return Some(Sig::Cr3);
    }
    None
}

/// A JPEG picture inside a found file (or the file itself): where, and its
/// pixel size as stored (before the EXIF orientation is applied).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Pic {
    pub off: u64,
    pub len: u64,
    pub w: u32,
    pub h: u32,
}

/// One photo found on the card.
#[derive(Clone, Debug, Default)]
pub struct Carved {
    pub len: u64,
    /// "JPG", "CR2", "NEF", …
    pub ext: &'static str,
    /// the JPEG pictures it holds, absolute offsets, smallest first (a JPEG:
    /// itself and its MPF previews; a RAW: its embedded previews)
    pub pics: Vec<Pic>,
    pub exif: Exif,
    /// a JPEG whose end was lost (written over or broken off)
    pub partial: bool,
}

/* ------------------------------------------------------------ JPEG */

/// Reads forward through a file a megabyte at a time.
struct Seq<'a> {
    r: &'a dyn ReadAt,
    at: u64,
    buf: Vec<u8>,
}

impl<'a> Seq<'a> {
    fn new(r: &'a dyn ReadAt) -> Self {
        Seq { r, at: 0, buf: Vec::new() }
    }
    fn fill(&mut self, pos: u64) -> bool {
        if pos >= self.at && pos < self.at + self.buf.len() as u64 {
            return true;
        }
        self.buf.resize(1 << 20, 0);
        let n = self.r.read_at(pos, &mut self.buf);
        self.buf.truncate(n);
        self.at = pos;
        n > 0
    }
    fn byte(&mut self, pos: u64) -> Option<u8> {
        self.fill(pos).then(|| self.buf[(pos - self.at) as usize])
    }
    fn u16be(&mut self, pos: u64) -> Option<u16> {
        Some(u16::from_be_bytes([self.byte(pos)?, self.byte(pos + 1)?]))
    }
    /// The next 0xFF at or after `pos`, before `end`.
    fn find_ff(&mut self, mut pos: u64, end: u64) -> Option<u64> {
        while pos < end {
            if !self.fill(pos) {
                return None;
            }
            let i = (pos - self.at) as usize;
            if let Some(k) = self.buf[i..].iter().position(|&b| b == 0xff) {
                let at = pos + k as u64;
                return (at < end).then_some(at);
            }
            pos = self.at + self.buf.len() as u64;
        }
        None
    }
}

/// A JPEG's pixel size, its frame type and where it ends.
#[derive(Debug, Default, Clone)]
pub struct JpegShape {
    pub len: u64,
    pub w: u32,
    pub h: u32,
    /// the start-of-frame marker (0xC0 baseline, 0xC2 progressive, 0xC3 lossless…)
    pub sof: u8,
    pub complete: bool,
    /// MPF entries after the first: (type, absolute offset, length)
    pub mpf: Vec<(u32, u64, u64)>,
}

/// Follows a JPEG from its SOI through its segments and entropy-coded data
/// to its EOI. A JPEG that breaks off after its picture started is returned
/// as incomplete (`complete: false`), ending where it broke.
pub fn jpeg_shape(r: &dyn ReadAt, start: u64, max: u64) -> Option<JpegShape> {
    let mut s = Seq::new(r);
    if s.byte(start)? != 0xff || s.byte(start + 1)? != 0xd8 {
        return None;
    }
    let limit = start.saturating_add(max).min(r.size());
    let mut j = JpegShape::default();
    let mut pos = start + 2;
    let mut seen_sos = false;
    let broke_at;
    'segments: loop {
        if pos + 4 > limit {
            broke_at = pos.min(limit);
            break;
        }
        if s.byte(pos)? != 0xff {
            broke_at = pos;
            break;
        }
        let mut m = s.byte(pos + 1)?;
        let at = pos;
        while m == 0xff {
            pos += 1;
            // a few fill bytes before a marker are allowed; a long run of
            // 0xFF is erased flash, not this file any more
            if pos + 2 > limit || pos - at > 64 {
                broke_at = at;
                break 'segments;
            }
            m = s.byte(pos + 1)?;
        }
        match m {
            0xd9 => {
                j.complete = seen_sos;
                broke_at = pos + 2;
                break;
            }
            0xd0..=0xd7 | 0x01 => {
                pos += 2;
                continue;
            }
            0xd8 | 0x00 => {
                broke_at = pos;
                break;
            }
            _ => {}
        }
        let len = s.u16be(pos + 2)? as u64;
        if len < 2 {
            broke_at = pos;
            break;
        }
        let seg = pos + 4;
        let seg_end = pos + 2 + len;
        if seg_end > limit {
            broke_at = pos;
            break;
        }
        let is_sof = matches!(m, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf);
        if is_sof && len >= 7 && j.w == 0 {
            j.h = s.u16be(seg + 1)? as u32;
            j.w = s.u16be(seg + 3)? as u32;
            j.sof = m;
        }
        if m == 0xe2 && len >= 16 && j.mpf.is_empty() {
            let data = read_vec(r, seg, (len - 2) as usize);
            if data.starts_with(b"MPF\0") {
                j.mpf = mpf_entries(&data[4..], seg + 4);
            }
        }
        pos = seg_end;
        if m == 0xda {
            seen_sos = true;
            // entropy-coded data: up to the next marker that isn't a restart
            // marker or a stuffed zero
            loop {
                let Some(f) = s.find_ff(pos, limit) else {
                    broke_at = limit;
                    break 'segments;
                };
                let n = match s.byte(f + 1) {
                    Some(n) => n,
                    None => {
                        broke_at = f;
                        break 'segments;
                    }
                };
                if n == 0x00 || (0xd0..=0xd7).contains(&n) {
                    pos = f + 2;
                    continue;
                }
                pos = f;
                break;
            }
        }
    }
    if j.w == 0 || j.h == 0 || !seen_sos {
        return None;
    }
    j.len = broke_at - start;
    Some(j)
}

/// MPF's MP Entries after the first image: (type, absolute offset, length).
fn mpf_entries(t: &[u8], base: u64) -> Vec<(u32, u64, u64)> {
    if t.len() < 8 {
        return Vec::new();
    }
    let le = &t[0..2] == b"II";
    let u16_ = |o: usize| t.get(o..o + 2).map(|s| if le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) }).unwrap_or(0) as usize;
    let u32_ = |o: usize| t.get(o..o + 4).map(|s| if le { u32::from_le_bytes([s[0], s[1], s[2], s[3]]) } else { u32::from_be_bytes([s[0], s[1], s[2], s[3]]) }).unwrap_or(0);
    let ifd = u32_(4) as usize;
    let n = u16_(ifd).min(64);
    let mut out = Vec::new();
    for k in 0..n {
        let e = ifd + 2 + k * 12;
        if u16_(e) != 0xb002 {
            continue;
        }
        let count = u32_(e + 4) as usize;
        let at = u32_(e + 8) as usize;
        for i in 1..(count / 16).min(16) {
            let p = at + i * 16;
            let (attr, size, off) = (u32_(p), u32_(p + 4) as u64, u32_(p + 8) as u64);
            if size > 0 && off > 0 {
                out.push((attr & 0x00ff_ffff, base + off, size));
            }
        }
    }
    out
}

/// MPF image types that are smaller copies of the photo (the "large
/// thumbnails" cameras add); others (a phone's HDR gain map, a stereo pair)
/// aren't shown.
const MPF_PREVIEW: [u32; 2] = [0x010001, 0x010002];

/// A JPEG file: its length (its MPF images included) and pictures.
pub fn jpeg(r: &dyn ReadAt, start: u64) -> Option<Carved> {
    let j = jpeg_shape(r, start, MAX_JPEG)?;
    if j.w.max(j.h) < 320 {
        return None; // a camera's index thumbnail, an icon
    }
    if !j.complete && j.len < 64 << 10 {
        return None;
    }
    let mut len = j.len;
    let mut pics = vec![Pic { off: start, len: j.len, w: j.w, h: j.h }];
    if j.complete {
        for &(typ, off, size) in &j.mpf {
            if off < start + j.len || off + size > start + MAX_JPEG {
                continue;
            }
            let Some(p) = jpeg_shape(r, off, size + 16).filter(|p| p.complete) else { continue };
            len = len.max(off + p.len - start);
            if MPF_PREVIEW.contains(&typ) && decodable(p.sof) {
                pics.push(Pic { off, len: p.len, w: p.w, h: p.h });
            }
        }
    }
    let head = read_vec(r, start, (j.len.min(256 << 10)) as usize);
    let exif = exif::parse(&head).unwrap_or(Exif { orientation: 1, ..Default::default() });
    pics.sort_by_key(|p| p.w as u64 * p.h as u64);
    Some(Carved { len, ext: "JPG", pics, exif, partial: !j.complete })
}

/// Baseline, extended or progressive: what a browser and the image crate show
/// (a RAW's lossless JPEG isn't a picture).
fn decodable(sof: u8) -> bool {
    matches!(sof, 0xc0..=0xc2)
}

/// A JPEG at `off` (at most `len` long) as a picture, if it is one.
fn pic_at(r: &dyn ReadAt, off: u64, len: u64) -> Option<Pic> {
    let p = jpeg_shape(r, off, len + 16)?;
    (decodable(p.sof) && p.w.max(p.h) >= 120).then_some(Pic { off, len: p.len, w: p.w, h: p.h })
}

/* ------------------------------------------------------------ TIFF-based RAW */

struct T<'a> {
    r: &'a dyn ReadAt,
    start: u64,
    le: bool,
}
impl<'a> T<'a> {
    fn bytes(&self, off: u64, n: usize) -> Vec<u8> {
        read_vec(self.r, self.start + off, n)
    }
    fn u16(&self, off: u64) -> u32 {
        let b = self.bytes(off, 2);
        if b.len() < 2 {
            return 0;
        }
        (if self.le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) }) as u32
    }
    fn u32(&self, off: u64) -> u32 {
        let b = self.bytes(off, 4);
        if b.len() < 4 {
            return 0;
        }
        if self.le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        }
    }
    fn vals(&self, typ: u32, count: u32, field: u64) -> Vec<u64> {
        let size = if typ == 3 { 2 } else { 4 };
        let count = count.min(100_000) as u64;
        let at = if count * size <= 4 { field } else { self.u32(field) as u64 };
        let b = self.bytes(at, (count * size) as usize);
        b.chunks_exact(size as usize)
            .map(|c| {
                if size == 2 {
                    (if self.le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }) as u64
                } else if self.le {
                    u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as u64
                } else {
                    u32::from_be_bytes([c[0], c[1], c[2], c[3]]) as u64
                }
            })
            .collect()
    }
}

fn type_size(typ: u32) -> u64 {
    match typ {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

/// A TIFF-based RAW file: its length is where its furthest piece of data
/// ends (every IFD, value, strip, tile and embedded JPEG), its pictures the
/// JPEG previews it carries.
pub fn tiff(r: &dyn ReadAt, start: u64) -> Option<Carved> {
    let hdr = read_vec(r, start, 16);
    if hdr.len() < 16 {
        return None;
    }
    let le = &hdr[0..2] == b"II";
    let t = T { r, start, le };
    let max = MAX_RAW.min(r.size().saturating_sub(start));
    let mut ext = match &hdr[0..4] {
        b"IIRO" | b"IIRS" => "ORF",
        b"IIU\0" => "RW2",
        _ if &hdr[8..10] == b"CR" => "CR2",
        _ => "",
    };
    let mut extent = 8u64;
    let mut cands: Vec<(u64, u64)> = Vec::new();
    let mut dng = false;
    let mut make = String::new();
    let mut queue = std::collections::VecDeque::from([t.u32(4) as u64]);
    let mut seen = std::collections::HashSet::new();
    let mut ifds = 0;
    while let Some(at) = queue.pop_front() {
        if at < 8 || at + 2 > max || !seen.insert(at) || ifds >= 64 {
            continue;
        }
        ifds += 1;
        let n = t.u16(at) as u64;
        if n == 0 || n > 1000 || at + 2 + n * 12 + 4 > max {
            continue;
        }
        extent = extent.max(at + 2 + n * 12 + 4);
        let (mut comp, mut offsets, mut counts, mut jif, mut jifl) = (0u64, Vec::new(), Vec::new(), 0u64, 0u64);
        for k in 0..n {
            let e = at + 2 + k * 12;
            let (tag, typ, count) = (t.u16(e), t.u16(e + 2), t.u32(e + 4));
            let ts = type_size(typ);
            if ts == 0 {
                continue;
            }
            let size = count as u64 * ts;
            let field = e + 8;
            let voff = t.u32(field) as u64;
            if size > 4 && voff + size <= max {
                extent = extent.max(voff + size);
            }
            match tag {
                0x010f if typ == 2 => make = String::from_utf8_lossy(&t.bytes(if size <= 4 { field } else { voff }, size.min(64) as usize)).trim_end_matches('\0').to_string(),
                0x0103 => comp = t.vals(typ, 1, field).first().copied().unwrap_or(0),
                0x0111 | 0x0144 => offsets = t.vals(typ, count, field),
                0x0117 | 0x0145 => counts = t.vals(typ, count, field),
                0x0201 => jif = voff,
                0x0202 => jifl = voff,
                // a Panasonic's JpgFromRaw: the JPEG is the value
                0x002e if size > 1024 => cands.push((voff, size)),
                0x014a | 0x8769 | 0x8825 if typ == 4 || typ == 13 => queue.extend(t.vals(4, count, field)),
                0xc612 => dng = true,
                _ => {}
            }
        }
        for (o, c) in offsets.iter().zip(counts.iter()) {
            if o + c <= max {
                extent = extent.max(o + c);
            }
        }
        if offsets.len() == 1 && counts.len() == 1 && (comp == 6 || comp == 7) {
            cands.push((offsets[0], counts[0]));
        }
        if jif > 0 && jifl > 0 && jif + jifl <= max {
            extent = extent.max(jif + jifl);
            cands.push((jif, jifl));
        }
        let next = t.u32(at + 2 + n * 12) as u64;
        if next > 0 {
            queue.push_back(next);
        }
    }
    if ext.is_empty() {
        let m = make.to_ascii_uppercase();
        ext = if dng {
            "DNG"
        } else if m.starts_with("NIKON") {
            "NEF"
        } else if m.starts_with("SONY") {
            "ARW"
        } else if m.starts_with("PENTAX") || m.starts_with("RICOH") {
            "PEF"
        } else if m.starts_with("OLYMPUS") || m.starts_with("OM DIGITAL") {
            "ORF"
        } else if m.starts_with("SAMSUNG") {
            "SRW"
        } else if m.starts_with("PANASONIC") || m.starts_with("LEICA") {
            "RW2"
        } else {
            "TIF"
        }
    }
    let mut pics: Vec<Pic> = Vec::new();
    for (o, l) in cands {
        if o + l <= extent {
            if let Some(p) = pic_at(r, start + o, l) {
                if !pics.iter().any(|q| q.off == p.off) {
                    pics.push(p);
                }
            }
        }
    }
    // a photo needs something to show, or to be a camera's own RAW
    if pics.is_empty() && (ext == "TIF" || extent < 256 << 10) {
        return None;
    }
    pics.sort_by_key(|p| p.w as u64 * p.h as u64);
    let exif = exif::parse_tiff(&read_vec(r, start, extent.min(512 << 10) as usize));
    Some(Carved { len: extent, ext, pics, exif, partial: false })
}

/* ------------------------------------------------------------ Fujifilm RAF */

pub fn raf(r: &dyn ReadAt, start: u64) -> Option<Carved> {
    let h = read_vec(r, start, 0x80);
    if h.len() < 0x80 || &h[0..16] != b"FUJIFILMCCD-RAW " {
        return None;
    }
    let be = |o: usize| u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]) as u64;
    let (jo, jl) = (be(84), be(88));
    if jo == 0 || jl == 0 {
        return None;
    }
    let len = [(jo, jl), (be(92), be(96)), (be(100), be(104))].iter().map(|(o, l)| o + l).max().unwrap_or(0);
    if len > MAX_RAW || start + len > r.size() {
        return None;
    }
    let pic = pic_at(r, start + jo, jl)?;
    let exif = exif::parse(&read_vec(r, start + jo, jl.min(256 << 10) as usize)).unwrap_or(Exif { orientation: 1, ..Default::default() });
    Some(Carved { len, ext: "RAF", pics: vec![pic], exif, partial: false })
}

/* ------------------------------------------------------------ Canon CR3 */

pub fn cr3(r: &dyn ReadAt, start: u64) -> Option<Carved> {
    let be32 = |b: &[u8], o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as u64;
    let mut pos = 0u64;
    let mut boxes: Vec<([u8; 4], u64, u64)> = Vec::new();
    let mut has_mdat = false;
    while boxes.len() < 32 {
        let h = read_vec(r, start + pos, 16);
        if h.len() < 8 {
            break;
        }
        let mut size = be32(&h, 0);
        let typ = [h[4], h[5], h[6], h[7]];
        let mut head = 8;
        if size == 1 && h.len() >= 16 {
            size = (be32(&h, 8) << 32) | be32(&h, 12);
            head = 16;
        }
        if size < head || !matches!(&typ, b"ftyp" | b"moov" | b"uuid" | b"mdat" | b"free" | b"skip" | b"wide" | b"meta") {
            break;
        }
        if pos + size > MAX_RAW || start + pos + size > r.size() {
            return None;
        }
        boxes.push((typ, pos, size));
        pos += size;
        if &typ == b"mdat" {
            has_mdat = true;
            break;
        }
    }
    if !has_mdat {
        return None;
    }
    let mut pics: Vec<Pic> = Vec::new();
    let mut exif = Exif { orientation: 1, ..Default::default() };
    for &(typ, at, size) in &boxes {
        match &typ {
            // the full-size JPEG is the first thing in mdat
            b"mdat" => {
                if let Some(p) = pic_at(r, start + at + 8, size.saturating_sub(8)) {
                    pics.push(p);
                }
            }
            // a smaller preview (PRVW) in a uuid box
            b"uuid" if size < 8 << 20 => {
                let b = read_vec(r, start + at, size as usize);
                if let Some(k) = find(&b, b"PRVW") {
                    if let Some(j) = find(&b[k..], &[0xff, 0xd8, 0xff]) {
                        let o = (k + j) as u64;
                        if let Some(p) = pic_at(r, start + at + o, size - o) {
                            pics.push(p);
                        }
                    }
                }
            }
            // what the camera knows: CMT1 (IFD0) and CMT2 (Exif), TIFFs inside moov
            b"moov" => {
                let b = read_vec(r, start + at, size.min(1 << 20) as usize);
                for tag in [b"CMT1", b"CMT2"] {
                    if let Some(k) = find(&b, tag) {
                        if k >= 4 {
                            let len = be32(&b, k - 4) as usize;
                            let end = (k - 4 + len).min(b.len());
                            if end > k + 4 {
                                merge(&mut exif, exif::parse_tiff(&b[k + 4..end]));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if pics.is_empty() {
        return None;
    }
    pics.sort_by_key(|p| p.w as u64 * p.h as u64);
    Some(Carved { len: pos, ext: "CR3", pics, exif, partial: false })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn merge(into: &mut Exif, e: Exif) {
    into.date = into.date.take().or(e.date);
    into.offset = into.offset.or(e.offset);
    if into.subsec_ms == 0 {
        into.subsec_ms = e.subsec_ms;
    }
    if into.orientation <= 1 {
        into.orientation = e.orientation;
    }
    into.gps = into.gps.or(e.gps);
    into.make = into.make.take().or(e.make);
    into.model = into.model.take().or(e.model);
}

/// Whatever photo starts at `start`.
pub fn carve(r: &dyn ReadAt, start: u64, sig: Sig) -> Option<Carved> {
    match sig {
        Sig::Jpeg => jpeg(r, start),
        Sig::Tiff => tiff(r, start),
        Sig::Raf => raf(r, start),
        Sig::Cr3 => cr3(r, start),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A real JPEG of `w`×`h`, with an EXIF block (date, orientation, camera)
    /// and, optionally, an MPF preview of half the size after it.
    pub fn jpeg_bytes(w: u32, h: u32, date: &str, orientation: u16, model: &str, mpf: bool) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 7 % 256) as u8, (y * 5 % 256) as u8, ((x + y) % 256) as u8]));
        let enc = |img: &image::RgbImage| {
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(img).unwrap();
            out
        };
        let main = enc(&img);
        let app1 = exif_app1(date, orientation, model);
        let mut out = vec![0xff, 0xd8];
        out.extend_from_slice(&app1);
        if !mpf {
            out.extend_from_slice(&main[2..]);
            return out;
        }
        let small = enc(&image::imageops::thumbnail(&img, w / 2, h / 2));
        // APP2 MPF with two entries: the primary, and a large thumbnail after it
        let mut mp = Vec::new();
        mp.extend_from_slice(b"MPF\0");
        let mut t = Vec::new();
        t.extend_from_slice(b"II*\0");
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&1u16.to_le_bytes()); // one entry: MPEntry
        t.extend_from_slice(&0xb002u16.to_le_bytes());
        t.extend_from_slice(&7u16.to_le_bytes());
        t.extend_from_slice(&32u32.to_le_bytes());
        t.extend_from_slice(&26u32.to_le_bytes()); // entries right after the IFD
        t.extend_from_slice(&0u32.to_le_bytes());
        // entry 1: primary (size patched below), entry 2: preview
        let entries_at = t.len();
        t.extend_from_slice(&[0u8; 32]);
        mp.extend_from_slice(&t);
        let seg_len = (mp.len() + 2) as u16;
        let mut app2 = vec![0xff, 0xe2];
        app2.extend_from_slice(&seg_len.to_be_bytes());
        app2.extend_from_slice(&mp);
        out.extend_from_slice(&app2);
        let mp_base = out.len() - mp.len() + 4; // where "II*\0" is, in `out`
        out.extend_from_slice(&main[2..]);
        let primary_len = out.len();
        let preview_off = out.len() - mp_base;
        out.extend_from_slice(&small);
        // patch the entries
        let e = mp_base + entries_at;
        out[e..e + 4].copy_from_slice(&0x030000u32.to_le_bytes());
        out[e + 4..e + 8].copy_from_slice(&(primary_len as u32).to_le_bytes());
        out[e + 16..e + 20].copy_from_slice(&0x010001u32.to_le_bytes());
        out[e + 20..e + 24].copy_from_slice(&(small.len() as u32).to_le_bytes());
        out[e + 24..e + 28].copy_from_slice(&(preview_off as u32).to_le_bytes());
        out
    }

    /// APP1 Exif: IFD0 (Model, Orientation, Exif pointer), Exif IFD (DateTimeOriginal).
    pub fn exif_app1(date: &str, orientation: u16, model: &str) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(b"II*\0");
        t.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 3 entries
        let mut model_z = format!("{}\0", model);
        while model_z.len() < 8 {
            model_z.push('\0'); // (more than 4 bytes: stored by offset, as written here)
        }
        let ifd0_end = 8 + 2 + 3 * 12 + 4;
        let model_at = ifd0_end;
        let exif_at = model_at + model_z.len();
        let date_at = exif_at + 2 + 12 + 4;
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, v: u32| {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&typ.to_le_bytes());
            t.extend_from_slice(&count.to_le_bytes());
            t.extend_from_slice(&v.to_le_bytes());
        };
        t.extend_from_slice(&3u16.to_le_bytes());
        entry(&mut t, 0x0110, 2, model_z.len() as u32, model_at as u32);
        entry(&mut t, 0x0112, 3, 1, orientation as u32);
        entry(&mut t, 0x8769, 4, 1, exif_at as u32);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(model_z.as_bytes());
        t.extend_from_slice(&1u16.to_le_bytes());
        entry(&mut t, 0x9003, 2, 20, date_at as u32);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(format!("{}\0", date).as_bytes());
        let mut seg = b"Exif\0\0".to_vec();
        seg.extend_from_slice(&t);
        let mut out = vec![0xff, 0xe1];
        out.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&seg);
        out
    }

    /// A small TIFF RAW in the shape of a NEF: IFD0 (Make, Orientation, a
    /// JPEG preview, the raw strip, an Exif pointer), an Exif IFD with the
    /// date, then the preview and `raw_len` bytes of "sensor data".
    pub fn raw_bytes(preview: &[u8], raw_len: usize, date: &str, model: &str, orientation: u16) -> Vec<u8> {
        let make = b"NIKON CORPORATION\0";
        let mut model_z = format!("{}\0", model);
        while model_z.len() < 8 {
            model_z.push('\0'); // (more than 4 bytes: stored by offset, as written here)
        }
        let n = 8u16;
        let ifd0_end = 8 + 2 + n as usize * 12 + 4;
        let make_at = ifd0_end;
        let model_at = make_at + make.len();
        let exif_at = model_at + model_z.len();
        let date_at = exif_at + 2 + 12 + 4;
        let prev_at = (date_at + 20 + 15) / 16 * 16;
        let raw_at = prev_at + preview.len();
        let mut t = Vec::new();
        t.extend_from_slice(b"II*\0");
        t.extend_from_slice(&8u32.to_le_bytes());
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, v: u32| {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&typ.to_le_bytes());
            t.extend_from_slice(&count.to_le_bytes());
            t.extend_from_slice(&v.to_le_bytes());
        };
        t.extend_from_slice(&n.to_le_bytes());
        entry(&mut t, 0x010f, 2, make.len() as u32, make_at as u32);
        entry(&mut t, 0x0110, 2, model_z.len() as u32, model_at as u32);
        entry(&mut t, 0x0111, 4, 1, raw_at as u32);
        entry(&mut t, 0x0112, 3, 1, orientation as u32);
        entry(&mut t, 0x0117, 4, 1, raw_len as u32);
        entry(&mut t, 0x0201, 4, 1, prev_at as u32);
        entry(&mut t, 0x0202, 4, 1, preview.len() as u32);
        entry(&mut t, 0x8769, 4, 1, exif_at as u32);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(make);
        t.extend_from_slice(model_z.as_bytes());
        t.extend_from_slice(&1u16.to_le_bytes());
        entry(&mut t, 0x9003, 2, 20, date_at as u32);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(format!("{}\0", date).as_bytes());
        t.resize(prev_at, 0);
        t.extend_from_slice(preview);
        t.extend((0..raw_len).map(|i| (i * 31 % 251) as u8));
        t
    }

    fn card_with(files: &[(usize, &[u8])], size: usize) -> Vec<u8> {
        let mut card: Vec<u8> = (0..size).map(|i| ((i * 7919) % 253) as u8).collect();
        for (at, f) in files {
            card[*at..*at + f.len()].copy_from_slice(f);
        }
        card
    }

    #[test]
    fn finds_a_jpeg_and_its_end() {
        let j = jpeg_bytes(640, 480, "2024:06:01 10:00:00", 6, "X100", false);
        let card = card_with(&[(4096, &j)], 1 << 20);
        let c = jpeg(&card, 4096).expect("a JPEG");
        assert_eq!(c.len, j.len() as u64);
        assert!(!c.partial);
        assert_eq!((c.pics[0].w, c.pics[0].h), (640, 480));
        assert_eq!(c.exif.date.as_deref(), Some("2024:06:01 10:00:00"));
        assert_eq!(c.exif.orientation, 6);
        assert_eq!(c.exif.model.as_deref(), Some("X100"));
    }

    #[test]
    fn mpf_previews_are_part_of_the_file() {
        let j = jpeg_bytes(800, 600, "2024:06:01 10:00:00", 1, "Z6", true);
        let card = card_with(&[(512, &j)], 1 << 20);
        let c = jpeg(&card, 512).expect("a JPEG");
        assert_eq!(c.len, j.len() as u64, "the MPF preview is inside the file's length");
        assert_eq!(c.pics.len(), 2);
        assert_eq!((c.pics[0].w, c.pics[0].h), (400, 300));
        assert_eq!(c.pics[1].off, 512);
    }

    #[test]
    fn a_broken_off_jpeg_is_partial() {
        let j = jpeg_bytes(1600, 1200, "2024:06:01 10:00:00", 1, "X", false);
        let cut = j.len() * 2 / 3;
        // the next file starts where this one broke off
        let next = jpeg_bytes(400, 300, "2024:06:01 10:00:01", 1, "X", false);
        let mut card = card_with(&[(0, &j[..cut])], 4 << 20);
        let at = (cut + 511) / 512 * 512;
        card[cut..at].fill(0);
        card[at..at + next.len()].copy_from_slice(&next);
        let c = jpeg(&card, 0);
        if j.len() - cut > 64 << 10 || cut > 64 << 10 {
            let c = c.expect("partial JPEG");
            assert!(c.partial);
            assert!(c.len <= at as u64);
        }
        assert_eq!(jpeg(&card, at as u64).unwrap().len, next.len() as u64);
    }

    #[test]
    fn erased_flash_after_a_broken_jpeg_is_not_part_of_it() {
        let j = jpeg_bytes(1600, 1200, "2024:06:01 10:00:00", 1, "X", false);
        let cut = j.len() / 2;
        let mut card = vec![0xffu8; 8 << 20];
        card[..cut].copy_from_slice(&j[..cut]);
        if let Some(c) = jpeg(&card, 0) {
            assert!(c.partial);
            assert!(c.len <= cut as u64 + 2, "it ends where the erased flash starts, not {} bytes on", c.len);
        }
    }

    #[test]
    fn small_and_fake_jpegs_are_not_photos() {
        let tiny = jpeg_bytes(160, 120, "2024:06:01 10:00:00", 1, "X", false);
        let card = card_with(&[(0, &tiny)], 1 << 20);
        assert!(jpeg(&card, 0).is_none());
        let mut junk = vec![0xff, 0xd8, 0xff, 0xe0, 0, 16];
        junk.extend((0..4000).map(|i| (i % 200) as u8));
        let card = card_with(&[(0, &junk)], 1 << 20);
        assert!(jpeg(&card, 0).is_none());
        assert_eq!(signature(&[0u8; 16]), None);
    }

    #[test]
    fn finds_a_raw_and_its_preview() {
        let preview = jpeg_bytes(1200, 800, "2024:06:01 10:00:00", 1, "Z6", false);
        let raw = raw_bytes(&preview, 600_000, "2024:06:01 10:00:00", "Z6", 8);
        let card = card_with(&[(8192, &raw)], 2 << 20);
        assert_eq!(signature(&card[8192..8208]), Some(Sig::Tiff));
        let c = tiff(&card, 8192).expect("a RAW");
        assert_eq!(c.len, raw.len() as u64);
        assert_eq!(c.ext, "NEF");
        assert_eq!(c.pics.len(), 1);
        assert_eq!((c.pics[0].w, c.pics[0].h), (1200, 800));
        assert_eq!(c.exif.date.as_deref(), Some("2024:06:01 10:00:00"));
        assert_eq!(c.exif.orientation, 8);
    }
}
