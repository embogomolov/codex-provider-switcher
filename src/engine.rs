//! No Codex state is mutated by `scan`; `copy` only creates new staging files.
use base64::{Engine, engine::general_purpose::STANDARD};
use memchr::{memchr, memrchr};
use rayon::prelude::*;

use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};
use serde_json::{Value, json, value::RawValue};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, Read, Write},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) const BUFFER: usize = 8 * 1024 * 1024;
const SCAN_WINDOW: u64 = 64 * 1024 * 1024;
const ZSTD_SLAB: usize = 1024 * 1024;
pub const COMPRESSION_LEVEL: i32 = 3;

struct ZstdScratch {
    dctx: zstd::zstd_safe::DCtx<'static>,
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
}
impl ZstdScratch {
    fn new() -> Self {
        Self {
            dctx: zstd::zstd_safe::DCtx::create(),
            in_buf: vec![0u8; ZSTD_SLAB],
            out_buf: vec![0u8; ZSTD_SLAB],
        }
    }
}

thread_local! {
    static ZSTD_SCRATCH: RefCell<ZstdScratch> = RefCell::new(ZstdScratch::new());
}

struct ZstdStream<'a> {
    file: &'a File,
    dctx: &'a mut zstd::zstd_safe::DCtx<'static>,
    in_buf: &'a mut [u8],
    out_buf: &'a mut [u8],
    in_pos: usize,
    in_len: usize,
    out_pos: usize,
    out_len: usize,
    eof: bool,
    frame_open: bool,
}
impl<'a> ZstdStream<'a> {
    fn new(file: &'a File, scratch: &'a mut ZstdScratch) -> Result<Self> {
        scratch
            .dctx
            .reset(zstd::zstd_safe::ResetDirective::SessionOnly)
            .map_err(|c| std::io::Error::other(zstd::zstd_safe::get_error_name(c)))?;
        Ok(Self {
            file,
            dctx: &mut scratch.dctx,
            in_buf: &mut scratch.in_buf,
            out_buf: &mut scratch.out_buf,
            in_pos: 0,
            in_len: 0,
            out_pos: 0,
            out_len: 0,
            eof: false,
            frame_open: false,
        })
    }
}
impl Read for ZstdStream<'_> {
    fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
        let avail = self.fill_buf()?;
        let n = avail.len().min(dst.len());
        dst[..n].copy_from_slice(&avail[..n]);
        self.consume(n);
        Ok(n)
    }
}
impl BufRead for ZstdStream<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.out_pos < self.out_len {
            return Ok(&self.out_buf[self.out_pos..self.out_len]);
        }
        self.out_pos = 0;
        self.out_len = 0;
        loop {
            if self.in_pos == self.in_len && !self.eof {
                self.in_pos = 0;
                self.in_len = (&*self.file).read(self.in_buf)?;
                if self.in_len == 0 {
                    self.eof = true;
                }
            }
            if self.in_pos == self.in_len && self.eof {
                if self.frame_open {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "Truncated zstd frame",
                    ));
                }
                return Ok(&[]);
            }
            let mut input =
                zstd::zstd_safe::InBuffer::around(&self.in_buf[self.in_pos..self.in_len]);
            let mut output = zstd::zstd_safe::OutBuffer::around(&mut *self.out_buf);
            let ret = self
                .dctx
                .decompress_stream(&mut output, &mut input)
                .map_err(|c| std::io::Error::other(zstd::zstd_safe::get_error_name(c)))?;
            let consumed = input.pos();
            let produced = output.pos();
            self.in_pos += consumed;
            self.frame_open = ret != 0;
            if produced > 0 {
                self.out_pos = 0;
                self.out_len = produced;
                return Ok(&self.out_buf[..produced]);
            }
            if consumed == 0 {
                return Err(std::io::Error::other("Stalled zstd stream"));
            }
        }
    }
    fn consume(&mut self, amt: usize) {
        self.out_pos = (self.out_pos + amt).min(self.out_len);
    }
}

fn parse_simple_json_string(bytes: &[u8], i: &mut usize) -> Option<(usize, usize)> {
    if bytes.get(*i) != Some(&b'"') {
        return None;
    }
    *i += 1;
    let start = *i;
    while *i < bytes.len() {
        match bytes[*i] {
            b'"' => {
                let end = *i;
                *i += 1;
                return Some((start, end));
            }
            b'\\' => return None,
            _ => *i += 1,
        }
    }
    None
}

fn skip_json_scalar(bytes: &[u8], i: &mut usize) -> bool {
    match bytes.get(*i) {
        Some(&b'"') => {
            *i += 1;
            while *i < bytes.len() {
                match bytes[*i] {
                    b'\\' => *i += 2,
                    b'"' => {
                        *i += 1;
                        return true;
                    }
                    _ => *i += 1,
                }
            }
            false
        }
        Some(&b) if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.') => {
            while *i < bytes.len()
                && (bytes[*i].is_ascii_alphanumeric() || matches!(bytes[*i], b'-' | b'+' | b'.'))
            {
                *i += 1;
            }
            true
        }
        _ => false,
    }
}

/// Fast conservative prefix check: returns `true` only when the record's top-level
/// `"type"` (and for `"event_msg"`, `"payload.type"`) is already visible in the first
/// 512 bytes and proves this line cannot be `session_meta` or `thread_settings_applied`.
fn is_definitely_non_metadata_prefix(line: &[u8]) -> bool {
    let bytes = &line[..line.len().min(512)];
    let skip_ws = |i: &mut usize| {
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
    };
    let mut i = 0;
    skip_ws(&mut i);
    if bytes.get(i) != Some(&b'{') {
        return false;
    }
    i += 1;
    let mut is_event_msg = false;
    loop {
        skip_ws(&mut i);
        let Some((ks, ke)) = parse_simple_json_string(bytes, &mut i) else {
            return false;
        };
        let key = &bytes[ks..ke];
        skip_ws(&mut i);
        if bytes.get(i) != Some(&b':') {
            return false;
        }
        i += 1;
        skip_ws(&mut i);
        if key == b"type" {
            let Some((vs, ve)) = parse_simple_json_string(bytes, &mut i) else {
                return false;
            };
            let val = &bytes[vs..ve];
            if val == b"session_meta" {
                return false;
            }
            if val != b"event_msg" {
                return true;
            }
            is_event_msg = true;
        } else if key == b"payload" && is_event_msg {
            if bytes.get(i) != Some(&b'{') {
                return false;
            }
            i += 1;
            loop {
                skip_ws(&mut i);
                let Some((pks, pke)) = parse_simple_json_string(bytes, &mut i) else {
                    return false;
                };
                let pkey = &bytes[pks..pke];
                skip_ws(&mut i);
                if bytes.get(i) != Some(&b':') {
                    return false;
                }
                i += 1;
                skip_ws(&mut i);
                if pkey == b"type" {
                    let Some((pvs, pve)) = parse_simple_json_string(bytes, &mut i) else {
                        return false;
                    };
                    return &bytes[pvs..pve] != b"thread_settings_applied";
                }
                if !skip_json_scalar(bytes, &mut i) {
                    return false;
                }
                skip_ws(&mut i);
                if bytes.get(i) != Some(&b',') {
                    return false;
                }
                i += 1;
            }
        } else if !skip_json_scalar(bytes, &mut i) {
            return false;
        }
        skip_ws(&mut i);
        if bytes.get(i) != Some(&b',') {
            return false;
        }
        i += 1;
    }
}

