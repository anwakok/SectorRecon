//! Raw NTFS `$MFT` scanner: reads the table in large sequential chunks, parses records in
//! parallel, then rebuilds the directory tree. Every on-disk byte is treated as untrusted.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::Mutex;

use super::walker::filetime_100ns_to_unix_ms;
use super::{NormalizedScanRoot, ScanProgressCounters, VolumeProfile};
use crate::arena::{
    FlatTreeArena, PreparedChildBatch, ScannerEngineKind, NODE_FLAG_CLOUD_UNHYDRATED,
    NODE_FLAG_COMPRESSED, NODE_FLAG_HARDLINK_DUP, NODE_FLAG_HIDDEN, NODE_FLAG_IS_DIR,
    NODE_FLAG_REPARSE, NODE_FLAG_SPARSE, NODE_FLAG_SYSTEM,
};
use crate::error::ScanError;

const CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ATTRIBUTE_LIST_BYTES: u64 = 1024 * 1024;
const ROOT_RECORD: u32 = 5;
const FIXUP_STRIDE: usize = 512;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE_POINT: u32 = 0xC0;
const ATTR_END: u32 = 0xFFFF_FFFF;

const RECORD_IN_USE: u16 = 0x1;
const RECORD_IS_DIR: u16 = 0x2;
const NAMESPACE_DOS: u8 = 2;
/// Compressed (low byte) or sparse (0x8000): the attribute then carries a "total allocated" field.
const DATA_COMPRESSED_OR_SPARSE: u16 = 0x80FF;

const FA_HIDDEN: u32 = 0x2;
const FA_SYSTEM: u32 = 0x4;
const FA_SPARSE: u32 = 0x200;
const FA_COMPRESSED: u32 = 0x800;
const FA_RECALL_ON_OPEN: u32 = 0x4_0000;
const TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;
const TAG_WOF: u32 = 0x8000_0017;

/// Positional reads from a volume. Abstracted so tests can use an in-memory image.
pub trait VolumeReader: Sync {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

struct VolumeHandle(File);

impl VolumeReader for VolumeHandle {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = self.0.seek_read(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
}

fn corrupt(what: &str) -> ScanError {
    ScanError::Io(format!("Unsupported or damaged NTFS structure: {what}"))
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// Splits an NTFS file reference into (record number, sequence number).
fn split_ref(reference: u64) -> (u64, u16) {
    (reference & 0xFFFF_FFFF_FFFF, (reference >> 48) as u16)
}

struct Geometry {
    cluster: u64,
    record: usize,
    mft_lcn: u64,
    volume_clusters: u64,
}

fn parse_boot_sector(b: &[u8]) -> Option<Geometry> {
    if b.get(3..11)? != b"NTFS    " {
        return None;
    }
    let sector = u64::from(u16_at(b, 0x0B)?);
    if !sector.is_power_of_two() || !(512..=4096).contains(&sector) {
        return None;
    }
    let spc_raw = *b.get(0x0D)?;
    let sectors_per_cluster = if spc_raw <= 0x80 {
        u64::from(spc_raw)
    } else {
        1u64.checked_shl(256 - u32::from(spc_raw))?
    };
    let cluster = sector.checked_mul(sectors_per_cluster)?;
    if !cluster.is_power_of_two() || cluster > 2 * 1024 * 1024 {
        return None;
    }
    let rec_raw = *b.get(0x40)? as i8;
    let record = if rec_raw > 0 {
        cluster.checked_mul(rec_raw as u64)?
    } else {
        1u64.checked_shl(-i32::from(rec_raw) as u32)?
    };
    if !record.is_power_of_two() || !(512..=65_536).contains(&record) {
        return None;
    }
    Some(Geometry {
        cluster,
        record: record as usize,
        mft_lcn: u64_at(b, 0x30)?,
        volume_clusters: u64_at(b, 0x28)?.checked_mul(sector)? / cluster,
    })
}

/// Validates and applies the Update Sequence Array. Returns false for torn or malformed records.
fn apply_fixup(rec: &mut [u8]) -> bool {
    let (Some(off), Some(count)) = (u16_at(rec, 4), u16_at(rec, 6)) else {
        return false;
    };
    let (off, count) = (usize::from(off), usize::from(count));
    if count != rec.len() / FIXUP_STRIDE + 1 || off < 0x28 || off + count * 2 > FIXUP_STRIDE - 2 {
        return false;
    }
    let usn = [rec[off], rec[off + 1]];
    for i in 1..count {
        let tail = i * FIXUP_STRIDE - 2;
        if rec[tail..tail + 2] != usn {
            return false;
        }
        let saved = off + i * 2;
        rec.copy_within(saved..saved + 2, tail);
    }
    true
}

struct Attr<'a> {
    kind: u32,
    raw: &'a [u8],
}

impl<'a> Attr<'a> {
    fn is_non_resident(&self) -> bool {
        self.raw[8] != 0
    }

