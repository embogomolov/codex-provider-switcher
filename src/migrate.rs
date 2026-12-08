use crate::{
    app::{self, Catalog, Header, Row, Settings, Stamp},
    engine::{self, Base, Patch, Result},
};
#[cfg(test)]
use memchr::{memchr, memrchr};
use rayon::prelude::*;
use rusqlite::{Connection, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Instant,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlanFile {
    pub path: String,
    pub physical: String,
    #[serde(flatten)]
    pub stamp: Stamp,
    pub patches: Vec<Patch>,
    #[serde(default)]
    pub bases: Vec<Base>,
    #[serde(default)]
    pub has_ordinals: bool,
    #[serde(default)]
    pub compressed: bool,
    #[serde(default)]
    pub logical_size: Option<u64>,
    #[serde(default)]
    pub inplace: bool,
    #[serde(default)]
    pub bounded: bool,
    #[serde(default)]
    pub temp: String,
    #[serde(default)]
    pub original: String,
    #[serde(default)]
    pub prepared_mtime: Option<i64>,
    #[serde(default)]
    pub prepared_size: Option<u64>,
    #[serde(skip)]
    ends: Vec<u64>,
    #[serde(skip)]
    shifts: Vec<i64>,
}
impl PlanFile {
    pub fn logical_size(&self) -> u64 {
        self.logical_size.unwrap_or(self.stamp.size)
    }
    pub fn output_logical_size(&self) -> Result<u64> {
        self.map(self.logical_size())
    }
    pub fn estimated_staged_bytes(&self) -> Result<u64> {
        if self.inplace {
            return Ok(0);
        }
        let out = self.output_logical_size()?;
        if self.compressed {
            let growth = out.saturating_sub(self.logical_size());
            let margin = (self.stamp.size / 10).max(4096);
            return self
                .stamp
                .size
                .checked_add(growth)
                .and_then(|v| v.checked_add(margin))
                .ok_or_else(|| "Staged size overflow".into());
        }
        Ok(if self.bounded {
            out.min(crate::transfer::BATCH)
        } else {
            out
        })
    }
    pub(crate) fn map_init(&mut self) -> Result<()> {
        self.patches.sort_by_key(|p| p.start);
        self.ends.clear();
        self.shifts.clear();
        let mut delta = 0i64;
        let mut end = 0;
        let size = self.logical_size();
        for p in &self.patches {
            if p.start < end
                || p.end < p.start
                || p.end > size
                || p.old.len() as u64 != p.end - p.start
            {
                return Err("Invalid/overlapping patch".into());
            }
            delta += p.new.len() as i64 - p.old.len() as i64;
            self.ends.push(p.end);
            self.shifts.push(delta);
            end = p.end;
        }
        Ok(())
    }
    pub(crate) fn map(&self, offset: u64) -> Result<u64> {
        if offset > self.logical_size() {
            return Err("Offset outside rollout".into());
        }
        let i = self.ends.partition_point(|&e| e <= offset);
        let delta = if i == 0 { 0 } else { self.shifts[i - 1] };
        offset
            .checked_add_signed(delta)
            .ok_or_else(|| "Offset overflow".into())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Index {
    pub table: String,
    pub columns: Vec<String>,
    pub rowid: i64,
    pub old: Vec<Option<i64>>,
    pub new: Vec<Option<i64>>,
    #[serde(default)]
    pub repaired: bool,
}
#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    database_dir: String,
    provider: String,
    rows: Vec<Row>,
    files: Vec<PlanFile>,
    indices: Vec<Index>,
    #[serde(with = "crate::engine::bytes")]
    config_old: Vec<u8>,
    #[serde(with = "crate::engine::bytes")]
    config_new: Vec<u8>,
    #[serde(default)]
    committed: bool,
    #[serde(default)]
    restored: bool,
}
fn ordinal_regex() -> &'static regex::bytes::Regex {
    static R: OnceLock<regex::bytes::Regex> = OnceLock::new();
    R.get_or_init(|| regex::bytes::Regex::new(r#""ordinal"\s*:\s*(\d+)"#).unwrap())
}
#[cfg(test)]
fn boundary(raw: &[u8], offset: usize) -> bool {
    if offset > raw.len() {
        return false;
    }
    if offset == 0 || raw[offset - 1] == b'\n' {
        return true;
    }
    if raw.get(offset).is_some_and(|b| b"\r\n".contains(b)) {
        let start = memrchr(b'\n', &raw[..offset]).map_or(0, |i| i + 1);
        return serde_json::from_slice::<Value>(&raw[start..offset]).is_ok();
    }
    false
}
#[cfg(test)]
fn matches(raw: &[u8], offset: i64, ordinal: Option<i64>, start: bool) -> bool {
    if offset < 0 || !boundary(raw, offset as usize) {
        return false;
    }
    let Some(expected) = ordinal else {
        return true;
    };
    if !start && expected == -1 {
        return offset == 0;
    }
    let mut at = offset as usize;
    if start {
        while raw.get(at).is_some_and(|b| b"\r\n".contains(b)) {
            at += 1;
        }
    } else {
        while at > 0 && b"\r\n".contains(&raw[at - 1]) {
            at -= 1;
        }
        at = memrchr(b'\n', &raw[..at]).map_or(0, |i| i + 1);
    }
    ordinal_regex()
        .captures(&raw[at..raw.len().min(at + 180)])
        .and_then(|c| std::str::from_utf8(&c[1]).ok()?.parse::<i64>().ok())
        == Some(expected)
}
#[cfg(test)]
fn ordinal_positions(raw: &[u8], wanted: &HashSet<i64>) -> Result<HashMap<i64, (u64, u64)>> {
    let cuts = if raw.len() >= 64 * 1024 * 1024 && rayon::current_num_threads() > 1 {
        engine::record_cuts(raw, 8 * 1024 * 1024)?
    } else {
        vec![0, raw.len()]
    };
    ordinal_positions_chunks(raw, wanted, &cuts)
}
#[cfg(test)]
fn ordinal_positions_chunks(
    raw: &[u8],
    wanted: &HashSet<i64>,
    cuts: &[usize],
) -> Result<HashMap<i64, (u64, u64)>> {
    let parts: Vec<_> = cuts
        .par_windows(2)
        .map(|span| ordinal_positions_range(&raw[span[0]..span[1]], wanted, span[0]))
        .collect::<Result<Vec<_>>>()?;
    let mut found = HashMap::new();
    for part in parts {
        for (n, position) in part {
            if found.insert(n, position).is_some_and(|old| old != position) {
                return Err("Ambiguous rollout ordinal".into());
            }
        }
    }
    if wanted.iter().any(|n| !found.contains_key(n)) {
        return Err("Missing rollout ordinal; cannot repair index".into());
    }
    Ok(found)
}
#[cfg(test)]
fn ordinal_positions_range(
    raw: &[u8],
    wanted: &HashSet<i64>,
    offset: usize,
) -> Result<HashMap<i64, (u64, u64)>> {
    let mut found = HashMap::new();
    for cap in ordinal_regex().captures_iter(raw) {
        let n = std::str::from_utf8(&cap[1])?.parse::<i64>()?;
        if !wanted.contains(&n) {
            continue;
        }
        let cap = cap.get(0).unwrap();
        let start = memrchr(b'\n', &raw[..cap.start()]).map_or(0, |i| i + 1);
        let end =
            cap.end() + memchr(b'\n', &raw[cap.end()..]).ok_or("Incomplete ordinal record")? + 1;
        let r: Value = serde_json::from_slice(&raw[start..end])?;
        if r["ordinal"].as_i64() != Some(n) {
            continue;
        }
        if found
            .insert(n, ((start + offset) as u64, (end + offset) as u64))
            .is_some_and(|v| v != ((start + offset) as u64, (end + offset) as u64))
        {
            return Err("Ambiguous rollout ordinal".into());
        }
    }
    Ok(found)
}
fn byte(file: &engine::Rollout, at: u64) -> Result<Option<u8>> {
    if at >= file.size {
        return Ok(None);
    }
    let mut b = [0];
    crate::platform::read_exact_at(&file.file, &mut b, at)?;
    Ok(Some(b[0]))
}
fn file_matches(
    file: &engine::Rollout,
    offset: i64,
    ordinal: Option<i64>,
    start: bool,
) -> Result<bool> {
    let Ok(mut at) = u64::try_from(offset) else {
        return Ok(false);
    };
    if at > file.size {
        return Ok(false);
    }
    if at != 0 && byte(file, at - 1)? != Some(b'\n') {
        if !byte(file, at)?.is_some_and(|b| b"\r\n".contains(&b)) {
            return Ok(false);
        }
        let begin = file.before(at)?;
        let mut parser = serde_json::Deserializer::from_reader(std::io::BufReader::new(
            crate::platform::ReadRange {
                file: &file.file,
                offset: begin,
                end: at,
            },
        ));
        if <serde::de::IgnoredAny as Deserialize>::deserialize(&mut parser).is_err()
            || parser.end().is_err()
        {
            return Ok(false);
        }
    }
    let Some(expected) = ordinal else {
        return Ok(true);
    };
    if !start && expected == -1 {
        return Ok(at == 0);
    }
    if start {
        while byte(file, at)?.is_some_and(|b| b"\r\n".contains(&b)) {
            at += 1;
        }
    } else {
        while at > 0 && byte(file, at - 1)?.is_some_and(|b| b"\r\n".contains(&b)) {
            at -= 1;
        }
        at = file.before(at)?;
    }
    if at == file.size {
        return Ok(false);
    }
    let bytes = file.range(at, (at + 180).min(file.size))?;
    Ok(ordinal_regex()
        .captures(&bytes)
        .and_then(|c| std::str::from_utf8(&c[1]).ok()?.parse::<i64>().ok())
        == Some(expected))
}
fn file_ordinals(
    file: &engine::Rollout,
    wanted: &HashSet<i64>,
) -> Result<HashMap<i64, (u64, u64)>> {
    let mut found = HashMap::new();
    let mut previous_end = 0;
    let mut offset = 0;
    while offset < file.size {
        let end = (offset + 8 * 1024 * 1024).min(file.size);
        let bytes = file.range(offset, (end + 256).min(file.size))?;
        for position in memchr::memmem::find_iter(&bytes, b"\"ordinal\"") {
            let at = offset + position as u64;
            if at >= end {
                break;
            }
            if at < previous_end {
                continue;
            }
            if let Some(cap) = ordinal_regex()
                .captures(&bytes[position..])
                .filter(|c| c.get(0).is_some_and(|m| m.start() == 0))
            {
                let n = std::str::from_utf8(&cap[1])?.parse::<i64>()?;
                if !wanted.contains(&n) {
                    continue;
                }
            }
            let begin = file.before(at)?;
            let finish = file.after(at)?;
            previous_end = finish;
            let actual = if finish - begin > 8 * 1024 * 1024 {
                crate::record::ordinal(file, begin, finish)?
            } else {
                serde_json::from_slice::<Value>(&file.range(begin, finish)?)?["ordinal"].as_i64()
            };
            let Some(actual) = actual.filter(|v| wanted.contains(v)) else {
                continue;
            };
            if found
                .insert(actual, (begin, finish))
                .is_some_and(|v| v != (begin, finish))
            {
                return Err("Ambiguous rollout ordinal".into());
            }
        }
        offset = end;
    }
    if wanted.iter().any(|n| !found.contains_key(n)) {
        return Err("Missing rollout ordinal; cannot repair index".into());
    }
    Ok(found)
}
struct Pending {
    index: Index,
    ordinals: Vec<Option<i64>>,
}
fn spec(table: &str) -> Option<&'static [&'static str]> {
    match table {
        "thread_turns" => Some(&["rollout_byte_offset", "rollout_end_byte_offset"]),
        "thread_history_projection_state" => Some(&["next_rollout_byte_offset"]),
        _ => None,
    }
}
fn load_pending_indices(
    database: &Path,
    infos: &[&Header],
    writable: &HashSet<String>,
) -> Result<HashMap<String, Vec<Pending>>> {
    let db = app::read_db(&database.join("thread_history_1.sqlite"))?;
    db.execute_batch("BEGIN")?;
    let tables = app::tables(&db)?;
    let mut schema = HashMap::new();
    for t in &tables {
        let c = app::columns(&db, t)?;
        if c.iter()
            .any(|v| v.contains("byte_offset") && !spec(t).unwrap_or(&[]).contains(&v.as_str()))
        {
            return Err(format!("Unknown history offset schema: {t}").into());
        }
        schema.insert(t.clone(), c);
    }
    let mut pending: HashMap<String, Vec<Pending>> = HashMap::new();
    let selected: HashMap<_, _> = infos
        .iter()
        .filter(|h| writable.contains(&h.physical))
        .map(|h| (h.physical.as_str(), h.has_ordinal))
        .collect();
    if selected.is_empty() {
        return Ok(pending);
    }
    // One bound JSON array avoids SQLite's parameter limit and lets its existing
    // thread_id indexes skip unrelated histories without changing the database.
    let selected_ids = serde_json::to_string(&selected.keys().collect::<Vec<_>>())?;
    for t in ["thread_turns", "thread_history_projection_state"] {
        let available = schema.get(t).ok_or("Missing history index table")?;
        let cols = spec(t).unwrap();
        let ords: Vec<&str> = if t == "thread_turns" {
            vec!["rollout_ordinal", "rollout_end_ordinal"]
        } else {
            vec!["next_rollout_ordinal"]
        };
        let have = ords.iter().all(|o| available.contains(*o));
        let mut names = cols.to_vec();
        if have {
            names.extend(&ords);
        }
        let mut q = db.prepare(&format!(
            "SELECT thread_id,rowid,{} FROM {t} WHERE thread_id IN (SELECT value FROM json_each(?1))",
            names.join(",")
        ))?;
        let mut rows = q.query([&selected_ids])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let Some(&has_ordinals) = selected.get(id.as_str()) else {
                continue;
            };
            let old: Vec<Option<i64>> = (0..cols.len())
                .map(|i| r.get(i + 2))
                .collect::<std::result::Result<_, _>>()?;
            let ordinals: Vec<Option<i64>> = if have && has_ordinals {
                (0..ords.len())
                    .map(|i| r.get(i + 2 + cols.len()))
                    .collect::<std::result::Result<_, _>>()?
            } else {
                vec![None; cols.len()]
            };
            pending.entry(id).or_default().push(Pending {
                index: Index {
                    table: t.to_owned(),
                    columns: cols.iter().map(|s| (*s).to_owned()).collect(),
                    rowid: r.get(1)?,
                    new: old.clone(),
                    old,
                    repaired: false,
                },
                ordinals,
            });
        }
    }
    Ok(pending)
}
struct CompressedResult {
    index_matched: Vec<bool>,
    base_matched: HashMap<(u64, Option<i64>), bool>,
}
fn plan_files_and_indices(
    database: &Path,
    infos: &[&Header],
    selected: &HashSet<String>,
    writable: &HashSet<String>,
    provider: &str,
) -> Result<(Vec<PlanFile>, Vec<Index>)> {
    let mut pending = load_pending_indices(database, infos, writable)?;
    let header_by_id: HashMap<&str, &Header> =
        infos.iter().map(|&h| (h.physical.as_str(), h)).collect();
    let mut pre_base_queries: HashMap<&str, Vec<(u64, Option<i64>)>> = HashMap::new();
    for h in infos {
        if let Some(base) = &h.history_base
            && let Some(off) = base.end_byte_offset
            && let Some(&parent) = header_by_id.get(base.thread_id.as_str())
            && parent.compressed
        {
            let expected = if parent.has_ordinal {
                base.end_ordinal_exclusive.map(|o| o - 1)
            } else {
                None
            };
            pre_base_queries
                .entry(parent.physical.as_str())
                .or_default()
                .push((off, expected));
        }
    }

    // Schedule largest files first so huge compressed rollouts start at t=0.
    let mut order: Vec<usize> = (0..infos.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(infos[i].stamp.size));

    let scanned: Vec<(usize, PlanFile, Option<CompressedResult>)> = order
        .into_par_iter()
        .map(|idx| -> Result<_> {
            let h = infos[idx];
            let target_provider = selected.contains(&h.owner).then_some(provider);
            let (scan, comp_result) = if h.compressed {
                let mut queries = Vec::new();
                if let Some(list) = pending.get(&h.physical) {
                    for p in list {
                        for (i, &v) in p.index.old.iter().enumerate() {
                            let Some(v) = v else {
                                continue;
                            };
                            let start = p.index.columns[i] == "rollout_byte_offset";
                            let n = p.ordinals[i].map(|n| {
                                if p.index.columns[i] == "next_rollout_byte_offset" {
                                    n - 1
                                } else {
                                    n
                                }
                            });
                            queries.push(engine::OffsetQuery {
                                offset: v,
                                ordinal: n,
                                start,
                            });
                        }
                    }
                }
                let n_index = queries.len();
                let base_pairs = pre_base_queries
                    .get(h.physical.as_str())
                    .cloned()
                    .unwrap_or_default();
                for &(off, ord) in &base_pairs {
                    queries.push(engine::OffsetQuery {
                        offset: i64::try_from(off).unwrap_or(-1),
                        ordinal: ord,
                        start: false,
                    });
                }
                let inspected = engine::inspect_compressed(
                    &app::path_string(&h.path),
                    target_provider,
                    &queries,
                )?;
                let mut base_matched = HashMap::with_capacity(base_pairs.len());
                for (k, pair) in base_pairs.into_iter().enumerate() {
                    base_matched.insert(pair, inspected.matched[n_index + k]);
                }
                let index_matched = inspected.matched[..n_index].to_vec();
                (
                    inspected.scan,
                    Some(CompressedResult {
                        index_matched,
                        base_matched,
                    }),
                )
            } else {
                (
                    engine::scan(&app::path_string(&h.path), target_provider)?,
                    None,
                )
            };
            if !h.stamp.same(&app::stamp(&h.path)?) {
                return Err("Rollout changed during scan".into());
            }
            let mut p = PlanFile {
                path: app::path_string(&h.path),
                physical: h.physical.clone(),
                stamp: h.stamp.clone(),
                patches: scan.patches,
                bases: scan.bases,
                has_ordinals: h.has_ordinal,
                compressed: h.compressed,
                logical_size: h.compressed.then_some(scan.logical_size),
                inplace: false,
                bounded: false,
                temp: String::new(),
                original: String::new(),
                prepared_mtime: None,
                prepared_size: None,
                ends: vec![],
                shifts: vec![],
            };
            p.map_init()?;
            Ok((idx, p, comp_result))
        })
        .collect::<Result<_>>()?;

    let mut ordered = scanned;
    ordered.sort_by_key(|(idx, _, _)| *idx);
    let mut files = Vec::with_capacity(ordered.len());
    let mut comp_results: Vec<Option<CompressedResult>> = Vec::with_capacity(ordered.len());
    for (_, p, c) in ordered {
        files.push(p);
        comp_results.push(c);
    }

    let by_id: HashMap<_, _> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.physical.clone(), i))
        .collect();
    let mut dependencies = vec![0; files.len()];
    let mut children = vec![vec![]; files.len()];
    for (i, f) in files.iter().enumerate() {
        let parents: BTreeSet<_> = f.bases.iter().map(|b| b.physical.clone()).collect();
        dependencies[i] = parents.len();
        for p in parents {
            let &j = by_id.get(&p).ok_or("Missing referenced history")?;
            children[j].push(i);
        }
    }
    let mut ready: VecDeque<_> = dependencies
        .iter()
        .enumerate()
        .filter(|(_, n)| **n == 0)
        .map(|(i, _)| i)
        .collect();
    let mut count = 0;
    // Cache each parent's map/ordinal repairs across children, rather than reopening it per edge.
    let mut maps = HashMap::new();
    let mut repaired: HashMap<(usize, i64), u64> = HashMap::new();
    while let Some(i) = ready.pop_front() {
        for base in files[i].bases.clone() {
            let j = by_id[&base.physical];
            let expected = files[j].has_ordinals.then_some(base.ordinal - 1);
            let mut offset = base.offset;
            if files[j].compressed {
                let matched = comp_results[j]
                    .as_ref()
                    .and_then(|c| c.base_matched.get(&(base.offset, expected)).copied());
                let matched = match matched {
                    Some(v) => v,
                    None => {
                        let q = engine::OffsetQuery {
                            offset: i64::try_from(base.offset).unwrap_or(-1),
                            ordinal: expected,
                            start: false,
                        };
                        engine::inspect_compressed(&files[j].path, None, &[q])?.matched[0]
                    }
                };
                if !matched {
                    let n = expected.ok_or("Invalid history_base without ordinal evidence")?;
                    offset = if let Some(v) = repaired.get(&(j, n)) {
                        *v
                    } else {
                        let v =
                            engine::file_ordinals_compressed(&files[j].path, &HashSet::from([n]))?
                                [&n]
                                .1;
                        repaired.insert((j, n), v);
                        v
                    };
                }
            } else {
                if let std::collections::hash_map::Entry::Vacant(e) = maps.entry(j) {
                    e.insert(engine::Rollout::open(&files[j].path)?);
                }
                let raw = &maps[&j];
                if !file_matches(raw, offset as i64, expected, false)? {
                    let n = expected.ok_or("Invalid history_base without ordinal evidence")?;
                    offset = if let Some(v) = repaired.get(&(j, n)) {
                        *v
                    } else {
                        let v = file_ordinals(raw, &HashSet::from([n]))?[&n].1;
                        repaired.insert((j, n), v);
                        v
                    };
                }
            }
            let new = files[j].map(offset)?;
            if new != base.offset {
                if !writable.contains(&files[i].physical) {
                    return Err(
                        "Referenced ancestor needs history repair; select it explicitly".into(),
                    );
                }
                let mut p = base.patch;
                p.new = new.to_string().into_bytes();
                files[i].patches.push(p);
            }
        }
        files[i].map_init()?;
        count += 1;
        for &child in &children[i] {
            dependencies[child] -= 1;
            if dependencies[child] == 0 {
                ready.push_back(child);
            }
        }
    }
    if count != files.len() {
        return Err("Cyclic history_base".into());
    }

    let mut jobs = Vec::new();
    for (i, f) in files.iter().enumerate() {
        if writable.contains(&f.physical)
            && let Some(p) = pending.remove(&f.physical)
        {
            jobs.push((f, p, comp_results[i].take()));
        }
    }
    let result: Vec<Vec<Index>> = jobs
        .into_par_iter()
        .map(|(f, mut list, comp)| {
            if f.compressed {
                let matched = comp
                    .as_ref()
                    .map(|c| c.index_matched.as_slice())
                    .unwrap_or(&[]);
                let mut q_idx = 0usize;
                let mut needed = HashSet::new();
                let mut repairs = Vec::new();
                for (j, p) in list.iter_mut().enumerate() {
                    for (i, &v) in p.index.old.iter().enumerate() {
                        let Some(v) = v else {
                            continue;
                        };
                        let start = p.index.columns[i] == "rollout_byte_offset";
                        let n = p.ordinals[i].map(|n| {
                            if p.index.columns[i] == "next_rollout_byte_offset" {
                                n - 1
                            } else {
                                n
                            }
                        });
                        if matched[q_idx] {
                            p.index.new[i] = Some(f.map(v as u64)? as i64);
                        } else {
                            let n = n.ok_or("Invalid index without ordinal evidence")?;
                            needed.insert(n);
                            repairs.push((j, i, n, start));
                            p.index.repaired = true;
                        }
                        q_idx += 1;
                    }
                }
                if !needed.is_empty() {
                    let resolved = engine::file_ordinals_compressed(&f.path, &needed)?;
                    for (j, i, n, start) in repairs {
                        let (a, b) = resolved[&n];
                        list[j].index.new[i] = Some(f.map(if start { a } else { b })? as i64);
                    }
                }
                return Ok(list
                    .into_iter()
                    .map(|p| p.index)
                    .filter(|u| u.old != u.new)
                    .collect());
            }
            let raw = engine::Rollout::open(&f.path)?;
            let mut needed = HashSet::new();
            let mut repairs = vec![];
            for (j, p) in list.iter_mut().enumerate() {
                for (i, &v) in p.index.old.iter().enumerate() {
                    let Some(v) = v else {
                        continue;
                    };
                    let start = p.index.columns[i] == "rollout_byte_offset";
                    let n = p.ordinals[i].map(|n| {
                        if p.index.columns[i] == "next_rollout_byte_offset" {
                            n - 1
                        } else {
                            n
                        }
                    });
                    if file_matches(&raw, v, n, start)? {
                        p.index.new[i] = Some(f.map(v as u64)? as i64);
                    } else {
                        let n = n.ok_or("Invalid index without ordinal evidence")?;
                        needed.insert(n);
                        repairs.push((j, i, n, start));
                        p.index.repaired = true;
                    }
                }
            }
            let resolved = if needed.is_empty() {
                HashMap::new()
            } else {
                file_ordinals(&raw, &needed)?
            };
            for (j, i, n, start) in repairs {
                let (a, b) = resolved[&n];
                list[j].index.new[i] = Some(f.map(if start { a } else { b })? as i64);
            }
            Ok(list
                .into_iter()
                .map(|p| p.index)
                .filter(|u| u.old != u.new)
                .collect())
        })
        .collect::<Result<_>>()?;
    Ok((files, result.into_iter().flatten().collect()))
}
fn check_rows(db: &Connection, rows: &[Row], provider: Option<&str>) -> Result<()> {
    let mut q = db.prepare_cached(
        "SELECT model_provider,rollout_path,archived,history_mode FROM threads WHERE id=?",
    )?;
    for r in rows {
        let current: (Option<String>, String, i64, Option<String>) = q.query_row([&r.id], |v| {
            Ok((v.get(0)?, v.get(1)?, v.get(2)?, v.get(3)?))
        })?;
        if current.1 != r.rollout_path
            || current.2 != r.archived
            || current.3 != r.history_mode
            || current.0 != r.model_provider
                && !(provider.is_some() && current.0.as_deref() == provider)
        {
            return Err("Task changed outside migration".into());
        }
    }
    Ok(())
}
fn apply_rows(db: &Connection, rows: &[Row], provider: Option<&str>) -> Result<()> {
    let mut q = db.prepare_cached("UPDATE threads SET model_provider=? WHERE id=?")?;
    for r in rows {
        q.execute(params![provider.or(r.model_provider.as_deref()), r.id])?;
    }
    Ok(())
}
fn check_index(u: &Index) -> Result<()> {
    if spec(&u.table).is_none_or(|s| {
        s.len() != u.columns.len() || !s.iter().zip(&u.columns).all(|(a, b)| a == b)
    }) || u.old.len() != u.columns.len()
        || u.new.len() != u.columns.len()
    {
        return Err("Unknown journal index schema".into());
    }
    Ok(())
}
fn apply_indices(db: &Connection, indices: &[Index], restore: bool) -> Result<()> {
    for u in indices {
        check_index(u)?;
    }
    for table in ["thread_turns", "thread_history_projection_state"] {
        if !indices.iter().any(|u| u.table == table) {
            continue;
        }
        let cols = spec(table).unwrap();
        let set = cols
            .iter()
            .map(|c| format!("{c}=?"))
            .collect::<Vec<_>>()
            .join(",");
        let same = cols
            .iter()
            .map(|c| format!("{c} IS ?"))
            .collect::<Vec<_>>()
            .join(" AND ");
        // Validate and update atomically, including NULLs, with one cached
        // statement per table rather than SELECT + UPDATE for every index row.
        let mut q = db.prepare_cached(&format!(
            "UPDATE {table} SET {set} WHERE rowid=? AND (({same}) OR ({same}))"
        ))?;
        for u in indices.iter().filter(|u| u.table == table) {
            let values = if restore { &u.old } else { &u.new };
            let params = values
                .iter()
                .copied()
                .chain(std::iter::once(Some(u.rowid)))
                .chain(u.old.iter().copied())
                .chain(u.new.iter().copied());
            if q.execute(params_from_iter(params))? != 1 {
                return Err("History index changed outside migration".into());
            }
        }
    }
    Ok(())
}