fn has_provider_marker(slice: &[u8]) -> bool {
    static META: std::sync::OnceLock<memchr::memmem::Finder<'static>> = std::sync::OnceLock::new();
    static SETTINGS: std::sync::OnceLock<memchr::memmem::Finder<'static>> =
        std::sync::OnceLock::new();
    let meta = META.get_or_init(|| memchr::memmem::Finder::new(b"\"session_meta\""));
    let settings =
        SETTINGS.get_or_init(|| memchr::memmem::Finder::new(b"\"thread_settings_applied\""));
    meta.find(slice).is_some() || settings.find(slice).is_some()
}

fn has_ordinal_key(slice: &[u8]) -> bool {
    static FINDER: std::sync::OnceLock<memchr::memmem::Finder<'static>> =
        std::sync::OnceLock::new();
    FINDER
        .get_or_init(|| memchr::memmem::Finder::new(b"\"ordinal\""))
        .find(slice)
        .is_some()
}

pub(crate) fn find_ordinal_fast(prefix: &[u8]) -> Option<i64> {
    static FINDER: std::sync::OnceLock<memchr::memmem::Finder<'static>> =
        std::sync::OnceLock::new();
    let finder = FINDER.get_or_init(|| memchr::memmem::Finder::new(b"\"ordinal\""));
    let mut at = 0;
    while let Some(pos) = finder.find(&prefix[at..]) {
        let mut i = at + pos + 9;
        while i < prefix.len() && prefix[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < prefix.len() && prefix[i] == b':' {
            i += 1;
            while i < prefix.len() && prefix[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while i < prefix.len() && prefix[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                return std::str::from_utf8(&prefix[start..i])
                    .ok()?
                    .parse::<i64>()
                    .ok();
            }
        }
        at += pos + 1;
    }
    None
}

fn contains_wanted_ordinal(line: &[u8], wanted: &HashSet<i64>) -> bool {
    static FINDER: std::sync::OnceLock<memchr::memmem::Finder<'static>> =
        std::sync::OnceLock::new();
    let finder = FINDER.get_or_init(|| memchr::memmem::Finder::new(b"\"ordinal\""));
    let mut at = 0;
    while let Some(pos) = finder.find(&line[at..]) {
        let mut i = at + pos + 9;
        while i < line.len() && line[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < line.len() && line[i] == b':' {
            i += 1;
            while i < line.len() && line[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while i < line.len() && line[i].is_ascii_digit() {
                i += 1;
            }
            if i > start
                && std::str::from_utf8(&line[start..i])
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .is_some_and(|n| wanted.contains(&n))
            {
                return true;
            }
        }
        at += pos + 1;
    }
    false
}

fn strip_crlf_end(line: &[u8]) -> usize {
    let mut end = line.len();
    if end > 0 && line[end - 1] == b'\n' {
        end -= 1;
    }
    while end > 0 && line[end - 1] == b'\r' {
        end -= 1;
    }
    end
}

#[derive(Clone, Copy, Debug)]
pub struct OffsetQuery {
    pub offset: i64,
    pub ordinal: Option<i64>,
    pub start: bool,
}

pub struct CompressedInspection {
    pub scan: Scan,
    pub matched: Vec<bool>,
}

pub(crate) enum LineRead {
    Eof,
    Complete,
    Oversized,
}

pub(crate) fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> Result<LineRead> {
    buf.clear();
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return if buf.is_empty() {
                Ok(LineRead::Eof)
            } else {
                Err("Incomplete rollout".into())
            };
        }
        if let Some(nl) = memchr(b'\n', avail) {
            let take = nl + 1;
            if buf.len() + take <= limit {
                buf.extend_from_slice(&avail[..take]);
                reader.consume(take);
                return Ok(LineRead::Complete);
            }
            let room = limit - buf.len();
            buf.extend_from_slice(&avail[..room]);
            reader.consume(room);
            return Ok(LineRead::Oversized);
        }
        let room = limit - buf.len();
        if avail.len() < room {
            let n = avail.len();
            buf.extend_from_slice(avail);
            reader.consume(n);
        } else {
            buf.extend_from_slice(&avail[..room]);
            reader.consume(room);
            return Ok(LineRead::Oversized);
        }
    }
}

pub(crate) struct LineTail<'a, R: std::io::BufRead> {
    reader: &'a mut R,
    bytes: u64,
    done: bool,
    saw_newline: bool,
    trailing_cr: u64,
}
impl<'a, R: std::io::BufRead> LineTail<'a, R> {
    pub(crate) fn new(reader: &'a mut R, prefix: &[u8]) -> Self {
        let trailing_cr = prefix.iter().rev().take_while(|&&b| b == b'\r').count() as u64;
        Self {
            reader,
            bytes: 0,
            done: false,
            saw_newline: false,
            trailing_cr,
        }
    }
    fn note_bytes(trailing_cr: &mut u64, slice: &[u8], ends_with_nl: bool) {
        let content = if ends_with_nl {
            &slice[..slice.len().saturating_sub(1)]
        } else {
            slice
        };
        let cr = content.iter().rev().take_while(|&&b| b == b'\r').count();
        if cr == content.len() {
            *trailing_cr += cr as u64;
        } else {
            *trailing_cr = cr as u64;
        }
    }
    pub(crate) fn finish(mut self) -> Result<(u64, u64)> {
        while !self.done {
            let avail = self.reader.fill_buf()?;
            if avail.is_empty() {
                self.done = true;
                break;
            }
            if let Some(nl) = memchr(b'\n', avail) {
                let take = nl + 1;
                Self::note_bytes(&mut self.trailing_cr, &avail[..take], true);
                self.reader.consume(take);
                self.bytes += take as u64;
                self.done = true;
                self.saw_newline = true;
            } else {
                let n = avail.len();
                Self::note_bytes(&mut self.trailing_cr, avail, false);
                self.reader.consume(n);
                self.bytes += n as u64;
            }
        }
        if !self.saw_newline {
            return Err("Incomplete rollout".into());
        }
        Ok((self.bytes, self.trailing_cr))
    }
}
impl<R: std::io::BufRead> std::io::Read for LineTail<'_, R> {
    fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
        if self.done || dst.is_empty() {
            return Ok(0);
        }
        let avail = self.reader.fill_buf()?;
        if avail.is_empty() {
            self.done = true;
            return Ok(0);
        }
        let window = &avail[..avail.len().min(dst.len())];
        let nl = memchr(b'\n', window);
        let take = nl.map_or(window.len(), |i| i + 1);
        let ends_with_nl = nl.is_some();
        dst[..take].copy_from_slice(&window[..take]);
        Self::note_bytes(&mut self.trailing_cr, &window[..take], ends_with_nl);
        self.reader.consume(take);
        self.bytes += take as u64;
        if ends_with_nl {
            self.done = true;
            self.saw_newline = true;
        }
        Ok(take)
    }
}