    fn name_bytes(&self) -> Option<&'a [u8]> {
        let len = usize::from(self.raw[9]) * 2;
        let off = usize::from(u16_at(self.raw, 0x0A)?);
        self.raw.get(off..off + len)
    }

    fn is_unnamed(&self) -> bool {
        self.raw[9] == 0
    }

    fn is_named(&self, expected: &str) -> bool {
        self.name_bytes().is_some_and(|n| {
            n.chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .eq(expected.encode_utf16())
        })
    }

    fn resident_value(&self) -> Option<&'a [u8]> {
        if self.is_non_resident() {
            return None;
        }
        let len = u32_at(self.raw, 0x10)? as usize;
        let off = usize::from(u16_at(self.raw, 0x14)?);
        self.raw.get(off..off + len)
    }

    /// (logical, allocated) of this stream, or None for a continuation extent (lowest VCN > 0),
    /// whose size fields are not meaningful. Resident data occupies no extra clusters.
    fn stream_size(&self) -> Option<(u64, u64)> {
        if !self.is_non_resident() {
            return Some((self.resident_value()?.len() as u64, 0));
        }
        if u64_at(self.raw, 0x10)? != 0 {
            return None;
        }
        let allocated_off = if u16_at(self.raw, 0x0C)? & DATA_COMPRESSED_OR_SPARSE != 0 {
            0x40
        } else {
            0x28
        };
        Some((u64_at(self.raw, 0x30)?, u64_at(self.raw, allocated_off)?))
    }
}

/// Walks the attributes of a fixed-up record. Returns false if the attribute chain is malformed.
fn for_each_attr<'a>(rec: &'a [u8], mut f: impl FnMut(Attr<'a>)) -> bool {
    let (Some(first), Some(used)) = (u16_at(rec, 0x14), u32_at(rec, 0x18)) else {
        return false;
    };
    let body = &rec[..(used as usize).min(rec.len())];
    let mut off = usize::from(first);
    loop {
        let Some(kind) = u32_at(body, off) else {
            return false;
        };
        if kind == ATTR_END {
            return true;
        }
        let Some(len) = u32_at(body, off + 4).map(|l| l as usize) else {
            return false;
        };
        if len < 0x18 || len % 8 != 0 {
            return false;
        }
        let Some(raw) = body.get(off..off + len) else {
            return false;
        };
        f(Attr { kind, raw });
        off += len;
    }
}

#[derive(Clone, Copy, Debug)]
struct Run {
    lcn: u64,
    clusters: u64,
}

