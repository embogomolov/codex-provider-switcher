//! No Codex state is mutated by `scan`; `copy` only creates new staging files.
use base64::{Engine, engine::general_purpose::STANDARD};
use memchr::{memchr, memrchr};
use rayon::prelude::*;

use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, Visitor},
};
use serde_json::{Value, json, value::RawValue};
use std::{collections::HashMap, fs::File};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const BUFFER: usize = 8 * 1024 * 1024;
const SCAN_WINDOW: u64 = 64 * 1024 * 1024;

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

fn patch(raw: &str, keys: &[&str], value: Value, offset: usize) -> Result<Patch> {
    let old = field(raw, keys)?;
    let start = old.as_ptr() as usize - raw.as_ptr() as usize + offset;
    Ok(Patch {
        start: start as u64,
        end: (start + old.len()) as u64,
        old: old.as_bytes().to_vec(),
        new: serde_json::to_vec(&value)?,
    })
}

pub fn scan(path: &str, provider: Option<&str>) -> Result<Scan> {
    let rollout = Rollout::open(path)?;
    if provider.is_none() {
        return scan_record(&rollout, 0, rollout.after(0)?, None);
    }
    if rollout.size <= BUFFER as u64 {
        return scan_range(&rollout.range(0, rollout.size)?, 0, provider);
    }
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
    pool.install(|| scan_regions(&rollout, provider, SCAN_WINDOW))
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
    scan_range(&rollout.range(start, end)?, start.try_into()?, provider)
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

fn scan_range(data: &[u8], offset: usize, provider: Option<&str>) -> Result<Scan> {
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
        let raw = std::str::from_utf8(&data[start..end])?;
        let start = offset + start;
        let record: Value = serde_json::from_str(raw)?;
        let payload = &record["payload"];
        if record["type"] == "session_meta" {
            if let Some(provider) = provider.filter(|p| payload["model_provider"] != *p) {
                if payload.get("model_provider").is_none() {
                    let part = field(raw, &["payload"])?;
                    let at = part.as_ptr() as usize - raw.as_ptr() as usize + start + 1;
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
                        start: at as u64,
                        end: at as u64,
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
}