pub struct Rollout {
    pub file: File,
    pub size: u64,
}
impl Rollout {
    pub fn open(path: &str) -> Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        if size == 0 {
            return Err("Empty rollout".into());
        }
        let mut last = [0];
        crate::platform::read_exact_at(&file, &mut last, size - 1)?;
        if last != [b'\n'] {
            return Err("Incomplete rollout".into());
        }
        Ok(Self { file, size })
    }
    pub fn range(&self, start: u64, end: u64) -> Result<memmap2::Mmap> {
        if start >= end || end > self.size {
            return Err("Invalid rollout range".into());
        }
        Ok(unsafe {
            memmap2::MmapOptions::new()
                .offset(start)
                .len((end - start).try_into()?)
                .map(&self.file)?
        })
    }
    pub fn before(&self, mut at: u64) -> Result<u64> {
        if at > self.size {
            return Err("Offset outside rollout".into());
        }
        while at != 0 {
            let begin = at.saturating_sub(BUFFER as u64);
            let bytes = self.range(begin, at)?;
            if let Some(index) = memrchr(b'\n', &bytes) {
                return Ok(begin + index as u64 + 1);
            }
            at = begin;
        }
        Ok(0)
    }
    pub fn after(&self, mut at: u64) -> Result<u64> {
        while at < self.size {
            let end = (at + BUFFER as u64).min(self.size);
            let bytes = self.range(at, end)?;
            if let Some(index) = memchr(b'\n', &bytes) {
                return Ok(at + index as u64 + 1);
            }
            at = end;
        }
        Err("Incomplete record".into())
    }
    pub fn cuts(&self, block: u64) -> Result<Vec<u64>> {
        if block == 0 {
            return Err("Empty scan block".into());
        }
        let mut cuts = vec![0u64];
        while let Some(at) = cuts
            .last()
            .unwrap()
            .checked_add(block)
            .filter(|at| *at < self.size)
        {
            cuts.push(self.after(at)?);
        }
        if cuts.last() != Some(&self.size) {
            cuts.push(self.size);
        }
        Ok(cuts)
    }
}

struct UniqueObject<'a>(HashMap<String, &'a RawValue>);
impl<'de> Deserialize<'de> for UniqueObject<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct ObjectVisitor;
        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = UniqueObject<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object with unique fields")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut access: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = HashMap::new();
                while let Some((key, value)) = access.next_entry::<String, &RawValue>()? {
                    if values.insert(key, value).is_some() {
                        return Err(A::Error::custom("Duplicate migration field"));
                    }
                }
                Ok(UniqueObject(values))
            }
        }
        deserializer.deserialize_map(ObjectVisitor)
    }
}

fn field<'a>(raw: &'a str, keys: &[&str]) -> Result<&'a str> {
    let mut current = raw;
    for key in keys {
        let object: UniqueObject = serde_json::from_str(current)?;
        current = object.0.get(*key).ok_or("Missing migration field")?.get();
    }
    Ok(current)
}

fn patch(raw: &str, keys: &[&str], value: Value, offset: u64) -> Result<Patch> {
    let old = field(raw, keys)?;
    let start = (old.as_ptr() as usize - raw.as_ptr() as usize) as u64 + offset;
    Ok(Patch {
        start,
        end: start + old.len() as u64,
        old: old.as_bytes().to_vec(),
        new: serde_json::to_vec(&value)?,
    })
}

pub fn scan(path: &str, provider: Option<&str>) -> Result<Scan> {
    let rollout = Rollout::open(path)?;
    let mut result = if provider.is_none() {
        scan_record(&rollout, 0, rollout.after(0)?, None)?
    } else if rollout.size <= BUFFER as u64 {
        scan_range(&rollout.range(0, rollout.size)?, 0, provider)?
    } else {
        static POOL: std::sync::OnceLock<
            std::result::Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>,
        > = std::sync::OnceLock::new();
        let pool = POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(rayon::current_num_threads().min(4))
                .build()
        });
        let pool = pool
            .as_ref()
            .map_err(|e| format!("Cannot create history scan workers: {e}"))?;
        pool.install(|| scan_regions(&rollout, provider, SCAN_WINDOW))?
    };
    result.logical_size = rollout.size;
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn eval_line_queries(
    line_start: u64,
    line_end: u64,
    trimmed_end: u64,
    is_blank: bool,
    head_ord: &mut Option<Option<i64>>,
    compute_head: impl FnOnce() -> Option<i64>,
    prev_ord: impl FnOnce() -> Option<i64>,
    validate_json: impl FnOnce() -> bool,
    queries: &[OffsetQuery],
    by_offset: &[(u64, usize)],
    cursor: &mut usize,
    matched: &mut [bool],
    pending_start: &mut Vec<(usize, i64)>,
) {
    let mut prev_cached: Option<Option<i64>> = None;
    let mut json_cached: Option<bool> = None;
    let mut prev_fn = Some(prev_ord);
    let mut json_fn = Some(validate_json);
    let mut head_fn = Some(compute_head);
    while *cursor < by_offset.len() && by_offset[*cursor].0 < line_end {
        let (at, idx) = by_offset[*cursor];
        let q = queries[idx];
        let valid = if at == line_start {
            true
        } else if at >= trimmed_end {
            *json_cached.get_or_insert_with(|| json_fn.take().unwrap()())
        } else {
            false
        };
        if valid {
            match (q.ordinal, q.start) {
                (None, _) => matched[idx] = true,
                (Some(expected), true) => {
                    if at == line_start && !is_blank {
                        let ord = *head_ord.get_or_insert_with(|| head_fn.take().unwrap()());
                        matched[idx] = ord == Some(expected);
                    } else {
                        pending_start.push((idx, expected));
                    }
                }
                (Some(expected), false) => {
                    let actual = if at == 0 {
                        *head_ord.get_or_insert_with(|| head_fn.take().unwrap()())
                    } else if at == line_start || is_blank {
                        *prev_cached.get_or_insert_with(|| prev_fn.take().unwrap()())
                    } else {
                        *head_ord.get_or_insert_with(|| head_fn.take().unwrap()())
                    };
                    matched[idx] = actual == Some(expected);
                }
            }
        }
        *cursor += 1;
    }
}