/// Decodes the mapping pairs of a non-resident attribute. Sparse runs are rejected: this is only
/// used for `$MFT` itself and its attribute list, which are always fully allocated.
fn decode_runs(attr: &Attr, geo: &Geometry, out: &mut Vec<Run>) -> Option<()> {
    let mut pairs = attr.raw.get(usize::from(u16_at(attr.raw, 0x20)?)..)?;
    let mut lcn = 0i64;
    loop {
        let (&header, rest) = pairs.split_first()?;
        if header == 0 {
            return Some(());
        }
        let len_size = usize::from(header & 0x0F);
        let off_size = usize::from(header >> 4);
        if !(1..=8).contains(&len_size) || !(1..=8).contains(&off_size) {
            return None;
        }
        let len_bytes = rest.get(..len_size)?;
        let off_bytes = rest.get(len_size..len_size + off_size)?;
        pairs = &rest[len_size + off_size..];

        let mut len_buf = [0u8; 8];
        len_buf[..len_size].copy_from_slice(len_bytes);
        let clusters = u64::from_le_bytes(len_buf);

        let sign = if off_bytes[off_size - 1] & 0x80 != 0 { 0xFF } else { 0 };
        let mut off_buf = [sign; 8];
        off_buf[..off_size].copy_from_slice(off_bytes);
        lcn = lcn.checked_add(i64::from_le_bytes(off_buf))?;

        let start = u64::try_from(lcn).ok()?;
        if clusters == 0 || start.checked_add(clusters)? > geo.volume_clusters {
            return None;
        }
        out.push(Run {
            lcn: start,
            clusters,
        });
    }
}

fn runs_bytes(runs: &[Run], geo: &Geometry) -> Option<u64> {
    runs.iter()
        .try_fold(0u64, |acc, r| acc.checked_add(r.clusters))?
        .checked_mul(geo.cluster)
}

/// Reads `buf.len()` bytes at logical offset `pos` of a stream described by `runs`.
fn read_stream(
    reader: &dyn VolumeReader,
    geo: &Geometry,
    runs: &[Run],
    pos: u64,
    buf: &mut [u8],
) -> Result<(), ScanError> {
    let mut run_start = 0u64;
    let mut done = 0usize;
    for run in runs {
        let run_len = run.clusters * geo.cluster;
        while done < buf.len() {
            let want = pos + done as u64;
            if want < run_start || want >= run_start + run_len {
                break;
            }
            let inside = want - run_start;
            let take = usize::try_from(run_len - inside)
                .unwrap_or(usize::MAX)
                .min(buf.len() - done);
            reader.read_exact_at(run.lcn * geo.cluster + inside, &mut buf[done..done + take])?;
            done += take;
        }
        if done == buf.len() {
            return Ok(());
        }
        run_start += run_len;
    }
    Err(corrupt("read beyond the end of a stream"))
}

struct MftLayout {
    runs: Vec<Run>,
    valid_bytes: u64,
}