fn journal_write(home: &Path, j: &Journal) -> Result<()> {
    app::atomic_write(&home.join(app::JOURNAL), &serde_json::to_vec(j)?)
}
fn config_write(settings: &Settings, old: &[u8], new: &[u8], check_closed: bool) -> Result<()> {
    if check_closed {
        app::ensure_closed()?;
    }
    let path = settings.home.join("config.toml");
    if fs::read(&path)? != old {
        return Err("Configuration changed outside migration".into());
    }
    if old != new {
        app::atomic_write(&path, new)?;
    }
    Ok(())
}
fn inplace(file: &PlanFile, restore: bool) -> Result<()> {
    let mut f = OpenOptions::new().read(true).write(true).open(&file.path)?;
    if f.metadata()?.len() != file.stamp.size {
        return Err("Rollout file size changed".into());
    }
    for p in &file.patches {
        if p.new.len() != p.old.len() {
            return Err("Invalid in-place journal patch".into());
        }
        f.seek(SeekFrom::Start(p.start))?;
        let mut actual = vec![0; p.old.len()];
        f.read_exact(&mut actual)?;
        if actual != p.old
            && (!restore
                || !actual
                    .iter()
                    .zip(&p.old)
                    .zip(&p.new)
                    .all(|((&v, &a), &b)| v == a || v == b))
        {
            return Err("Rollout field changed outside migration".into());
        }
    }
    for p in &file.patches {
        f.seek(SeekFrom::Start(p.start))?;
        f.write_all(if restore { &p.old } else { &p.new })?;
    }
    f.sync_all()?;
    drop(f);
    app::restore_times(Path::new(&file.path), &file.stamp)
}
fn cleanup_committed(home: &Path, files: &[PlanFile], check_closed: bool) -> Result<()> {
    if check_closed {
        app::ensure_closed()?;
    }
    for f in files {
        app::remove(Path::new(&f.temp))?;
        app::remove(Path::new(&f.original))?;
        if f.bounded {
            app::remove(Path::new(&format!("{}{}", f.path, crate::transfer::SUFFIX)))?;
        }
    }
    app::remove(&home.join(app::JOURNAL))
}
pub fn recover(settings: &Settings) -> Result<bool> {
    recover_inner(settings, true)
}
fn recover_inner(settings: &Settings, check_closed: bool) -> Result<bool> {
    let path = settings.home.join(app::JOURNAL);
    if !path.exists() {
        return Ok(false);
    }
    if check_closed {
        app::ensure_closed()?;
    }
    let mut value: Value = serde_json::from_slice(&fs::read(&path)?)?;
    if value["version"] == 2 {
        value["files"] = json!([]);
        value["indices"] = json!([]);
    }
    let mut j: Journal = serde_json::from_value(value)?;
    if ![2, 3, 4, 5, 6].contains(&j.version)
        || app::norm(Path::new(&j.database_dir))? != settings.database
    {
        return Err("Recovery journal version/database mismatch".into());
    }
    let roots = app::roots(&settings.home)?;
    for f in &mut j.files {
        let p = Path::new(&f.path);
        app::checked(p.parent().ok_or("Invalid journal path")?, &roots)?;
        if f.temp != format!("{}.provider-new", f.path)
            || f.original != format!("{}.provider-original", f.path)
        {
            return Err("Invalid journal staging path".into());
        }
        if f.compressed && f.inplace {
            return Err("Invalid compressed journal entry".into());
        }
        f.map_init()?;
        if f.bounded
            && (![5, 6].contains(&j.version) || f.inplace || f.compressed || f.stamp.links != 1)
        {
            return Err("Invalid bounded transfer journal".into());
        }
    }
    for u in &j.indices {
        check_index(u)?;
    }
    if j.committed || j.restored {
        cleanup_committed(&settings.home, &j.files, check_closed)?;
        return Ok(true);
    }
    let config = fs::read(settings.home.join("config.toml"))?;
    if config != j.config_old && config != j.config_new {
        return Err("Configuration changed outside recovery".into());
    }
    let mut state = app::write_db(&settings.database.join("state_5.sqlite"))?;
    let mut history = app::write_db(&settings.database.join("thread_history_1.sqlite"))?;
    let st = state.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let ht = history.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    check_rows(&st, &j.rows, Some(&j.provider))?;
    apply_indices(&ht, &j.indices, true)?;
    // Validate every rollback file before restoring any file.
    for f in &j.files {
        let p = Path::new(&f.path);
        if f.bounded {
            // The transfer ledger owns the source-prefix/destination-suffix boundary.
            continue;
        } else if f.inplace {
            let source = File::open(p)?;
            if source.metadata()?.len() != f.stamp.size {
                return Err("Recovery file size changed".into());
            }
            for patch in &f.patches {
                let mut actual = vec![0; patch.old.len()];
                crate::platform::read_exact_at(&source, &mut actual, patch.start)?;
                if !actual
                    .iter()
                    .zip(&patch.old)
                    .zip(&patch.new)
                    .all(|((&v, &a), &b)| v == a || v == b)
                {
                    return Err("Recovery field changed outside migration".into());
                }
            }
        } else if Path::new(&f.original).exists() {
            if !f.stamp.same(&app::stamp(Path::new(&f.original))?) {
                return Err("Original rollout changed outside migration".into());
            }
            if p.exists() {
                let s = app::stamp(p)?;
                let expected_size = if f.compressed {
                    f.prepared_size
                        .ok_or("Missing prepared compressed size in journal")?
                } else {
                    f.output_logical_size()?
                };
                if s.size != expected_size
                    || s.mtime != f.stamp.mtime && Some(s.mtime) != f.prepared_mtime
                {
                    return Err("Replacement rollout changed outside migration".into());
                }
            }
        } else if !f.stamp.same(&app::stamp(p)?) {
            return Err("Unmodified rollout changed outside migration".into());
        }
    }
    for f in &j.files {
        let p = Path::new(&f.path);
        if f.bounded {
            crate::transfer::restore(f)?;
        } else if f.inplace {
            inplace(f, true)?;
        } else if Path::new(&f.original).exists() {
            app::replace(Path::new(&f.original), p)?;
        }
        app::remove(Path::new(&f.temp))?;
        app::restore_times(p, &f.stamp)?;
    }
    apply_rows(&st, &j.rows, None)?;
    config_write(settings, &config, &j.config_old, check_closed)?;
    ht.commit()?;
    st.commit()?;
    j.restored = true;
    journal_write(&settings.home, &j)?;
    cleanup_committed(&settings.home, &j.files, check_closed)?;
    Ok(true)
}
pub struct Plan {
    pub files: Vec<PlanFile>,
    pub indices: Vec<Index>,
    pub rows: Vec<Row>,
    pub groups: usize,
    pub config_new: Vec<u8>,
}
pub fn plan(
    settings: &Settings,
    data: &Catalog,
    ids: &HashSet<String>,
    provider: &str,
) -> Result<Plan> {
    let groups: Vec<_> = data
        .groups
        .iter()
        .filter(|g| g.ids.iter().any(|id| ids.contains(id)))
        .collect();
    let rows: Vec<_> = groups.iter().flat_map(|g| g.rows.clone()).collect();
    if ids.is_empty() || !ids.iter().all(|id| rows.iter().any(|r| &r.id == id)) {
        return Err("Selected conversations no longer exist".into());
    }
    for g in &groups {
        if !g.issues.is_empty() {
            return Err(g.issues.join("; ").into());
        }
    }
    if rows
        .iter()
        .any(|r| r.history_mode.as_deref() != Some("paginated"))
    {
        return Err("Unsupported history mode; no writes made".into());
    }
    let config_new = settings.new_config(provider)?;
    let selected: HashSet<_> = groups.iter().flat_map(|g| g.ids.iter().cloned()).collect();
    let mut writable: HashSet<usize> = groups
        .iter()
        .flat_map(|g| g.files.iter().copied())
        .collect();
    let by_id: HashMap<_, _> = data
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.physical.as_str(), i))
        .collect();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, f) in data.files.iter().enumerate() {
        if let Some(&p) = f
            .history_base
            .as_ref()
            .and_then(|b| by_id.get(b.thread_id.as_str()))
        {
            children.entry(p).or_default().push(i);
        }
    }
    // Retag only selected owners. Other branches may need cursor updates when
    // a referenced file changes length; ancestors remain read-only context.
    let mut stack: Vec<_> = writable.iter().copied().collect();
    while let Some(i) = stack.pop() {
        if let Some(next) = children.get(&i) {
            for &child in next {
                if writable.insert(child) {
                    stack.push(child);
                }
            }
        }
    }
    let mut scope = writable.clone();
    let mut stack: Vec<_> = scope.iter().copied().collect();
    while let Some(i) = stack.pop() {
        if data.files[i].has_history_base {
            let parent = *data.files[i]
                .history_base
                .as_ref()
                .and_then(|b| by_id.get(b.thread_id.as_str()))
                .ok_or("Missing referenced history")?;
            if scope.insert(parent) {
                stack.push(parent);
            }
        }
    }
    for group in &data.groups {
        if group.files.iter().any(|i| scope.contains(i)) {
            if !group.issues.is_empty() {
                return Err(group.issues.join("; ").into());
            }
            if group
                .rows
                .iter()
                .any(|r| r.history_mode.as_deref() != Some("paginated"))
            {
                return Err("Unsupported referenced history mode; no writes made".into());
            }
        }
    }
    let infos: Vec<_> = data
        .files
        .iter()
        .enumerate()
        .filter(|(i, _)| scope.contains(i))
        .map(|(_, f)| f)
        .collect();
    let writable: HashSet<_> = writable
        .iter()
        .map(|&i| data.files[i].physical.clone())
        .collect();
    let (files, indices) =
        plan_files_and_indices(&settings.database, &infos, &selected, &writable, provider)?;
    Ok(Plan {
        files,
        indices,
        rows,
        groups: groups.len(),
        config_new,
    })
}
pub fn migrate(
    settings: &Settings,
    ids: &HashSet<String>,
    all: bool,
    provider: &str,
    selection: Option<&Value>,
    report: &(dyn Fn(String) + Sync),
) -> Result<Value> {
    migrate_inner(settings, ids, all, provider, selection, report, true)
}
fn migrate_inner(
    settings: &Settings,
    ids: &HashSet<String>,
    all: bool,
    provider: &str,
    selection: Option<&Value>,
    report: &(dyn Fn(String) + Sync),
    check_closed: bool,
) -> Result<Value> {
    let start = Instant::now();
    let _lock = app::lock(&settings.home)?;
    if check_closed {
        app::ensure_closed()?;
    }
    recover_inner(settings, check_closed)?;
    // Reload config after recovery; never apply a stale settings snapshot.
    let pending = settings.new_provider.clone();
    let update_default = settings.update_default;
    let mut settings = Settings::load(&settings.home)?;
    settings.new_provider = pending;
    settings.update_default = update_default;
    report("Reading conversations and subagents".into());
    let data = app::catalog(&settings)?;
    let all_ids: HashSet<_> = if all {
        data.groups
            .iter()
            .filter(|g| !g.archived)
            .map(|g| g.root.clone())
            .collect()
    } else {
        HashSet::new()
    };
    let ids = if all { &all_ids } else { ids };
    report("Scanning provider records and reconciling history indices".into());
    let p = plan(&settings, &data, ids, provider)?;
    let changed = p
        .rows
        .iter()
        .filter(|r| r.model_provider.as_deref() != Some(provider))
        .count();
    let mut files: Vec<_> = p
        .files
        .iter()
        .filter(|f| !f.patches.is_empty())
        .cloned()
        .collect();
    // Place compressed files first (largest-first for optimal parallel scheduling),
    // followed by plain files (which share bounded-transfer budgets).
    files.sort_by_key(|f| (!f.compressed, std::cmp::Reverse(f.stamp.size)));
    let mut retained = 0;
    for f in &mut files {
        f.inplace = !f.compressed
            && f.stamp.links == 1
            && f.patches.iter().all(|p| p.old.len() == p.new.len());
        f.bounded = !f.compressed && !f.inplace && f.stamp.links == 1;
        if f.bounded && f.output_logical_size()? <= crate::transfer::RETAINED - retained {
            // Keep the cheaper whole-file transaction only within a fixed total budget.
            retained += f.output_logical_size()?;
            f.bounded = false;
        }
        f.temp = format!("{}.provider-new", f.path);
        f.original = format!("{}.provider-original", f.path);
        if Path::new(&f.temp).exists()
            || Path::new(&f.original).exists()
            || Path::new(&format!("{}{}", f.path, crate::transfer::SUFFIX)).exists()
        {
            return Err("Unrecognized staging files; recovery required".into());
        }
    }
    let rewritten: u64 = files
        .iter()
        .filter(|f| !f.inplace)
        .map(|f| f.stamp.size)
        .sum();
    let repaired = p.indices.iter().filter(|u| u.repaired).count();
    let mut needed: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut workspace: BTreeMap<PathBuf, (u64, u64)> = BTreeMap::new();
    let mut volumes: HashMap<&Path, PathBuf> = HashMap::new();
    for f in &files {
        if !f.inplace {
            let directory = Path::new(&f.path)
                .parent()
                .ok_or("Missing history directory")?;
            let root = match volumes.entry(directory) {
                std::collections::hash_map::Entry::Occupied(v) => v.get().clone(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(crate::platform::volume(directory)?).clone()
                }
            };
            let bytes = if f.bounded {
                let entry = workspace.entry(root.clone()).or_default();
                entry.0 += f.output_logical_size()?.min(crate::transfer::BATCH);
                entry.1 += 1;
                f.output_logical_size()?.saturating_sub(f.stamp.size) + 8192
            } else {
                f.estimated_staged_bytes()?
            };
            *needed.entry(root).or_default() += bytes;
        }
    }
    for (volume, (bytes, count)) in workspace {
        *needed.entry(volume).or_default() +=
            bytes.min(crate::transfer::BATCH) + count.min(16) * crate::transfer::TAIL + 1024 * 1024;
    }
    crate::diagnostics::check_space(&settings, &p, &files, ids, provider, selection, &needed)?;
    let count = files.len();
    let tasks = p.rows.len();
    let groups = p.groups;
    if count == 0 && changed == 0 && p.indices.is_empty() && p.config_new == settings.raw {
        return Ok(
            json!({"groups":groups,"tasks":tasks,"changed":0,"files":0,"seconds":start.elapsed().as_secs_f64()}),
        );
    }
    let mut j = Journal {
        version: 6,
        database_dir: app::path_string(&settings.database),
        provider: provider.into(),
        rows: p.rows,
        files,
        indices: p.indices,
        config_old: settings.raw.clone(),
        config_new: p.config_new,
        committed: false,
        restored: false,
    };
    if check_closed {
        app::ensure_closed()?;
    }
    journal_write(&settings.home, &j)?;
    let result = (|| -> Result<()> {
        report(format!(
            "Preparing {} files; {:.1} MiB to rewrite; {} index repairs",
            count,
            rewritten as f64 / 1048576.,
            repaired
        ));
        let split = j.files.partition_point(|f| f.compressed);
        if split > 0 {
            let total_threads = rayon::current_num_threads().max(1);
            let n_large = j.files[..split]
                .iter()
                .filter(|f| f.logical_size() >= 4 * 1024 * 1024)
                .count();
            j.files[..split]
                .par_iter_mut()
                .try_for_each(|f| -> Result<()> {
                    let mt = if f.logical_size() >= 4 * 1024 * 1024 {
                        (total_threads / n_large.max(1)).clamp(2, 16) as u32
                    } else if split == 1 && f.logical_size() >= 2 * 1024 * 1024 {
                        total_threads.min(16) as u32
                    } else {
                        0
                    };
                    engine::copy_compressed(&f.path, &f.temp, &f.patches, f.logical_size(), mt)?;
                    let staged = app::stamp(Path::new(&f.temp))?;
                    f.prepared_mtime = Some(staged.mtime);
                    f.prepared_size = Some(staged.size);
                    Ok(())
                })?;
        }
        let mut begin = split;
        while begin < j.files.len() {
            let mut end = begin;
            while end < j.files.len() && end - begin < 16 {
                end += 1;
            }
            let sizes = j.files[begin..end]
                .iter()
                .map(|f| {
                    if f.inplace {
                        Ok(0)
                    } else {
                        f.output_logical_size()
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            let budgets = crate::transfer::budgets(&sizes);
            j.files[begin..end]
                .par_iter_mut()
                .zip(budgets.par_iter())
                .filter(|(f, _)| !f.inplace)
                .try_for_each(|(f, batch)| -> Result<()> {
                    if f.bounded {
                        crate::transfer::prepare(f, *batch)?;
                    } else {
                        // Parallelize within a dominant file; balanced batches already
                        // have enough independent file jobs to occupy the worker pool.
                        engine::copy(&f.path, &f.temp, &f.patches, *batch)?;
                    }
                    f.prepared_mtime = Some(app::stamp(Path::new(&f.temp))?.mtime);
                    Ok(())
                })?;
            begin = end;
        }
        journal_write(&settings.home, &j)?;
        let mut state = app::write_db(&settings.database.join("state_5.sqlite"))?;
        let mut history = app::write_db(&settings.database.join("thread_history_1.sqlite"))?;
        let st = state.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ht = history.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        check_rows(&st, &j.rows, None)?;
        if check_closed {
            app::ensure_closed()?;
        }
        let changed_files: HashMap<_, _> = j.files.iter().map(|f| (f.path.as_str(), f)).collect();
        for f in &p.files {
            let changed = changed_files.get(f.path.as_str());
            if let Some(changed) = changed.filter(|f| !f.inplace) {
                let staged = app::stamp(Path::new(&changed.temp))?;
                let expected_size = if changed.compressed {
                    changed
                        .prepared_size
                        .ok_or("Missing prepared compressed size")?
                } else {
                    changed.output_logical_size()?
                };
                if staged.size != expected_size || Some(staged.mtime) != changed.prepared_mtime {
                    return Err("Prepared history changed outside migration".into());
                }
            }
            if changed.is_some_and(|f| f.bounded) {
                if app::stamp(Path::new(&f.path))?.size != 0 {
                    return Err("Consumed history changed during preparation".into());
                }
                continue;
            }
            if !f.stamp.same(&app::stamp(Path::new(&f.path))?) {
                return Err("History changed during preparation".into());
            }
        }
        report("Committing files, indices and configuration".into());
        // Independent file commits can overlap their fsync waits. Journal covers every file.
        j.files.par_iter().try_for_each(|f| {
            let path = Path::new(&f.path);
            if f.inplace {
                inplace(f, false)?;
            } else {
                app::replace(path, Path::new(&f.original))?;
                app::replace(Path::new(&f.temp), path)?;
                app::restore_times(path, &f.stamp)?;
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })?;
        apply_indices(&ht, &j.indices, false)?;
        apply_rows(&st, &j.rows, Some(provider))?;
        config_write(&settings, &j.config_old, &j.config_new, check_closed)?;
        ht.commit()?;
        st.commit()?;
        j.committed = true;
        journal_write(&settings.home, &j)?;
        // The just-written journal is already in memory and validated. Recovery
        // still reads and validates disk journals after an interrupted process.
        cleanup_committed(&settings.home, &j.files, check_closed)?;
        Ok(())
    })();
    if let Err(e) = result {
        if let Err(recovery) = recover_inner(&settings, check_closed) {
            return Err(format!(
                "{e}; recovery stopped: {recovery}. Keep Codex closed and preserve the journal."
            )
            .into());
        }
        return Err(e);
    }
    Ok(
        json!({"groups":groups,"tasks":tasks,"changed":changed,"files":count,"rewritten_bytes":rewritten,"repaired_indices":repaired,"seconds":start.elapsed().as_secs_f64()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_index_reads_match_original_validation_and_repairs() {
        let raw =
            b"{\"ordinal\":0}\r\n{\"ordinal\":1,\"payload\":{\"ordinal\":1}}\n{\"ordinal\":2}\n";
        let path = std::env::temp_dir().join(format!("switcher-index-{}", std::process::id()));
        fs::write(&path, raw).unwrap();
        let file = engine::Rollout::open(path.to_str().unwrap()).unwrap();
        for offset in -1..=raw.len() as i64 + 1 {
            for ordinal in [None, Some(-1), Some(0), Some(1), Some(2)] {
                for start in [true, false] {
                    assert_eq!(
                        file_matches(&file, offset, ordinal, start).unwrap(),
                        matches(raw, offset, ordinal, start),
                        "offset={offset} ordinal={ordinal:?} start={start}"
                    );
                }
            }
        }
        assert_eq!(
            file_ordinals(&file, &HashSet::from([0, 1, 2])).unwrap(),
            ordinal_positions(raw, &HashSet::from([0, 1, 2])).unwrap()
        );
        drop(file);
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn ordinal_partition_boundaries_and_ambiguity() {
        let raw =
            b"{\"ordinal\":0}\r\n{\"ordinal\":1,\"payload\":{\"ordinal\":1}}\n{\"ordinal\":2}\n";
        let wanted = HashSet::from([0, 1, 2]);
        let expected = ordinal_positions(raw, &wanted).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for block in 1..=raw.len() {
            let cuts = engine::record_cuts(raw, block).unwrap();
            assert_eq!(
                pool.install(|| ordinal_positions_chunks(raw, &wanted, &cuts))
                    .unwrap(),
                expected
            );
        }
        let duplicate = b"{\"ordinal\":0}\n{\"ordinal\":0}\n";
        assert!(
            ordinal_positions_chunks(
                duplicate,
                &HashSet::from([0]),
                &engine::record_cuts(duplicate, 1).unwrap()
            )
            .is_err()
        );
        assert!(ordinal_positions(raw, &HashSet::from([999])).is_err());
    }
    #[test]
    fn index_cas_preserves_nulls_and_rejects_external_changes() {
        let db = Connection::open_in_memory().unwrap();
        apply_indices(&db, &[], false).unwrap();
        db.execute_batch("CREATE TABLE thread_turns(rollout_byte_offset INTEGER,rollout_end_byte_offset INTEGER); INSERT INTO thread_turns VALUES(1,NULL)").unwrap();
        let mut change = Index {
            table: "thread_turns".into(),
            columns: spec("thread_turns")
                .unwrap()
                .iter()
                .map(|s| (*s).into())
                .collect(),
            rowid: 1,
            old: vec![Some(1), None],
            new: vec![Some(2), Some(3)],
            repaired: false,
        };
        for _ in 0..2 {
            apply_indices(&db, std::slice::from_ref(&change), false).unwrap();
        }
        let read = || {
            db.query_row(
                "SELECT rollout_byte_offset,rollout_end_byte_offset FROM thread_turns",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(read(), (2, Some(3)));
        apply_indices(&db, std::slice::from_ref(&change), true).unwrap();
        assert_eq!(read(), (1, None));
        db.execute("UPDATE thread_turns SET rollout_byte_offset=9", [])
            .unwrap();
        assert!(apply_indices(&db, std::slice::from_ref(&change), false).is_err());
        assert_eq!(read(), (9, None));
        change.rowid = 99;
        assert!(apply_indices(&db, std::slice::from_ref(&change), true).is_err());
    }

    fn write_zst(path: &Path, data: &[u8]) {
        let mut out = Vec::new();
        let mut enc =
            zstd::stream::write::Encoder::new(&mut out, engine::COMPRESSION_LEVEL).unwrap();
        enc.set_pledged_src_size(Some(data.len() as u64)).unwrap();
        enc.write_all(data).unwrap();
        enc.finish().unwrap();
        fs::write(path, out).unwrap();
    }

    fn read_zst(path: &Path) -> Vec<u8> {
        let mut out = Vec::new();
        zstd::stream::read::Decoder::new(File::open(path).unwrap())
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn compressed_offset_validation_matches_plain_across_every_boundary() {
        let raw =
            b"{\"ordinal\":0}\r\n{\"ordinal\":1,\"payload\":{\"ordinal\":1}}\n{\"ordinal\":2}\n";
        let path = std::env::temp_dir().join(format!(
            "switcher-zstd-idx-{}.jsonl.zst",
            std::process::id()
        ));
        // Split across 2 concatenated zstd frames to verify multi-frame boundaries too.
        let mut encoded = Vec::new();
        for part in [&raw[..18], &raw[18..]] {
            let mut enc = zstd::stream::write::Encoder::new(&mut encoded, 3).unwrap();
            enc.write_all(part).unwrap();
            enc.finish().unwrap();
        }
        fs::write(&path, encoded).unwrap();

        let mut queries = Vec::new();
        let mut expected = Vec::new();
        for offset in -1..=raw.len() as i64 + 1 {
            for ordinal in [None, Some(-1), Some(0), Some(1), Some(2)] {
                for start in [true, false] {
                    queries.push(engine::OffsetQuery {
                        offset,
                        ordinal,
                        start,
                    });
                    expected.push(matches(raw, offset, ordinal, start));
                }
            }
        }
        let inspected = engine::inspect_compressed(path.to_str().unwrap(), None, &queries).unwrap();
        assert_eq!(inspected.scan.logical_size, raw.len() as u64);
        for (i, q) in queries.iter().enumerate() {
            assert_eq!(
                inspected.matched[i], expected[i],
                "offset={} ordinal={:?} start={}",
                q.offset, q.ordinal, q.start
            );
        }
        assert_eq!(
            engine::file_ordinals_compressed(path.to_str().unwrap(), &HashSet::from([0, 1, 2]))
                .unwrap(),
            ordinal_positions(raw, &HashSet::from([0, 1, 2])).unwrap()
        );
        // Duplicate and missing ordinals must fail.
        write_zst(&path, b"{\"ordinal\":0}\n{\"ordinal\":0}\n");
        assert!(
            engine::file_ordinals_compressed(path.to_str().unwrap(), &HashSet::from([0])).is_err()
        );
        assert!(
            engine::file_ordinals_compressed(path.to_str().unwrap(), &HashSet::from([99])).is_err()
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn compressed_end_to_end_migration_fork_repair_and_recovery() {
        let home = std::env::temp_dir().join(format!(
            "switcher-zstd-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sessions = home.join("sessions").join("2026").join("12").join("01");
        let archived = home.join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archived).unwrap();

        let config_raw = concat!(
            "model_provider = \"openai\"\n",
            "[model_providers.my-long-proxy]\n",
            "name = \"My Long Proxy\"\n",
            "base_url = \"http://127.0.0.1:3000/v1\"\n",
            "wire_api = \"responses\"\n",
        );
        fs::write(home.join("config.toml"), config_raw).unwrap();

        let id_a = "01a20000-0000-7000-8000-000000000001";
        let id_b = "01a20000-0000-7000-8000-000000000002";
        let id_c = "01a20000-0000-7000-8000-000000000003";
        let phys_c = "01a20000-0000-7000-8000-000000000099";
        let id_d = "01a20000-0000-7000-8000-000000000004";

        let a_line0 = format!(
            "{{\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id_a}\",\"model_provider\":\"openai\"}}}}\n"
        );
        let a_line1 = "{\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{\"type\":\"thread_settings_applied\",\"thread_settings\":{\"model_provider_id\":\"openai\"}}}\n";
        let a_line2 = "{\"ordinal\":2,\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"text\":\"hello\"}}\n";
        let a_raw = format!("{a_line0}{a_line1}{a_line2}");
        let a_plain_db_path = sessions.join(format!("rollout-2026-12-01T10-00-00-{id_a}.jsonl"));
        let a_zst_path = sessions.join(format!("rollout-2026-12-01T10-00-00-{id_a}.jsonl.zst"));
        write_zst(&a_zst_path, a_raw.as_bytes());

        // Fork B references A's uncompressed end_byte_offset right after line 1.
        let b_base_offset = (a_line0.len() + a_line1.len()) as u64;
        let b_line0 = format!(
            "{{\"ordinal\":2,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id_b}\",\"model_provider\":\"openai\",\"forked_from_id\":\"{id_a}\",\"history_base\":{{\"thread_id\":\"{id_a}\",\"end_byte_offset\":{b_base_offset},\"end_ordinal_exclusive\":2}}}}}}\n"
        );
        let b_line1 = "{\"ordinal\":3,\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"text\":\"fork\"}}\n";
        let b_raw = format!("{b_line0}{b_line1}");
        let b_plain_db_path = sessions.join(format!("rollout-2026-12-01T10-05-00-{id_b}.jsonl"));
        let b_zst_path = sessions.join(format!("rollout-2026-12-01T10-05-00-{id_b}.jsonl.zst"));
        write_zst(&b_zst_path, b_raw.as_bytes());

        // Edited archived thread C has `_<phys_c>.jsonl.zst` stored directly in state_5.sqlite.
        let c_raw = format!(
            "{{\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id_c}\",\"model_provider\":\"openai\"}}}}\n"
        );
        let c_zst_path = archived.join(format!(
            "rollout-2026-12-01T10-10-00-{id_c}_{phys_c}.jsonl.zst"
        ));
        write_zst(&c_zst_path, c_raw.as_bytes());

        // Conflict thread D has both `.jsonl` and `.jsonl.zst` on disk.
        let d_raw = format!(
            "{{\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id_d}\",\"model_provider\":\"openai\"}}}}\n"
        );
        let d_plain_path = sessions.join(format!("rollout-2026-12-01T10-15-00-{id_d}.jsonl"));
        let d_zst_path = sessions.join(format!("rollout-2026-12-01T10-15-00-{id_d}.jsonl.zst"));
        fs::write(&d_plain_path, d_raw.as_bytes()).unwrap();
        write_zst(&d_zst_path, d_raw.as_bytes());

        let state = Connection::open(home.join("state_5.sqlite")).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY,
                    rollout_path TEXT NOT NULL,
                    model_provider TEXT NOT NULL,
                    archived INTEGER NOT NULL DEFAULT 0,
                    history_mode TEXT NOT NULL DEFAULT 'paginated',
                    title TEXT NOT NULL DEFAULT '',
                    cwd TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL DEFAULT 0,
                    source TEXT NOT NULL DEFAULT 'cli'
                );",
            )
            .unwrap();
        for (id, path, arch, title, upd) in [
            (id_a, &a_plain_db_path, 0, "Root A", 300),
            (id_b, &b_plain_db_path, 0, "Fork B", 200),
            (id_c, &c_zst_path, 1, "Edited C", 100),
            (id_d, &d_plain_path, 0, "Conflict D", 50),
        ] {
            state
                .execute(
                    "INSERT INTO threads(id,rollout_path,model_provider,archived,history_mode,title,updated_at) VALUES(?,?,'openai',?,'paginated',?,?)",
                    params![id, path.to_string_lossy().as_ref(), arch, title, upd],
                )
                .unwrap();
        }
        drop(state);

        let history = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        history
            .execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT NOT NULL,
                    turn_id TEXT NOT NULL,
                    rollout_ordinal INTEGER NOT NULL,
                    rollout_byte_offset INTEGER,
                    rollout_end_ordinal INTEGER,
                    rollout_end_byte_offset INTEGER
                );
                CREATE TABLE thread_history_projection_state (
                    thread_id TEXT PRIMARY KEY,
                    next_rollout_byte_offset INTEGER NOT NULL,
                    next_rollout_ordinal INTEGER NOT NULL
                );",
            )
            .unwrap();
        // Deliberately store a stale byte offset (999) for A's turn start to test ordinal repair!
        history
            .execute(
                "INSERT INTO thread_turns VALUES(?,?,?,?,?,?)",
                params![id_a, "t1", 1i64, 999i64, 2i64, a_raw.len() as i64],
            )
            .unwrap();
        history
            .execute(
                "INSERT INTO thread_history_projection_state VALUES(?,?,?)",
                params![id_a, a_raw.len() as i64, 3i64],
            )
            .unwrap();
        history
            .execute(
                "INSERT INTO thread_turns VALUES(?,?,?,?,?,?)",
                params![
                    id_b,
                    "t1",
                    3i64,
                    b_line0.len() as i64,
                    3i64,
                    b_raw.len() as i64
                ],
            )
            .unwrap();
        history
            .execute(
                "INSERT INTO thread_history_projection_state VALUES(?,?,?)",
                params![id_b, b_raw.len() as i64, 4i64],
            )
            .unwrap();
        drop(history);

        let settings = Settings::load(&home).unwrap();
        let cat = app::catalog(&settings).unwrap();
        assert_eq!(cat.groups.len(), 4);
        assert_eq!(cat.files.len(), 4);
        let group = |id: &str| cat.groups.iter().find(|g| g.root == id).unwrap();
        assert!(group(id_a).issues.is_empty());
        assert!(group(id_b).issues.is_empty());
        assert!(group(id_c).issues.is_empty());
        assert_eq!(group(id_b).forked_from.as_deref(), Some(id_a));
        assert!(
            cat.files
                .iter()
                .any(|f| f.owner == id_c && f.physical == phys_c && f.compressed),
            "physical UUID must strip .jsonl.zst"
        );
        assert!(
            group(id_d)
                .issues
                .iter()
                .any(|s| s.contains("Both plain and compressed"))
        );

        // Switching the conflicted conversation D must fail cleanly.
        assert!(
            plan(
                &settings,
                &cat,
                &HashSet::from([id_d.into()]),
                "my-long-proxy"
            )
            .is_err()
        );

        // Save original compressed bytes and stamps before migrating A.
        let a_orig_bytes = fs::read(&a_zst_path).unwrap();
        let b_orig_bytes = fs::read(&b_zst_path).unwrap();
        let a_orig_stamp = app::stamp(&a_zst_path).unwrap();

        let summary = migrate_inner(
            &settings,
            &HashSet::from([id_a.into()]),
            false,
            "my-long-proxy",
            None,
            &|_| {},
            false,
        )
        .unwrap();
        assert_eq!(summary["files"], 2); // A + fork B (cursor update)
        assert_eq!(summary["repaired_indices"], 1);

        // A stayed compressed with pledged frame size and updated providers.
        assert!(!a_plain_db_path.exists());
        assert!(a_zst_path.exists());
        let a_new_zst = fs::read(&a_zst_path).unwrap();
        let a_new_dec = read_zst(&a_zst_path);
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(&a_new_zst[..a_new_zst.len().min(18)]).unwrap(),
            Some(a_new_dec.len() as u64)
        );
        let a_lines: Vec<&str> = std::str::from_utf8(&a_new_dec).unwrap().lines().collect();
        let a0: Value = serde_json::from_str(a_lines[0]).unwrap();
        let a1: Value = serde_json::from_str(a_lines[1]).unwrap();
        assert_eq!(a0["payload"]["model_provider"], "my-long-proxy");
        assert_eq!(
            a1["payload"]["thread_settings"]["model_provider_id"],
            "my-long-proxy"
        );
        assert_eq!(app::stamp(&a_zst_path).unwrap().mtime, a_orig_stamp.mtime);

        // Fork B stayed on openai, stayed compressed, and shifted its history_base.end_byte_offset!
        let b_new_dec = read_zst(&b_zst_path);
        let b_lines: Vec<&str> = std::str::from_utf8(&b_new_dec).unwrap().lines().collect();
        let b0: Value = serde_json::from_str(b_lines[0]).unwrap();
        assert_eq!(b0["payload"]["model_provider"], "openai");
        let expected_b_base = (a_lines[0].len() + 1 + a_lines[1].len() + 1) as u64;
        assert_eq!(
            b0["payload"]["history_base"]["end_byte_offset"],
            expected_b_base
        );

        // Verify SQLite state and repaired/shifted uncompressed byte offsets.
        let state = Connection::open(home.join("state_5.sqlite")).unwrap();
        let prov_a: String = state
            .query_row(
                "SELECT model_provider FROM threads WHERE id=?",
                [id_a],
                |r| r.get(0),
            )
            .unwrap();
        let prov_b: String = state
            .query_row(
                "SELECT model_provider FROM threads WHERE id=?",
                [id_b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prov_a, "my-long-proxy");
        assert_eq!(prov_b, "openai");
        drop(state);

        let history = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        let (a_start, a_end): (i64, i64) = history
            .query_row(
                "SELECT rollout_byte_offset,rollout_end_byte_offset FROM thread_turns WHERE thread_id=?",
                [id_a],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(a_start, (a_lines[0].len() + 1) as i64);
        assert_eq!(a_end, a_new_dec.len() as i64);
        let a_proj: i64 = history
            .query_row(
                "SELECT next_rollout_byte_offset FROM thread_history_projection_state WHERE thread_id=?",
                [id_a],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(a_proj, a_new_dec.len() as i64);
        let (b_start, b_end): (i64, i64) = history
            .query_row(
                "SELECT rollout_byte_offset,rollout_end_byte_offset FROM thread_turns WHERE thread_id=?",
                [id_b],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(b_start, (b_lines[0].len() + 1) as i64);
        assert_eq!(b_end, b_new_dec.len() as i64);
        drop(history);

        // Simulate an interrupted v6 journal mid-commit for switching A back to openai and verify recovery!
        let settings2 = Settings::load(&home).unwrap();
        let cat2 = app::catalog(&settings2).unwrap();
        let p2 = plan(&settings2, &cat2, &HashSet::from([id_a.into()]), "openai").unwrap();
        let mut j_files: Vec<_> = p2
            .files
            .iter()
            .filter(|f| !f.patches.is_empty())
            .cloned()
            .collect();
        for f in &mut j_files {
            f.temp = format!("{}.provider-new", f.path);
            f.original = format!("{}.provider-original", f.path);
            engine::copy_compressed(&f.path, &f.temp, &f.patches, f.logical_size(), 0).unwrap();
            let s = app::stamp(Path::new(&f.temp)).unwrap();
            f.prepared_mtime = Some(s.mtime);
            f.prepared_size = Some(s.size);
        }
        // Simulate crash AFTER swapping A on disk (original exists, new is at path) and BEFORE DB commit.
        app::replace(Path::new(&j_files[0].path), Path::new(&j_files[0].original)).unwrap();
        app::replace(Path::new(&j_files[0].temp), Path::new(&j_files[0].path)).unwrap();
        let j = Journal {
            version: 6,
            database_dir: app::path_string(&settings2.database),
            provider: "openai".into(),
            rows: p2.rows,
            files: j_files,
            indices: p2.indices,
            config_old: settings2.raw.clone(),
            config_new: p2.config_new,
            committed: false,
            restored: false,
        };
        journal_write(&settings2.home, &j).unwrap();
        assert!(recover_inner(&settings2, false).unwrap());
        assert!(!recover_inner(&settings2, false).unwrap());
        assert_eq!(fs::read(&a_zst_path).unwrap(), a_new_zst);

        // Finally migrate A back to openai and verify original logical content matches.
        migrate_inner(
            &settings2,
            &HashSet::from([id_a.into()]),
            false,
            "openai",
            None,
            &|_| {},
            false,
        )
        .unwrap();
        assert_eq!(read_zst(&a_zst_path), a_raw.as_bytes());
        assert_eq!(read_zst(&b_zst_path), b_raw.as_bytes());
        assert_ne!(a_orig_bytes.len(), 0);
        assert_ne!(b_orig_bytes.len(), 0);

        fs::remove_dir_all(&home).unwrap();
    }
}