fn is_valid_compressed_json_line(path: &str, start: u64, end: u64) -> bool {
    if end <= start {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let Ok(mut decoder) = zstd::stream::read::Decoder::new(file) else {
        return false;
    };
    if std::io::copy(&mut decoder.by_ref().take(start), &mut std::io::sink()).ok() != Some(start) {
        return false;
    }
    let limited = std::io::BufReader::with_capacity(128 * 1024, decoder.take(end - start));
    let mut parser = serde_json::Deserializer::from_reader(limited);
    <serde::de::IgnoredAny as Deserialize>::deserialize(&mut parser).is_ok() && parser.end().is_ok()
}

/// Single-pass streaming inspector for `.jsonl.zst`: scans provider patches and `history_base`
/// while simultaneously verifying all requested uncompressed byte offsets in O(1) memory.
pub fn inspect_compressed(
    path: &str,
    provider: Option<&str>,
    queries: &[OffsetQuery],
) -> Result<CompressedInspection> {
    let mut matched = vec![false; queries.len()];
    let mut by_offset: Vec<(u64, usize)> = Vec::new();
    for (idx, q) in queries.iter().enumerate() {
        if q.offset < 0 {
            continue;
        }
        if !q.start && q.ordinal == Some(-1) {
            matched[idx] = q.offset == 0;
            continue;
        }
        by_offset.push((q.offset as u64, idx));
    }
    by_offset.sort_unstable_by_key(|&(off, _)| off);

    let file = File::open(path)?;
    ZSTD_SCRATCH.with(|cell| -> Result<CompressedInspection> {
        let mut scratch = cell.borrow_mut();
        let mut reader = ZstdStream::new(&file, &mut scratch)?;
        let mut combined = Scan {
            patches: vec![],
            bases: vec![],
            logical_size: 0,
        };
        let mut cursor = 0usize;
        let mut offset = 0u64;
        let mut prev_nonblank_head_ord: Option<i64> = None;
        let mut pending_start: Vec<(usize, i64)> = Vec::new();
        let mut buf = Vec::new();

        loop {
            // Fast drain when read-only ancestor has no pending/remaining offset queries.
            if provider.is_none()
                && offset > 0
                && cursor == by_offset.len()
                && pending_start.is_empty()
            {
                let mut last = Some(b'\n');
                loop {
                    let avail = reader.fill_buf()?;
                    if avail.is_empty() {
                        break;
                    }
                    let n = avail.len();
                    offset += n as u64;
                    last = Some(avail[n - 1]);
                    reader.consume(n);
                }
                if last != Some(b'\n') {
                    return Err("Incomplete rollout".into());
                }
                break;
            }

            let avail = reader.fill_buf()?;
            if avail.is_empty() {
                break;
            }
            if memchr(b'\n', avail).is_some() {
                let slab_has_marker = provider.is_some() && has_provider_marker(avail);
                let mut consumed = 0usize;
                let mut slab_prev: Option<&[u8]> = None;
                let mut rest = avail;
                while let Some(nl) = memchr(b'\n', rest) {
                    let take = nl + 1;
                    let line = &rest[..take];
                    let line_start = offset;
                    let line_end = offset + take as u64;
                    let trimmed = strip_crlf_end(line);
                    let is_blank = trimmed == 0;
                    let mut head_ord: Option<Option<i64>> = None;
                    if !is_blank && !pending_start.is_empty() {
                        let ord = find_ordinal_fast(&line[..line.len().min(180)]);
                        head_ord = Some(ord);
                        for (idx, expected) in pending_start.drain(..) {
                            matched[idx] = ord == Some(expected);
                        }
                    }
                    if cursor < by_offset.len() && by_offset[cursor].0 < line_end {
                        eval_line_queries(
                            line_start,
                            line_end,
                            line_start + trimmed as u64,
                            is_blank,
                            &mut head_ord,
                            || find_ordinal_fast(&line[..line.len().min(180)]),
                            || match slab_prev {
                                Some(s) => find_ordinal_fast(&s[..s.len().min(180)]),
                                None => prev_nonblank_head_ord,
                            },
                            || {
                                serde_json::from_slice::<serde::de::IgnoredAny>(&line[..trimmed])
                                    .is_ok()
                            },
                            queries,
                            &by_offset,
                            &mut cursor,
                            &mut matched,
                            &mut pending_start,
                        );
                    }
                    if (line_start == 0 || slab_has_marker)
                        && has_provider_marker(line)
                        && (line_start == 0 || !is_definitely_non_metadata_prefix(line))
                    {
                        let mut part = scan_range(line, line_start, provider)?;
                        combined.patches.append(&mut part.patches);
                        combined.bases.append(&mut part.bases);
                    }
                    if !is_blank {
                        slab_prev = Some(line);
                    }
                    offset = line_end;
                    consumed += take;
                    rest = &rest[take..];
                    if provider.is_none() && cursor == by_offset.len() && pending_start.is_empty() {
                        break;
                    }
                }
                if let Some(s) = slab_prev {
                    prev_nonblank_head_ord = find_ordinal_fast(&s[..s.len().min(180)]);
                }
                reader.consume(consumed);
                continue;
            }

            // Line spans slab boundary or exceeds BUFFER.
            match read_bounded_line(&mut reader, &mut buf, BUFFER)? {
                LineRead::Eof => break,
                LineRead::Complete => {
                    let line_start = offset;
                    let line_end = offset + buf.len() as u64;
                    let trimmed = strip_crlf_end(&buf);
                    let is_blank = trimmed == 0;
                    let mut head_ord: Option<Option<i64>> = None;
                    if !is_blank && !pending_start.is_empty() {
                        let ord = find_ordinal_fast(&buf[..buf.len().min(180)]);
                        head_ord = Some(ord);
                        for (idx, expected) in pending_start.drain(..) {
                            matched[idx] = ord == Some(expected);
                        }
                    }
                    if cursor < by_offset.len() && by_offset[cursor].0 < line_end {
                        eval_line_queries(
                            line_start,
                            line_end,
                            line_start + trimmed as u64,
                            is_blank,
                            &mut head_ord,
                            || find_ordinal_fast(&buf[..buf.len().min(180)]),
                            || prev_nonblank_head_ord,
                            || {
                                serde_json::from_slice::<serde::de::IgnoredAny>(&buf[..trimmed])
                                    .is_ok()
                            },
                            queries,
                            &by_offset,
                            &mut cursor,
                            &mut matched,
                            &mut pending_start,
                        );
                    }
                    if (line_start == 0 || provider.is_some())
                        && has_provider_marker(&buf)
                        && (line_start == 0 || !is_definitely_non_metadata_prefix(&buf))
                    {
                        let mut part = scan_range(&buf, line_start, provider)?;
                        combined.patches.append(&mut part.patches);
                        combined.bases.append(&mut part.bases);
                    }
                    if !is_blank {
                        prev_nonblank_head_ord = head_ord
                            .unwrap_or_else(|| find_ordinal_fast(&buf[..buf.len().min(180)]));
                    }
                    offset = line_end;
                }
                LineRead::Oversized => {
                    let line_start = offset;
                    let head_ord_val = find_ordinal_fast(&buf[..buf.len().min(180)]);
                    let mut head_ord = Some(head_ord_val);
                    let need_scan = line_start == 0
                        || provider.is_some() && !is_definitely_non_metadata_prefix(&buf);
                    let mut tail = LineTail::new(&mut reader, &buf);
                    let parsed_json = if need_scan {
                        let mut part = crate::record::scan_reader(
                            std::io::Cursor::new(&buf[..]).chain(&mut tail),
                            line_start,
                            provider,
                        )?;
                        combined.patches.append(&mut part.patches);
                        combined.bases.append(&mut part.bases);
                        Some(true)
                    } else {
                        None
                    };
                    let (tail_bytes, trailing_cr) = tail.finish()?;
                    let line_end = line_start + buf.len() as u64 + tail_bytes;
                    let trimmed_end = line_end.saturating_sub(1 + trailing_cr);
                    let is_blank = trimmed_end == line_start;
                    if !is_blank && !pending_start.is_empty() {
                        for (idx, expected) in pending_start.drain(..) {
                            matched[idx] = head_ord_val == Some(expected);
                        }
                    }
                    if cursor < by_offset.len() && by_offset[cursor].0 < line_end {
                        eval_line_queries(
                            line_start,
                            line_end,
                            trimmed_end,
                            is_blank,
                            &mut head_ord,
                            || head_ord_val,
                            || prev_nonblank_head_ord,
                            || {
                                parsed_json.unwrap_or_else(|| {
                                    is_valid_compressed_json_line(path, line_start, trimmed_end)
                                })
                            },
                            queries,
                            &by_offset,
                            &mut cursor,
                            &mut matched,
                            &mut pending_start,
                        );
                    }
                    if !is_blank {
                        prev_nonblank_head_ord = head_ord_val;
                    }
                    offset = line_end;
                }
            }
        }

        if offset == 0 {
            return Err("Empty rollout".into());
        }
        while cursor < by_offset.len() && by_offset[cursor].0 == offset {
            let (_, idx) = by_offset[cursor];
            let q = queries[idx];
            match (q.ordinal, q.start) {
                (None, _) => matched[idx] = true,
                (Some(_), true) => matched[idx] = false,
                (Some(expected), false) => matched[idx] = prev_nonblank_head_ord == Some(expected),
            }
            cursor += 1;
        }
        combined.logical_size = offset;
        Ok(CompressedInspection {
            scan: combined,
            matched,
        })
    })
}

/// Rare repair-only streaming ordinal locator for `.jsonl.zst` (called only when an index offset mismatched).
pub fn file_ordinals_compressed(
    path: &str,
    wanted: &HashSet<i64>,
) -> Result<HashMap<i64, (u64, u64)>> {
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let file = File::open(path)?;
    ZSTD_SCRATCH.with(|cell| -> Result<HashMap<i64, (u64, u64)>> {
        let mut scratch = cell.borrow_mut();
        let mut reader = ZstdStream::new(&file, &mut scratch)?;
        let mut found: HashMap<i64, (u64, u64)> = HashMap::new();
        let mut buf = Vec::new();
        let mut offset = 0u64;
        loop {
            let avail = reader.fill_buf()?;
            if avail.is_empty() {
                break;
            }
            if memchr(b'\n', avail).is_some() {
                let slab_has_ord = has_ordinal_key(avail);
                let mut consumed = 0usize;
                let mut rest = avail;
                while let Some(nl) = memchr(b'\n', rest) {
                    let take = nl + 1;
                    let line = &rest[..take];
                    let line_start = offset;
                    let line_end = offset + take as u64;
                    if slab_has_ord
                        && contains_wanted_ordinal(line, wanted)
                        && let Some(actual) = serde_json::from_slice::<Value>(line)?["ordinal"]
                            .as_i64()
                            .filter(|v| wanted.contains(v))
                        && found
                            .insert(actual, (line_start, line_end))
                            .is_some_and(|old| old != (line_start, line_end))
                    {
                        return Err("Ambiguous rollout ordinal".into());
                    }
                    offset = line_end;
                    consumed += take;
                    rest = &rest[take..];
                }
                reader.consume(consumed);
                continue;
            }
            match read_bounded_line(&mut reader, &mut buf, BUFFER)? {
                LineRead::Eof => break,
                LineRead::Complete => {
                    let line_start = offset;
                    let line_end = offset + buf.len() as u64;
                    if contains_wanted_ordinal(&buf, wanted)
                        && let Some(actual) = serde_json::from_slice::<Value>(&buf)?["ordinal"]
                            .as_i64()
                            .filter(|v| wanted.contains(v))
                        && found
                            .insert(actual, (line_start, line_end))
                            .is_some_and(|old| old != (line_start, line_end))
                    {
                        return Err("Ambiguous rollout ordinal".into());
                    }
                    offset = line_end;
                }
                LineRead::Oversized => {
                    let line_start = offset;
                    let mut tail = LineTail::new(&mut reader, &buf);
                    let actual = crate::record::ordinal_reader(
                        std::io::Cursor::new(&buf[..]).chain(&mut tail),
                    )?;
                    let (tail_bytes, _) = tail.finish()?;
                    let line_end = line_start + buf.len() as u64 + tail_bytes;
                    if let Some(actual) = actual.filter(|v| wanted.contains(v))
                        && found
                            .insert(actual, (line_start, line_end))
                            .is_some_and(|old| old != (line_start, line_end))
                    {
                        return Err("Ambiguous rollout ordinal".into());
                    }
                    offset = line_end;
                }
            }
        }
        if wanted.iter().any(|n| !found.contains_key(n)) {
            return Err("Missing rollout ordinal; cannot repair index".into());
        }
        Ok(found)
    })
}

fn scan_regions(rollout: &Rollout, provider: Option<&str>, block: u64) -> Result<Scan> {
    let cuts = rollout.cuts(block)?;
    let parts = cuts
        .par_windows(2)
        .map(|range| scan_region(rollout, range[0], range[1], provider))
        .collect::<Result<Vec<_>>>()?;
    let mut combined = Scan {
        patches: vec![],
        bases: vec![],
        logical_size: rollout.size,
    };
    for mut part in parts {
        combined.patches.append(&mut part.patches);
        combined.bases.append(&mut part.bases);
    }
    Ok(combined)
}
fn scan_region(rollout: &Rollout, begin: u64, limit: u64, provider: Option<&str>) -> Result<Scan> {
    static MARKER: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
    let marker = MARKER.get_or_init(|| {
        regex::bytes::Regex::new(r#""(?:session_meta|thread_settings_applied)""#).unwrap()
    });
    let mut combined = Scan {
        patches: vec![],
        bases: vec![],
        logical_size: 0,
    };
    let mut previous_end = 0;
    let mut offset = begin;
    while offset < limit {
        let end = (offset + SCAN_WINDOW).min(limit);
        let bytes = rollout.range(offset, (end + 32).min(limit))?;
        for found in marker.find_iter(&bytes) {
            let at = offset + found.start() as u64;
            if at >= end {
                break;
            }
            if at < previous_end {
                continue;
            }
            let start = rollout.before(at)?;
            let finish = rollout.after(at)?;
            let mut scan = scan_record(rollout, start, finish, provider)?;
            combined.patches.append(&mut scan.patches);
            combined.bases.append(&mut scan.bases);
            previous_end = finish;
        }
        offset = end.max(previous_end);
    }
    Ok(combined)
}

fn scan_record(rollout: &Rollout, start: u64, end: u64, provider: Option<&str>) -> Result<Scan> {
    if end - start > BUFFER as u64 {
        return crate::record::scan(rollout, start, end, provider);
    }
    scan_range(&rollout.range(start, end)?, start, provider)
}

// Shared by provider-field scanning and ordinal recovery.
#[cfg(test)]
pub(crate) fn record_cuts(data: &[u8], block: usize) -> Result<Vec<usize>> {
    // Split only after complete records. A large single record stays in one job;
    // jumping past its newline avoids repeatedly searching through that record.
    let mut cuts = vec![0usize];
    while let Some(at) = cuts
        .last()
        .unwrap()
        .checked_add(block)
        .filter(|at| *at < data.len())
    {
        cuts.push(at + memchr(b'\n', &data[at..]).ok_or("Incomplete rollout")? + 1);
    }
    if cuts.last() != Some(&data.len()) {
        cuts.push(data.len());
    }
    Ok(cuts)
}

fn scan_range(data: &[u8], offset: u64, provider: Option<&str>) -> Result<Scan> {
    static MARKER: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
    let marker = MARKER.get_or_init(|| {
        regex::bytes::Regex::new(r#""(?:session_meta|thread_settings_applied)""#).unwrap()
    });
    let mut previous_end = 0;
    let mut changes = Vec::new();
    let mut bases = Vec::new();
    for found in marker.find_iter(data) {
        let at = found.start();
        if at < previous_end {
            continue;
        }
        let start = memrchr(b'\n', &data[..at]).map_or(0, |i| i + 1);
        let end = at + memchr(b'\n', &data[at..]).ok_or("Incomplete record")? + 1;
        previous_end = end;
        if is_definitely_non_metadata_prefix(&data[start..end]) {
            continue;
        }
        let raw = std::str::from_utf8(&data[start..end])?;
        let start = offset + start as u64;
        let record: Value = serde_json::from_str(raw)?;
        let payload = &record["payload"];
        if record["type"] == "session_meta" {
            if let Some(provider) = provider.filter(|p| payload["model_provider"] != *p) {
                if payload.get("model_provider").is_none() {
                    let part = field(raw, &["payload"])?;
                    let at = (part.as_ptr() as usize - raw.as_ptr() as usize) as u64 + start + 1;
                    let comma = if payload.as_object().is_some_and(|p| !p.is_empty()) {
                        ","
                    } else {
                        ""
                    };
                    let insert = format!(
                        "\"model_provider\":{}{comma}",
                        serde_json::to_string(provider)?
                    );
                    changes.push(Patch {
                        start: at,
                        end: at,
                        old: vec![],
                        new: insert.into_bytes(),
                    });
                } else {
                    changes.push(patch(
                        raw,
                        &["payload", "model_provider"],
                        json!(provider),
                        start,
                    )?);
                }
            }
            if let Some(base) = payload.get("history_base").filter(|v| !v.is_null()) {
                bases.push(Base {
                    physical: text(&base["thread_id"])?.to_owned(),
                    offset: number(&base["end_byte_offset"])?,
                    ordinal: base["end_ordinal_exclusive"]
                        .as_i64()
                        .ok_or("Invalid ordinal")?,
                    patch: patch(
                        raw,
                        &["payload", "history_base", "end_byte_offset"],
                        base["end_byte_offset"].clone(),
                        start,
                    )?,
                });
            }
        } else if record["type"] == "event_msg"
            && payload["type"] == "thread_settings_applied"
            && let Some(provider) = provider
        {
            let settings = &payload["thread_settings"];
            if settings.get("model_provider_id").is_none() {
                return Err("Unknown thread settings schema".into());
            }
            if settings["model_provider_id"] != provider {
                changes.push(patch(
                    raw,
                    &["payload", "thread_settings", "model_provider_id"],
                    json!(provider),
                    start,
                )?);
            }
        }
    }
    Ok(Scan {
        patches: changes,
        bases,
        logical_size: data.len() as u64,
    })
}

fn number(v: &Value) -> Result<u64> {
    v.as_u64().ok_or_else(|| "Invalid byte offset".into())
}
fn text(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(|| "Missing string".into())
}

pub fn copy(path: &str, temp: &str, patches: &[Patch], batch: u64) -> Result<()> {
    use std::io::{BufWriter, Write};
    let source = File::open(path)?;
    crate::transfer::validate_patches(&source, patches)?;
    let transform = crate::transfer::Transform::new(source.metadata()?.len(), patches)?;
    if source.metadata()?.len() <= BUFFER as u64 {
        let raw = unsafe { memmap2::MmapOptions::new().map(&source)? };
        let mut destination = BufWriter::with_capacity(
            128 * 1024,
            crate::platform::staging_file(std::path::Path::new(temp), false)?,
        );
        let mut at = 0;
        for patch in patches {
            destination.write_all(&raw[at..patch.start as usize])?;
            destination.write_all(&patch.new)?;
            at = patch.end as usize;
        }
        destination.write_all(&raw[at..])?;
        destination.flush()?;
        return crate::platform::finish_staging(&source, destination.get_ref());
    }
    let file = crate::platform::staging_file(std::path::Path::new(temp), true)?;
    let size = source
        .metadata()?
        .len()
        .checked_add_signed(
            patches
                .iter()
                .map(|p| p.new.len() as i64 - p.old.len() as i64)
                .sum(),
        )
        .ok_or("Copy length overflow")?;
    file.set_len(size)?;
    transform.copy(&source, &file, batch)
}

fn copy_exact_stream<W: Write>(
    reader: &mut ZstdStream<'_>,
    writer: &mut W,
    mut count: u64,
) -> Result<()> {
    while count > 0 {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Err("Compressed rollout ended unexpectedly".into());
        }
        let n = (count as usize).min(avail.len());
        writer.write_all(&avail[..n])?;
        reader.consume(n);
        count -= n as u64;
    }
    Ok(())
}

pub fn copy_compressed(
    path: &str,
    temp: &str,
    patches: &[Patch],
    logical_size: u64,
    mt_workers: u32,
) -> Result<()> {
    use std::io::BufWriter;
    let mut end = 0u64;
    let mut delta = 0i64;
    for patch in patches {
        if patch.start < end
            || patch.end < patch.start
            || patch.end > logical_size
            || patch.old.len() as u64 != patch.end - patch.start
        {
            return Err("Invalid transfer patch".into());
        }
        delta = delta
            .checked_add(patch.new.len() as i64 - patch.old.len() as i64)
            .ok_or("Copy length overflow")?;
        end = patch.end;
    }
    let output_size = logical_size
        .checked_add_signed(delta)
        .ok_or("Copy length overflow")?;
    let source = File::open(path)?;
    let dest = crate::platform::staging_file(std::path::Path::new(temp), false)?;
    let mut encoder = zstd::stream::write::Encoder::new(
        BufWriter::with_capacity(1024 * 1024, dest),
        COMPRESSION_LEVEL,
    )?;
    if mt_workers > 1 {
        encoder.multithread(mt_workers)?;
    }
    encoder.set_pledged_src_size(Some(output_size))?;
    ZSTD_SCRATCH.with(|cell| -> Result<()> {
        let mut scratch = cell.borrow_mut();
        let mut reader = ZstdStream::new(&source, &mut scratch)?;
        let mut at = 0u64;
        for patch in patches {
            copy_exact_stream(&mut reader, &mut encoder, patch.start - at)?;
            let mut actual = vec![0u8; patch.old.len()];
            reader.read_exact(&mut actual).map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    "Compressed rollout ended unexpectedly".into()
                } else {
                    Box::<dyn std::error::Error + Send + Sync>::from(e)
                }
            })?;
            if actual != patch.old {
                return Err("History field changed before transfer".into());
            }
            encoder.write_all(&patch.new)?;
            at = patch.end;
        }
        copy_exact_stream(&mut reader, &mut encoder, logical_size - at)?;
        if !reader.fill_buf()?.is_empty() {
            return Err("Compressed rollout size changed".into());
        }
        Ok(())
    })?;
    let mut writer = encoder.finish()?;
    writer.flush()?;
    let dest = writer.into_inner().map_err(|e| e.into_error())?;
    crate::platform::finish_staging(&source, &dest)
}