/// Locates every extent of `$MFT` from its own record 0, following its attribute list when the
/// table is so fragmented that its extents spill into extension records.
fn load_mft_layout(reader: &dyn VolumeReader, geo: &Geometry) -> Result<MftLayout, ScanError> {
    // Aligned to whole clusters (and records) so raw volume reads stay sector-aligned.
    let block = geo.cluster.max(geo.record as u64);
    let mut buf = vec![0u8; block as usize];
    if geo.mft_lcn >= geo.volume_clusters {
        return Err(corrupt("$MFT location"));
    }
    reader.read_exact_at(geo.mft_lcn * geo.cluster, &mut buf)?;
    let rec0 = &mut buf[..geo.record];
    if !rec0.starts_with(b"FILE") || !apply_fixup(rec0) {
        return Err(corrupt("$MFT record 0"));
    }

    let mut runs = Vec::new();
    let mut valid_bytes = None;
    let mut attribute_list: Option<Vec<u8>> = None;
    let mut list_runs: Option<(Vec<Run>, u64)> = None;
    let mut damaged = false;
    let chain_ok = for_each_attr(rec0, |attr| match attr.kind {
        ATTR_DATA if attr.is_unnamed() && attr.is_non_resident() => {
            if u64_at(attr.raw, 0x10) == Some(0) {
                valid_bytes = u64_at(attr.raw, 0x38);
                damaged |= decode_runs(&attr, geo, &mut runs).is_none();
            }
        }
        ATTR_ATTRIBUTE_LIST => {
            if let Some(value) = attr.resident_value() {
                attribute_list = Some(value.to_vec());
            } else {
                let mut r = Vec::new();
                let size = u64_at(attr.raw, 0x30).unwrap_or(u64::MAX);
                damaged |=
                    size > MAX_ATTRIBUTE_LIST_BYTES || decode_runs(&attr, geo, &mut r).is_none();
                list_runs = Some((r, size));
            }
        }
        _ => {}
    });
    let valid_bytes = valid_bytes.ok_or_else(|| corrupt("$MFT size"))?;
    if !chain_ok || damaged || runs.is_empty() {
        return Err(corrupt("$MFT extents"));
    }

    if let Some((r, size)) = list_runs {
        let total = runs_bytes(&r, geo).ok_or_else(|| corrupt("$MFT attribute list"))?;
        if size > total {
            return Err(corrupt("$MFT attribute list"));
        }
        let mut list = vec![0u8; size.next_multiple_of(geo.cluster) as usize];
        read_stream(reader, geo, &r, 0, &mut list)?;
        list.truncate(size as usize);
        attribute_list = Some(list);
    }

    if let Some(list) = attribute_list {
        let mut parts: Vec<(u64, u64)> = Vec::new();
        let mut off = 0usize;
        while let (Some(kind), Some(len)) = (u32_at(&list, off), u16_at(&list, off + 4)) {
            if len < 0x18 {
                break;
            }
            if kind == ATTR_DATA && list.get(off + 6) == Some(&0) {
                if let (Some(vcn), Some(reference)) =
                    (u64_at(&list, off + 8), u64_at(&list, off + 0x10))
                {
                    let (number, _) = split_ref(reference);
                    if number != 0 {
                        parts.push((vcn, number));
                    }
                }
            }
            off += usize::from(len);
        }
        parts.sort_unstable();
        parts.dedup();

        for (vcn, number) in parts {
            let known = runs_bytes(&runs, geo).ok_or_else(|| corrupt("$MFT extents"))?;
            if vcn.checked_mul(geo.cluster) != Some(known) {
                return Err(corrupt("$MFT extent order"));
            }
            let pos = number
                .checked_mul(geo.record as u64)
                .ok_or_else(|| corrupt("$MFT extension record"))?;
            let block_pos = pos / block * block;
            read_stream(reader, geo, &runs, block_pos, &mut buf)?;
            let start = (pos - block_pos) as usize;
            let rec = &mut buf[start..start + geo.record];
            if !rec.starts_with(b"FILE")
                || !apply_fixup(rec)
                || u64_at(rec, 0x20).map(|r| split_ref(r).0) != Some(0)
            {
                return Err(corrupt("$MFT extension record"));
            }
            let mut found = false;
            for_each_attr(rec, |attr| {
                if attr.kind == ATTR_DATA
                    && attr.is_unnamed()
                    && attr.is_non_resident()
                    && u64_at(attr.raw, 0x10) == Some(vcn)
                {
                    found = decode_runs(&attr, geo, &mut runs).is_some();
                }
            });
            if !found {
                return Err(corrupt("$MFT extension record"));
            }
        }
    }

    match runs_bytes(&runs, geo) {
        Some(total) if valid_bytes <= total && runs.len() <= u32::MAX as usize => {}
        _ => return Err(corrupt("$MFT is larger than its extents")),
    }
    // Overlapping extents could otherwise claim more table than the volume can hold.
    if valid_bytes / geo.cluster > geo.volume_clusters {
        return Err(corrupt("$MFT size"));
    }
    Ok(MftLayout { runs, valid_bytes })
}

const ST_IN_USE: u8 = 1;
const ST_DIR: u8 = 2;
const ST_DATA: u8 = 4;
const ST_WOF: u8 = 8;
const ST_INFO: u8 = 16;

/// What one record contributes to a file. Extension records contribute to their base record.
#[derive(Clone, Copy, Default)]
struct RecordMeta {
    logical: u64,
    allocated: u64,
    wof_allocated: u64,
    mtime_ms: u64,
    attrs: u32,
    reparse_tag: u32,
    seq: u16,
    state: u8,
}

impl RecordMeta {
    fn has(&self, bits: u8) -> bool {
        self.state & bits == bits
    }