pub(crate) mod bytes {
    use super::*;
    pub fn serialize<S: serde::Serializer>(v: &[u8], s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(D::Error::custom)
    }
}
#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct Patch {
    pub start: u64,
    pub end: u64,
    #[serde(with = "bytes")]
    pub old: Vec<u8>,
    #[serde(with = "bytes")]
    pub new: Vec<u8>,
}
#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct Base {
    pub physical: String,
    pub offset: u64,
    pub ordinal: i64,
    pub patch: Patch,
}
#[derive(Clone, Debug, serde::Serialize, Deserialize)]
pub struct Scan {
    pub patches: Vec<Patch>,
    pub bases: Vec<Base>,
    #[serde(default)]
    pub logical_size: u64,
}

#[cfg(test)]
mod partition_tests {
    use super::*;
    #[test]
    fn every_boundary_matches_serial_scan() {
        let raw = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"root\",\"model_provider\":\"openai\",\"note\":\"Русское имя\"}}\r\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"thread_settings_applied\",\"thread_settings\":{\"model_provider_id\":\"openai\"},\"other\":\"session_meta\"}}\n",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"child\",\"history_base\":{\"thread_id\":\"root\",\"end_byte_offset\":12,\"end_ordinal_exclusive\":2}}}\n"
        ).as_bytes();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let path =
            std::env::temp_dir().join(format!("switcher-window-scan-{}", std::process::id()));
        std::fs::write(&path, raw).unwrap();
        let file = Rollout::open(path.to_str().unwrap()).unwrap();
        for provider in ["factory", "openai", "second"] {
            let expected =
                serde_json::to_value(scan_range(raw, 0, Some(provider)).unwrap()).unwrap();
            for block in 1..=raw.len() + 1 {
                let actual = pool
                    .install(|| scan_regions(&file, Some(provider), block as u64))
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(actual).unwrap(),
                    expected,
                    "block {block}"
                );
            }
        }
        drop(file);
        std::fs::write(&path, &raw[..raw.len() - 1]).unwrap();
        assert!(Rollout::open(path.to_str().unwrap()).is_err());
        let bad = b"{\"type\":\"event_msg\",\"payload\":{\"type\":\"thread_settings_applied\",\"thread_settings\":{}}}\n";
        std::fs::write(&path, bad).unwrap();
        let file = Rollout::open(path.to_str().unwrap()).unwrap();
        assert!(scan_regions(&file, Some("factory"), 1).is_err());
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    fn zstd_bytes(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = zstd::stream::write::Encoder::new(&mut out, COMPRESSION_LEVEL).unwrap();
        enc.set_pledged_src_size(Some(data.len() as u64)).unwrap();
        enc.write_all(data).unwrap();
        enc.finish().unwrap();
        out
    }

    fn decode_zstd(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        zstd::stream::read::Decoder::new(bytes)
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn compressed_scan_and_copy_match_plain_across_multiframe_and_oversized_lines() {
        let raw = concat!(
            "{\"type\":\"session_meta\",\"ordinal\":0,\"payload\":{\"id\":\"root\",\"model_provider\":\"openai\",\"note\":\"Русское имя\"}}\r\n",
            "{\"type\":\"event_msg\",\"ordinal\":1,\"payload\":{\"type\":\"thread_settings_applied\",\"thread_settings\":{\"model_provider_id\":\"openai\"},\"other\":\"session_meta\"}}\n",
            "{\"type\":\"session_meta\",\"ordinal\":2,\"payload\":{\"id\":\"child\",\"history_base\":{\"thread_id\":\"root\",\"end_byte_offset\":12,\"end_ordinal_exclusive\":2}}}\n"
        )
        .as_bytes();
        let dir = std::env::temp_dir().join(format!("switcher-zstd-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();

        // Test both single-frame and concatenated multi-frame (including an empty frame).
        let split = raw.len() / 2;
        let mut multiframe = zstd_bytes(&raw[..split]);
        multiframe.extend_from_slice(&zstd_bytes(b""));
        multiframe.extend_from_slice(&zstd_bytes(&raw[split..]));

        for (label, encoded) in [("single", zstd_bytes(raw)), ("multi", multiframe)] {
            let path = dir.join(format!("{label}.jsonl.zst"));
            std::fs::write(&path, &encoded).unwrap();
            for provider in ["factory", "openai", "very-long-provider-name"] {
                let expected = scan_range(raw, 0, Some(provider)).unwrap();
                let inspected =
                    inspect_compressed(path.to_str().unwrap(), Some(provider), &[]).unwrap();
                assert_eq!(
                    serde_json::to_value(&inspected.scan).unwrap(),
                    serde_json::to_value(&expected).unwrap(),
                    "{label}/{provider}"
                );
                for mt in [0u32, 4] {
                    let temp = dir.join(format!("{label}-{provider}-{mt}.tmp.zst"));
                    copy_compressed(
                        path.to_str().unwrap(),
                        temp.to_str().unwrap(),
                        &inspected.scan.patches,
                        inspected.scan.logical_size,
                        mt,
                    )
                    .unwrap();
                    let written = std::fs::read(&temp).unwrap();
                    let decoded = decode_zstd(&written);
                    let mut expected_bytes = raw.to_vec();
                    for p in inspected.scan.patches.iter().rev() {
                        expected_bytes.splice(p.start as usize..p.end as usize, p.new.clone());
                    }
                    assert_eq!(decoded, expected_bytes, "{label}/{provider}/mt={mt}");
                    assert_eq!(
                        zstd::zstd_safe::get_frame_content_size(&written[..written.len().min(18)])
                            .unwrap(),
                        Some(expected_bytes.len() as u64),
                        "zstd header must record pledged output size"
                    );
                    std::fs::remove_file(&temp).unwrap();
                }
            }
        }

        // Oversized (> 8 MiB) session_meta + oversized non-object payload line.
        let huge_pad = "x".repeat(BUFFER + 1024);
        let huge_raw = format!(
            "{{\"type\":\"session_meta\",\"ordinal\":0,\"payload\":{{\"id\":\"big\",\"model_provider\":\"openai\",\"instructions\":\"{huge_pad}\"}}}}\n{{\"type\":\"response_item\",\"ordinal\":1,\"payload\":[\"{huge_pad}\"]}}\n"
        );
        let huge_path = dir.join("huge.jsonl.zst");
        std::fs::write(&huge_path, zstd_bytes(huge_raw.as_bytes())).unwrap();
        let inspected =
            inspect_compressed(huge_path.to_str().unwrap(), Some("relay"), &[]).unwrap();
        assert_eq!(inspected.scan.logical_size, huge_raw.len() as u64);
        assert_eq!(inspected.scan.patches.len(), 1);
        let huge_out = dir.join("huge.out.zst");
        copy_compressed(
            huge_path.to_str().unwrap(),
            huge_out.to_str().unwrap(),
            &inspected.scan.patches,
            inspected.scan.logical_size,
            2,
        )
        .unwrap();
        let decoded_huge = decode_zstd(&std::fs::read(&huge_out).unwrap());
        assert_eq!(
            decoded_huge.len(),
            huge_raw.len() - "\"openai\"".len() + "\"relay\"".len()
        );
        let first_nl = memchr(b'\n', &decoded_huge).unwrap();
        let meta: Value = serde_json::from_slice(&decoded_huge[..first_nl]).unwrap();
        assert_eq!(meta["payload"]["model_provider"], "relay");
        assert_eq!(
            file_ordinals_compressed(huge_path.to_str().unwrap(), &HashSet::from([0, 1])).unwrap(),
            HashMap::from([
                (
                    0,
                    (0, (memchr(b'\n', huge_raw.as_bytes()).unwrap() + 1) as u64)
                ),
                (
                    1,
                    (
                        (memchr(b'\n', huge_raw.as_bytes()).unwrap() + 1) as u64,
                        huge_raw.len() as u64
                    )
                )
            ])
        );

        // Error handling: empty, missing trailing newline, truncated zstd frame.
        let empty = dir.join("empty.jsonl.zst");
        std::fs::write(&empty, zstd_bytes(b"")).unwrap();
        assert!(inspect_compressed(empty.to_str().unwrap(), Some("relay"), &[]).is_err());

        let no_nl = dir.join("nonl.jsonl.zst");
        std::fs::write(&no_nl, zstd_bytes(&raw[..raw.len() - 1])).unwrap();
        assert!(inspect_compressed(no_nl.to_str().unwrap(), Some("relay"), &[]).is_err());

        let full_zst = zstd_bytes(raw);
        let trunc = dir.join("trunc.jsonl.zst");
        std::fs::write(&trunc, &full_zst[..full_zst.len() - 4]).unwrap();
        assert!(inspect_compressed(trunc.to_str().unwrap(), Some("relay"), &[]).is_err());

        // Prefix filter must never skip session_meta or thread_settings_applied, and must skip normal items.
        assert!(is_definitely_non_metadata_prefix(
            br#"{"timestamp":"2026-08-15T00:00:00Z","ordinal":1,"type":"response_item","payload":{"text":"session_meta"}}"#
        ));
        assert!(is_definitely_non_metadata_prefix(
            br#"{"timestamp":"2026-08-15T00:00:00Z","ordinal":2,"type":"event_msg","payload":{"type":"user_message","text":"thread_settings_applied"}}"#
        ));
        assert!(!is_definitely_non_metadata_prefix(
            br#"{"timestamp":"2026-08-15T00:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"a"}}"#
        ));
        assert!(!is_definitely_non_metadata_prefix(
            br#"{"timestamp":"2026-08-15T00:00:00Z","ordinal":3,"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{}}}"#
        ));
        assert!(!is_definitely_non_metadata_prefix(
            br#"{"payload":{"id":"a"},"type":"session_meta"}"#
        ));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