    fn absorb(&mut self, part: &RecordMeta) {
        if part.has(ST_DATA) {
            self.logical = part.logical;
            self.allocated = part.allocated;
        }
        if part.has(ST_WOF) {
            self.wof_allocated = part.wof_allocated;
        }
        if part.has(ST_INFO) {
            self.mtime_ms = part.mtime_ms;
            self.attrs = part.attrs;
        }
        if part.reparse_tag != 0 {
            self.reparse_tag = part.reparse_tag;
        }
        self.state |= part.state & (ST_DATA | ST_WOF | ST_INFO);
    }

    /// Size on disk. WOF (`compact /exe`) keeps the real bytes in a named stream while the
    /// unnamed stream is an empty sparse placeholder.
    fn size_on_disk(&self) -> u64 {
        if self.has(ST_WOF) {
            self.allocated.saturating_add(self.wof_allocated)
        } else {
            self.allocated
        }
    }
}

#[derive(Clone, Copy)]
struct Link {
    owner: u32,
    parent: u32,
    name_off: u32,
    owner_seq: u16,
    parent_seq: u16,
    name_len: u8,
}

#[derive(Default)]
struct WorkerOutput {
    bases: Vec<(u32, RecordMeta)>,
    extensions: Vec<(u32, RecordMeta)>,
    links: Vec<Link>,
    names: Vec<u16>,
    errors: u64,
}

fn parse_record(rec: &mut [u8], number: u32, out: &mut WorkerOutput) {
    if rec.starts_with(&[0; 4]) {
        return;
    }
    let flags = u16_at(rec, 0x16).unwrap_or(0);
    if rec.starts_with(b"FILE") && flags & RECORD_IN_USE == 0 {
        return;
    }
    if !rec.starts_with(b"FILE") || !apply_fixup(rec) {
        out.errors += 1;
        return;
    }

    let own_seq = u16_at(rec, 0x10).unwrap_or(0);
    let base_ref = u64_at(rec, 0x20).unwrap_or(0);
    let (owner, owner_seq) = if base_ref == 0 {
        (number, own_seq)
    } else {
        let (base, seq) = split_ref(base_ref);
        match u32::try_from(base) {
            Ok(b) => (b, seq),
            Err(_) => {
                out.errors += 1;
                return;
            }
        }
    };

    let mut meta = RecordMeta {
        seq: owner_seq,
        state: ST_IN_USE | if flags & RECORD_IS_DIR != 0 { ST_DIR } else { 0 },
        ..RecordMeta::default()
    };
    let WorkerOutput { links, names, .. } = out;
    let mut names_full = false;
    let chain_ok = for_each_attr(rec, |attr| match attr.kind {
        ATTR_STANDARD_INFORMATION => {
            if let Some(v) = attr.resident_value() {
                if let (Some(mtime), Some(attrs)) = (u64_at(v, 8), u32_at(v, 0x20)) {
                    meta.mtime_ms = filetime_100ns_to_unix_ms(mtime as i64);
                    meta.attrs = attrs;
                    meta.state |= ST_INFO;
                }
            }
        }
        ATTR_FILE_NAME => {
            let Some(v) = attr.resident_value() else { return };
            let (Some(parent_ref), Some(&len), Some(&namespace)) =
                (u64_at(v, 0), v.get(0x40), v.get(0x41))
            else {
                return;
            };
            if namespace == NAMESPACE_DOS || len == 0 {
                return;
            }
            let Some(raw) = v.get(0x42..0x42 + usize::from(len) * 2) else {
                return;
            };
            let (parent, parent_seq) = split_ref(parent_ref);
            let (Ok(parent), Ok(name_off)) =
                (u32::try_from(parent), u32::try_from(names.len()))
            else {
                names_full = true;
                return;
            };
            names.extend(raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])));
            links.push(Link {
                owner,
                parent,
                name_off,
                owner_seq,
                parent_seq,
                name_len: len,
            });
        }
        ATTR_DATA if attr.is_unnamed() => {
            if let Some((logical, allocated)) = attr.stream_size() {
                meta.logical = logical;
                meta.allocated = allocated;
                meta.state |= ST_DATA;
            }
        }
        ATTR_DATA if attr.is_named("WofCompressedData") => {
            if let Some((_, allocated)) = attr.stream_size() {
                meta.wof_allocated = allocated;
                meta.state |= ST_WOF;
            }
        }
        ATTR_REPARSE_POINT => {
            if let Some(tag) = attr.resident_value().and_then(|v| u32_at(v, 0)) {
                meta.reparse_tag = tag;
            }
        }
        _ => {}
    });
    if !chain_ok || names_full {
        out.errors += 1;
    }
    if base_ref == 0 {
        out.bases.push((number, meta));
    } else {
        out.extensions.push((owner, meta));
    }
}

fn read_and_parse(
    reader: &dyn VolumeReader,
    geo: &Geometry,
    layout: &MftLayout,
    threads: usize,
    cancel: &AtomicBool,
    progress: &ScanProgressCounters,
) -> Result<Vec<WorkerOutput>, ScanError> {
    let record = geo.record as u64;
    let table_bytes = layout.valid_bytes / record * record;
    let mapped = runs_bytes(&layout.runs, geo).ok_or_else(|| corrupt("$MFT extents"))?;
    let next_chunk = AtomicU64::new(0);
    let outputs = Mutex::new(Vec::with_capacity(threads));
    let failure: Mutex<Option<ScanError>> = Mutex::new(None);
    let stop = AtomicBool::new(false);

    let worker = || {
        let mut out = WorkerOutput::default();
        let mut buf = vec![0u8; CHUNK_BYTES.min(mapped) as usize];
        // Chunks are claimed in order, so rotational disks still see near-sequential reads.
        while !stop.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
            let pos = next_chunk.fetch_add(1, Ordering::Relaxed) * CHUNK_BYTES;
            if pos >= table_bytes {
                break;
            }
            let useful = (table_bytes - pos).min(CHUNK_BYTES);
            let read_len = useful.next_multiple_of(geo.cluster).min(mapped - pos);
            let chunk = &mut buf[..read_len as usize];
            if let Err(e) = read_stream(reader, geo, &layout.runs, pos, chunk) {
                failure.lock().get_or_insert(e);
                stop.store(true, Ordering::Relaxed);
                break;
            }

            let (base_from, ext_from) = (out.bases.len(), out.extensions.len());
            for (i, rec) in chunk[..useful as usize]
                .chunks_exact_mut(geo.record)
                .enumerate()
            {
                parse_record(rec, (pos / record) as u32 + i as u32, &mut out);
            }

            let (mut files, mut dirs, mut logical, mut allocated) = (0u64, 0u64, 0u64, 0u64);
            for (_, m) in &out.bases[base_from..] {
                if m.has(ST_DIR) {
                    dirs += 1;
                } else {
                    files += 1;
                }
            }
            for (_, m) in out.bases[base_from..]
                .iter()
                .chain(&out.extensions[ext_from..])
            {
                logical = logical.saturating_add(m.logical);
                allocated = allocated.saturating_add(m.size_on_disk());
            }
            progress.files_scanned.fetch_add(files, Ordering::Relaxed);
            progress.dirs_scanned.fetch_add(dirs, Ordering::Relaxed);
            progress.logical_bytes.fetch_add(logical, Ordering::Relaxed);
            progress
                .allocated_bytes
                .fetch_add(allocated, Ordering::Relaxed);
        }
        outputs.lock().push(out);
    };

    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(worker);
        }
    });

    if cancel.load(Ordering::Acquire) {
        return Err(ScanError::Cancelled);
    }
    match failure.into_inner() {
        Some(e) => Err(e),
        None => Ok(outputs.into_inner()),
    }
}

fn build_arena(
    outputs: Vec<WorkerOutput>,
    record_count: usize,
    root: &NormalizedScanRoot,
    cancel: &AtomicBool,
    progress: &ScanProgressCounters,
) -> Result<FlatTreeArena, ScanError> {
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed) {
            Err(ScanError::Cancelled)
        } else {
            Ok(())
        }
    };

    let mut errors = 0u64;
    let mut records = vec![RecordMeta::default(); record_count];
    for out in &outputs {
        check_cancel()?;
        errors += out.errors;
        for &(number, meta) in &out.bases {
            if let Some(slot) = records.get_mut(number as usize) {
                *slot = meta;
            }
        }
    }

    let mut links: Vec<Link> = Vec::with_capacity(outputs.iter().map(|o| o.links.len()).sum());
    let mut names: Vec<u16> = Vec::with_capacity(outputs.iter().map(|o| o.names.len()).sum());
    for out in outputs {
        check_cancel()?;
        for (owner, part) in &out.extensions {
            match records.get_mut(*owner as usize) {
                Some(base) if base.has(ST_IN_USE) && base.seq == part.seq => base.absorb(part),
                _ => errors += 1,
            }
        }
        let shift = u32::try_from(names.len())
            .ok()
            .filter(|s| s.checked_add(out.names.len() as u32).is_some())
            .ok_or_else(|| ScanError::CapacityExceeded("MFT name pool exceeded".into()))?;
        names.extend_from_slice(&out.names);
        links.extend(out.links.iter().map(|l| Link {
            name_off: l.name_off + shift,
            ..*l
        }));
    }

    if !records
        .get(ROOT_RECORD as usize)
        .is_some_and(|r| r.has(ST_IN_USE | ST_DIR))
    {
        return Err(corrupt("root directory record"));
    }

    // A link counts only if both ends are live and their sequence numbers match; a mismatch means
    // the record was reused, for example by a file deleted while the table was being read.
    let is_live = |l: &Link| {
        records
            .get(l.parent as usize)
            .is_some_and(|p| p.has(ST_IN_USE | ST_DIR) && p.seq == l.parent_seq)
            && records
                .get(l.owner as usize)
                .is_some_and(|o| o.has(ST_IN_USE) && o.seq == l.owner_seq)
    };
    check_cancel()?;
    links.retain(|l| l.owner != ROOT_RECORD);
    let expected_links = links.len();
    links.retain(is_live);
    if links.len() >= u32::MAX as usize {
        return Err(ScanError::CapacityExceeded("Too many MFT links".into()));
    }

    // Group link indices by parent record (counting sort).
    check_cancel()?;
    let mut starts = vec![0u32; record_count + 1];
    for l in &links {
        starts[l.parent as usize + 1] += 1;
    }
    for i in 0..record_count {
        starts[i + 1] += starts[i];
    }
    let mut link_counts = vec![0u8; record_count];
    for l in &links {
        let count = &mut link_counts[l.owner as usize];
        *count = count.saturating_add(1);
    }
    let mut cursor = starts.clone();
    let mut by_parent = vec![0u32; links.len()];
    for (i, l) in links.iter().enumerate() {
        let slot = &mut cursor[l.parent as usize];
        by_parent[*slot as usize] = i as u32;
        *slot += 1;
    }
    drop(cursor);

    let mut arena = FlatTreeArena::with_capacity(
        root.display_path.clone(),
        root.extended_wide.clone(),
        ScannerEngineKind::NtfsMft,
        links.len() + 1,
    )?;
    // Breadth-first from the root keeps the arena's `parent_id < child_id` invariant.
    let mut placed = vec![false; record_count];
    placed[ROOT_RECORD as usize] = true;
    let mut attached = 0usize;
    let mut queue: VecDeque<(u32, u32)> = VecDeque::from([(ROOT_RECORD, 0)]);
    let mut batch = PreparedChildBatch::with_capacity(64);
    let mut child_dirs: Vec<(u32, u32)> = Vec::new();
    // (record, position in the batch) of files with more than one name, and all of them so far.
    let mut linked: Vec<(u32, u32)> = Vec::new();
    let mut hard_links: Vec<(u128, u32)> = Vec::new();

    while let Some((record, node_id)) = queue.pop_front() {
        check_cancel()?;
        batch.clear();
        child_dirs.clear();
        linked.clear();
        let range = starts[record as usize] as usize..starts[record as usize + 1] as usize;
        for &link_idx in &by_parent[range] {
            let link = &links[link_idx as usize];
            let meta = &records[link.owner as usize];
            let already_placed = std::mem::replace(&mut placed[link.owner as usize], true);
            let is_dir = meta.has(ST_DIR);
            if is_dir && already_placed {
                continue;
            }
            attached += 1;

            let mut flags = 0u16;
            for (attr, flag) in [
                (FA_HIDDEN, NODE_FLAG_HIDDEN),
                (FA_SYSTEM, NODE_FLAG_SYSTEM),
                (FA_COMPRESSED, NODE_FLAG_COMPRESSED),
                (FA_SPARSE, NODE_FLAG_SPARSE),
                (FA_RECALL_ON_OPEN, NODE_FLAG_CLOUD_UNHYDRATED),
            ] {
                if meta.attrs & attr != 0 {
                    flags |= flag;
                }
            }
            if meta.reparse_tag != 0 && meta.reparse_tag != TAG_WOF {
                flags |= NODE_FLAG_REPARSE;
            }

            let (mut logical, mut allocated) = (0, 0);
            if is_dir {
                flags |= NODE_FLAG_IS_DIR;
                child_dirs.push((link.owner, batch.items.len() as u32));
            } else if meta.reparse_tag & TAG_NAME_SURROGATE_BIT == 0 {
                logical = meta.logical;
                if link_counts[link.owner as usize] > 1 {
                    linked.push((link.owner, batch.items.len() as u32));
                }
                if already_placed {
                    flags |= NODE_FLAG_HARDLINK_DUP;
                } else {
                    allocated = meta.size_on_disk();
                }
            }

            let start = link.name_off as usize;
            let name = &names[start..start + usize::from(link.name_len)];
            batch.push_entry(name, logical, allocated, meta.mtime_ms, flags)?;
        }
        let base_id = arena.append_prepared_batch(node_id, &batch)?;
        hard_links.extend(linked.iter().map(|&(rec, off)| (u128::from(rec), base_id + off)));
        queue.extend(child_dirs.iter().map(|&(rec, off)| (rec, base_id + off)));
    }

    arena.canonicalize_hard_links(hard_links);
    errors += (expected_links - attached) as u64;
    progress.error_count.fetch_add(errors, Ordering::Relaxed);
    Ok(arena)
}

/// Scans a whole NTFS volume through `reader`.
pub fn scan_mft(
    reader: &dyn VolumeReader,
    root: &NormalizedScanRoot,
    threads: usize,
    cancel: &AtomicBool,
    progress: &ScanProgressCounters,
) -> Result<FlatTreeArena, ScanError> {
    let mut boot = vec![0u8; 4096];
    reader.read_exact_at(0, &mut boot)?;
    let geo = parse_boot_sector(&boot).ok_or_else(|| corrupt("boot sector"))?;
    let layout = load_mft_layout(reader, &geo)?;
    let record_count = layout.valid_bytes / geo.record as u64;
    if record_count >= u64::from(u32::MAX) {
        return Err(ScanError::CapacityExceeded("Too many MFT records".into()));
    }
    let outputs = read_and_parse(reader, &geo, &layout, threads, cancel, progress)?;
    build_arena(outputs, record_count as usize, root, cancel, progress)
}

pub fn scan_ntfs_volume_mft(
    drive_letter: char,
    root: &NormalizedScanRoot,
    profile: &VolumeProfile,
    cancel: &AtomicBool,
    progress: &ScanProgressCounters,
) -> Result<FlatTreeArena, ScanError> {
    const SHARE_READ_WRITE_DELETE: u32 = 0x7;
    let device = OsString::from(format!("\\\\.\\{}:", drive_letter.to_ascii_uppercase()));
    let file = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_WRITE_DELETE)
        .open(&device)?;
    scan_mft(
        &VolumeHandle(file),
        root,
        profile.recommended_threads,
        cancel,
        progress,
    )
}
