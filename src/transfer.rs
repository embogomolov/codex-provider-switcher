use crate::{
    engine::{Patch, Result},
    platform,
};
use rayon::prelude::*;
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

pub const BATCH: u64 = 512 * 1024 * 1024;
pub const RETAINED: u64 = 64 * 1024 * 1024;
pub const TAIL: u64 = 2 * 1024 * 1024;
pub const SUFFIX: &str = ".provider-progress";
const PIECE: usize = 2 * 1024 * 1024;

pub fn budgets(sizes: &[u64]) -> Vec<u64> {
    let mut share = BATCH / sizes.len().max(1) as u64;
    loop {
        let large = sizes.iter().filter(|&&size| size > share).count();
        if large == 0 {
            break;
        }
        let used: u64 = sizes.iter().map(|&size| size.min(share)).sum();
        let extra = (BATCH - used) / large as u64;
        if extra == 0 {
            break;
        }
        share += extra;
    }
    sizes.iter().map(|&size| size.min(share)).collect()
}

enum Bytes<'a> {
    Source(u64),
    Literal { bytes: &'a [u8], input_cut: u64 },
}
struct Span<'a> {
    start: u64,
    end: u64,
    bytes: Bytes<'a>,
}
pub struct Transform<'a> {
    input_size: u64,
    output_size: u64,
    spans: Vec<Span<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub input: u64,
    pub output: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub cursor: Cursor,
    pub rollback: bool,
    pub stop: u64,
    pub was_sparse: bool,
}

pub struct Ledger {
    file: File,
    sequence: u64,
    progress: Progress,
}
const SLOT: u64 = 4096;
const FRAME: usize = 60;
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320u32.wrapping_mul(crc & 1));
        }
    }
    !crc
}
impl Ledger {
    pub fn create(path: &Path, progress: Progress) -> Result<Self> {
        let file = crate::platform::private_file(
            OpenOptions::new().create_new(true).read(true).write(true),
            path,
        )?;
        file.set_len(SLOT * 2)?;
        let mut ledger = Self {
            file,
            sequence: 0,
            progress,
        };
        ledger.write(progress)?;
        crate::platform::sync_parent(path)?;
        Ok(ledger)
    }
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut frames = vec![];
        for index in 0..2 {
            let mut frame = [0u8; FRAME];
            if platform::read_exact_at(&file, &mut frame, index * SLOT).is_err() {
                continue;
            }
            if &frame[..8] != b"CPSTRF02"
                || crc32(&frame[..FRAME - 4]) != u32::from_le_bytes(frame[FRAME - 4..].try_into()?)
            {
                continue;
            }
            let word =
                |offset: usize| u64::from_le_bytes(frame[offset..offset + 8].try_into().unwrap());
            let flags = word(40);
            if flags & !3 != 0 || word(48) != 0 {
                continue;
            }
            frames.push((
                word(8),
                Progress {
                    cursor: Cursor {
                        input: word(16),
                        output: word(24),
                    },
                    stop: word(32),
                    rollback: flags & 1 != 0,
                    was_sparse: flags & 2 != 0,
                },
            ));
        }
        let (sequence, progress) = frames
            .into_iter()
            .max_by_key(|(sequence, _)| *sequence)
            .ok_or("No valid transfer checkpoint")?;
        Ok(Self {
            file,
            sequence,
            progress,
        })
    }
    pub fn progress(&self) -> Progress {
        self.progress
    }
    pub fn write(&mut self, progress: Progress) -> Result<()> {
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or("Transfer sequence overflow")?;
        let mut frame = [0u8; FRAME];
        frame[..8].copy_from_slice(b"CPSTRF02");
        for (offset, value) in [
            (8, sequence),
            (16, progress.cursor.input),
            (24, progress.cursor.output),
            (32, progress.stop),
            (
                40,
                u64::from(progress.rollback) | (u64::from(progress.was_sparse) << 1),
            ),
        ] {
            frame[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        let checksum = crc32(&frame[..FRAME - 4]);
        frame[FRAME - 4..].copy_from_slice(&checksum.to_le_bytes());
        platform::write_all_at(&self.file, &frame, (sequence % 2) * SLOT)?;
        self.file.sync_all()?;
        self.sequence = sequence;
        self.progress = progress;
        Ok(())
    }
}

pub fn prepare(file: &crate::migrate::PlanFile, batch: u64) -> Result<()> {
    let path = Path::new(&file.path);
    let source = OpenOptions::new().read(true).write(true).open(path)?;
    let stamp = platform::stamp_file(&source)?;
    if !file.stamp.same(&stamp) || stamp.links > 1 {
        return Err("History changed before transfer".into());
    }
    validate_patches(&source, &file.patches)?;
    let transform = Transform::new(file.stamp.size, &file.patches)?;
    let destination = platform::staging_file(Path::new(&file.temp), true)?;
    let unit = platform::allocation_unit(&source)?;
    platform::sparse(&destination, true)?;
    destination.set_len(unit)?;
    platform::discard(&destination, 0, unit)?;
    destination.set_len(0)?;
    platform::sparse(&destination, false)?;
    platform::finish_staging(&source, &destination)?;
    let progress = Progress {
        cursor: transform.start(),
        rollback: false,
        stop: 0,
        was_sparse: platform::is_sparse(&source)?,
    };
    let mut ledger = Ledger::create(Path::new(&format!("{}{SUFFIX}", file.path)), progress)?;
    if progress.was_sparse {
        platform::sparse(&destination, true)?;
    }
    transform.run_batches(
        &source,
        &destination,
        progress.cursor,
        transform.output_size,
        batch,
        |cursor| ledger.write(Progress { cursor, ..progress }),
    )?;
    source.sync_all()?;
    platform::finish_staging(&source, &destination)
}

pub fn validate_patches(source: &File, patches: &[Patch]) -> Result<()> {
    for patch in patches {
        let mut bytes = vec![0; patch.old.len()];
        platform::read_exact_at(source, &mut bytes, patch.start)?;
        if bytes != patch.old {
            return Err("History field changed before transfer".into());
        }
    }
    Ok(())
}

pub fn restore(file: &crate::migrate::PlanFile) -> Result<()> {
    let checkpoint = format!("{}{SUFFIX}", file.path);
    let saved = Path::new(&file.original);
    let original = if saved.exists() {
        saved
    } else {
        Path::new(&file.path)
    };
    let new = if saved.exists() && !Path::new(&file.temp).exists() {
        Path::new(&file.path)
    } else {
        Path::new(&file.temp)
    };
    let mut ledger = match Ledger::open(Path::new(&checkpoint)) {
        Ok(ledger) => ledger,
        Err(error) => {
            if saved.exists() || !file.stamp.same(&crate::app::stamp(original)?) {
                return Err(error);
            }
            // No source bytes are discarded before the first durable checkpoint.
            crate::app::remove(new)?;
            return Ok(());
        }
    };
    let mut progress = ledger.progress();
    if !progress.rollback {
        if progress.cursor.input > file.stamp.size {
            return Err("Invalid transfer source cursor".into());
        }
        let forward = Transform::new(file.stamp.size, &file.patches)?;
        if progress.cursor.output > forward.output_size
            || progress.cursor.input != forward.source_cut(progress.cursor.output)
        {
            return Err("Invalid forward transfer cursor".into());
        }
        if new.exists() {
            let source = OpenOptions::new().read(true).write(true).open(new)?;
            // Release the uncheckpointed tail before allocating a rollback batch.
            source.set_len(progress.cursor.output)?;
            source.sync_all()?;
        }
        let reversed = inverse(&file.patches)?;
        let undo = Transform::new(file.map(file.stamp.size)?, &reversed)?;
        progress = Progress {
            cursor: undo.start(),
            rollback: true,
            stop: progress.cursor.input,
            ..progress
        };
        ledger.write(progress)?;
    }
    let destination = OpenOptions::new().read(true).write(true).open(original)?;
    destination.set_len(file.stamp.size)?;
    if progress.cursor.output < progress.stop {
        let source = OpenOptions::new().read(true).write(true).open(new)?;
        let reversed = inverse(&file.patches)?;
        let undo = Transform::new(file.map(file.stamp.size)?, &reversed)?;
        let available =
            platform::available_space(original.parent().ok_or("Missing history directory")?)?;
        let batch = BATCH.min(available / 2).max(64 * 1024);
        undo.run_batches(
            &source,
            &destination,
            progress.cursor,
            progress.stop,
            batch,
            |cursor| ledger.write(Progress { cursor, ..progress }),
        )?;
    }
    if platform::is_sparse(&destination)? != progress.was_sparse {
        platform::sparse(&destination, progress.was_sparse)?;
    }
    destination.sync_all()?;
    drop(destination);
    drop(ledger);
    if saved.exists() {
        crate::app::replace(saved, Path::new(&file.path))?;
    }
    crate::app::remove(Path::new(&file.temp))?;
    crate::app::restore_times(Path::new(&file.path), &file.stamp)
}

impl<'a> Transform<'a> {
    pub fn new(size: u64, patches: &'a [Patch]) -> Result<Self> {
        let mut spans = vec![];
        let (mut input, mut output) = (0u64, 0u64);
        for patch in patches {
            if patch.start < input
                || patch.end < patch.start
                || patch.end > size
                || patch.end - patch.start != patch.old.len() as u64
            {
                return Err("Invalid transfer patch".into());
            }
            let count = patch.start - input;
            if count != 0 {
                let end = output
                    .checked_add(count)
                    .ok_or("Transfer length overflow")?;
                spans.push(Span {
                    start: output,
                    end,
                    bytes: Bytes::Source(input),
                });
                output = end;
            }
            if !patch.new.is_empty() {
                let end = output
                    .checked_add(patch.new.len() as u64)
                    .ok_or("Transfer length overflow")?;
                spans.push(Span {
                    start: output,
                    end,
                    bytes: Bytes::Literal {
                        bytes: &patch.new,
                        input_cut: patch.start,
                    },
                });
                output = end;
            }
            input = patch.end;
        }
        if input < size {
            let end = output
                .checked_add(size - input)
                .ok_or("Transfer length overflow")?;
            spans.push(Span {
                start: output,
                end,
                bytes: Bytes::Source(input),
            });
            output = end;
        }
        Ok(Self {
            input_size: size,
            output_size: output,
            spans,
        })
    }
    pub fn start(&self) -> Cursor {
        Cursor {
            input: 0,
            output: 0,
        }
    }
    fn source_cut(&self, output: u64) -> u64 {
        if output == 0 {
            return 0;
        }
        if output == self.output_size {
            return self.input_size;
        }
        let span = &self.spans[self.spans.partition_point(|s| s.end <= output)];
        match span.bytes {
            Bytes::Source(input) => input + output - span.start,
            Bytes::Literal { input_cut, .. } => input_cut,
        }
    }
    fn read(&self, source: &File, mut output: u64, mut buffer: &mut [u8]) -> Result<()> {
        if output
            .checked_add(buffer.len() as u64)
            .is_none_or(|end| end > self.output_size)
        {
            return Err("Transfer read outside output".into());
        }
        let mut index = self.spans.partition_point(|span| span.end <= output);
        while !buffer.is_empty() {
            let span = &self.spans[index];
            let offset = output - span.start;
            let count = (span.end - output).min(buffer.len() as u64) as usize;
            match span.bytes {
                Bytes::Source(input) => {
                    platform::read_exact_at(source, &mut buffer[..count], input + offset)?
                }
                Bytes::Literal { bytes, .. } => buffer[..count]
                    .copy_from_slice(&bytes[offset as usize..offset as usize + count]),
            }
            output += count as u64;
            buffer = &mut buffer[count..];
            index += 1;
        }
        Ok(())
    }
    fn copy_batch(&self, source: &File, destination: &File, begin: u64, end: u64) -> Result<()> {
        let preserve_holes = platform::is_sparse(source)?;
        #[cfg(target_os = "macos")]
        let mut output = memmap2::MmapMut::map_anon((end - begin) as usize)?;
        #[cfg(windows)]
        let mut output = unsafe {
            memmap2::MmapOptions::new()
                .offset(begin)
                .len((end - begin) as usize)
                .map_mut(destination)?
        };
        let holes = output
            .par_chunks_mut(PIECE)
            .enumerate()
            .map(|(i, chunk)| -> Result<Option<(u64, u64)>> {
                let at = begin + i as u64 * PIECE as u64;
                self.read(source, at, chunk)?;
                Ok((preserve_holes && chunk.iter().all(|&b| b == 0))
                    .then_some((at, at + chunk.len() as u64)))
            })
            .collect::<Result<Vec<_>>>()?;
        #[cfg(target_os = "macos")]
        platform::write_all_at(destination, &output, begin)?;
        #[cfg(windows)]
        output.flush()?;
        drop(output);
        let mut pending = None;
        for (begin, end) in holes.into_iter().flatten() {
            match pending {
                Some((start, finish)) if finish == begin => pending = Some((start, end)),
                Some((start, finish)) => {
                    platform::discard(destination, start, finish)?;
                    pending = Some((begin, end));
                }
                None => pending = Some((begin, end)),
            }
        }
        if let Some((begin, end)) = pending {
            platform::discard(destination, begin, end)?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn run(
        &self,
        source: &File,
        destination: &File,
        cursor: Cursor,
        stop: u64,
        checkpoint: impl FnMut(Cursor) -> Result<()>,
    ) -> Result<Cursor> {
        self.run_batches(source, destination, cursor, stop, BATCH, checkpoint)
    }
    pub fn copy(&self, source: &File, destination: &File, batch: u64) -> Result<()> {
        let batch = batch.min(BATCH);
        if batch == 0 {
            return Err("Empty copy batch".into());
        }
        let mut begin = 0;
        while begin < self.output_size {
            let end = (begin + batch).min(self.output_size);
            self.copy_batch(source, destination, begin, end)?;
            begin = end;
        }
        platform::finish_staging(source, destination)
    }
    fn run_batches(
        &self,
        source: &File,
        destination: &File,
        mut cursor: Cursor,
        stop: u64,
        batch: u64,
        mut checkpoint: impl FnMut(Cursor) -> Result<()>,
    ) -> Result<Cursor> {
        let unit = platform::allocation_unit(source)?;
        if batch == 0
            || stop < cursor.output
            || stop > self.output_size
            || cursor.input != self.source_cut(cursor.output)
            || destination.metadata()?.len() > self.output_size
        {
            return Err("Invalid transfer checkpoint".into());
        }
        if cursor.output < stop {
            platform::sparse(source, true)?;
        }
        let growing = destination.metadata()?.len() < stop;
        while cursor.output < stop {
            let end = if growing && stop - cursor.output <= batch.saturating_add(TAIL) {
                stop
            } else {
                (cursor.output + batch).min(stop)
            };
            let input = self.source_cut(end);
            if source.metadata()?.len() < input && input != self.source_cut(cursor.output) {
                return Err("Transfer source prefix is incomplete".into());
            }
            if destination.metadata()?.len() < end {
                destination.set_len(end)?;
            }
            self.copy_batch(source, destination, cursor.output, end)?;
            destination.sync_all()?;
            let next = Cursor { input, output: end };
            // Only a durable destination and checkpoint permit discarding source bytes.
            checkpoint(next)?;
            if next.input == source.metadata()?.len() {
                source.set_len(0)?;
            } else if next.input > cursor.input {
                platform::discard(source, cursor.input / unit * unit, next.input)?;
            }
            source.sync_all()?;
            cursor = next;
        }
        Ok(cursor)
    }
}

pub fn inverse(patches: &[Patch]) -> Result<Vec<Patch>> {
    let (mut input, mut output) = (0u64, 0u64);
    let mut reversed = Vec::with_capacity(patches.len());
    for patch in patches {
        if patch.start < input
            || patch.end < patch.start
            || patch.end - patch.start != patch.old.len() as u64
        {
            return Err("Invalid inverse patch".into());
        }
        let start = output
            .checked_add(patch.start - input)
            .ok_or("Inverse offset overflow")?;
        let end = start
            .checked_add(patch.new.len() as u64)
            .ok_or("Inverse offset overflow")?;
        reversed.push(Patch {
            start,
            end,
            old: patch.new.clone(),
            new: patch.old.clone(),
        });
        input = patch.end;
        output = end;
    }
    Ok(reversed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "switcher-transfer-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn file(&self, name: &str, bytes: &[u8]) -> File {
            let f = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(self.0.join(name))
                .unwrap();
            platform::write_all_at(&f, bytes, 0).unwrap();
            f
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            for file in fs::read_dir(&self.0).unwrap() {
                fs::remove_file(file.unwrap().path()).unwrap();
            }
            fs::remove_dir(&self.0).unwrap();
        }
    }
    fn reference(input: &[u8], patches: &[Patch]) -> Vec<u8> {
        let mut result = vec![];
        let mut at = 0;
        for p in patches {
            result.extend_from_slice(&input[at..p.start as usize]);
            result.extend_from_slice(&p.new);
            at = p.end as usize;
        }
        result.extend_from_slice(&input[at..]);
        result
    }

    #[test]
    fn copy_budgets_fill_the_available_space_without_starving_a_dominant_file() {
        for sizes in [
            vec![],
            vec![0; 16],
            vec![u64::MAX; 16],
            vec![1; 16],
            std::iter::once(u64::MAX)
                .chain(std::iter::repeat_n(1024 * 1024, 15))
                .collect(),
        ] {
            let result = budgets(&sizes);
            assert_eq!(result.len(), sizes.len());
            assert!(result.iter().sum::<u64>() <= BATCH);
            assert!(result.iter().zip(&sizes).all(|(&n, &size)| n <= size));
            if sizes.first() == Some(&u64::MAX) && sizes.get(1) == Some(&(1024 * 1024)) {
                assert_eq!(result[0], BATCH - 15 * 1024 * 1024);
            }
        }
    }

    #[test]
    fn file_recovery_repeats_after_forward_rollback_and_commit_interruptions() {
        let data = (0..131_071).map(|i| (i * 19) as u8).collect::<Vec<_>>();
        for phase in 0..8 {
            let fixture = Fixture::new();
            let source = fixture.file("history", &data);
            drop(source);
            let path = fixture.0.join("history");
            let stamp = crate::app::stamp(&path).unwrap();
            let mut plan:crate::migrate::PlanFile=serde_json::from_value(serde_json::json!({
                "path":path.to_str().unwrap(),"physical":"test","size":stamp.size,
                "mtime":stamp.mtime,"atime":stamp.atime,"links":stamp.links,
                "patches":[Patch {start:3,end:8,old:data[3..8].to_vec(),new:b"long provider name".to_vec()}],
                "bounded":true,"temp":format!("{}.provider-new",path.display()),
                "original":format!("{}.provider-original",path.display())
            })).unwrap();
            plan.map_init().unwrap();
            if phase == 0 {
            } else if phase <= 3 {
                let source = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                let destination = fixture.file("history.provider-new", &[]);
                platform::sparse(&destination, true).unwrap();
                let transform = Transform::new(data.len() as u64, &plan.patches).unwrap();
                destination.set_len(transform.output_size).unwrap();
                let initial = Progress {
                    cursor: transform.start(),
                    rollback: false,
                    stop: 0,
                    was_sparse: false,
                };
                let mut ledger =
                    Ledger::create(&fixture.0.join("history.provider-progress"), initial).unwrap();
                let mut step = 0;
                let _ = transform.run_batches(
                    &source,
                    &destination,
                    initial.cursor,
                    transform.output_size,
                    32 * 1024,
                    |cursor| {
                        step += 1;
                        if step == 3 {
                            return Err("interrupted before checkpoint".into());
                        }
                        ledger.write(Progress { cursor, ..initial })
                    },
                );
                if phase >= 2 {
                    let old = ledger.progress();
                    let patches = inverse(&plan.patches).unwrap();
                    let undo = Transform::new(transform.output_size, &patches).unwrap();
                    let rollback = Progress {
                        cursor: undo.start(),
                        stop: old.cursor.input,
                        rollback: true,
                        ..old
                    };
                    ledger.write(rollback).unwrap();
                    platform::sparse(&source, true).unwrap();
                    source.set_len(data.len() as u64).unwrap();
                    let mut step = 0;
                    let _ = undo.run_batches(
                        &destination,
                        &source,
                        rollback.cursor,
                        rollback.stop,
                        19 * 1024,
                        |cursor| {
                            step += 1;
                            ledger.write(Progress { cursor, ..rollback })?;
                            if phase == 3 && step == 1 {
                                return Err("interrupted after rollback checkpoint".into());
                            }
                            Ok(())
                        },
                    );
                }
            } else {
                prepare(&plan, BATCH).unwrap();
                if phase >= 5 {
                    crate::app::replace(&path, Path::new(&plan.original)).unwrap();
                }
                if phase >= 6 {
                    crate::app::replace(Path::new(&plan.temp), &path).unwrap();
                }
                if phase == 7 {
                    restore(&plan).unwrap();
                }
            }
            restore(&plan).unwrap();
            restore(&plan).unwrap();
            assert_eq!(fs::read(&path).unwrap(), data, "phase={phase}");
            assert!(stamp.same(&crate::app::stamp(&path).unwrap()));
        }
    }

    #[test]
    fn checkpoint_slots_reject_torn_writes_and_keep_the_last_complete_record() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let fixture = Fixture::new();
        let path = fixture.0.join("checkpoint");
        let first = Progress {
            cursor: Cursor {
                input: 1024,
                output: 1031,
            },
            rollback: false,
            stop: 0,
            was_sparse: false,
        };
        let mut ledger = Ledger::create(&path, first).unwrap();
        assert_eq!(Ledger::open(&path).unwrap().progress(), first);
        let second = Progress {
            cursor: Cursor {
                input: 256,
                output: 263,
            },
            ..first
        };
        ledger.write(second).unwrap();
        assert_eq!(Ledger::open(&path).unwrap().progress(), second);
        let mut bytes = [0u8; FRAME];
        platform::read_exact_at(&ledger.file, &mut bytes, 0).unwrap();
        bytes[8] ^= 0xff;
        platform::write_all_at(&ledger.file, &bytes, 0).unwrap();
        ledger.file.sync_all().unwrap();
        let reopened = Ledger::open(&path).unwrap();
        assert_eq!(reopened.progress(), first);
        assert_eq!(ledger.file.metadata().unwrap().len(), SLOT * 2);
        platform::write_all_at(&ledger.file, &[0u8; FRAME], SLOT).unwrap();
        ledger.file.sync_all().unwrap();
        assert!(Ledger::open(&path).is_err());
    }
    #[test]
    fn transfers_and_inverse_match_reference_across_all_small_boundaries() {
        let data = (0..128).map(|i| (i * 31) as u8).collect::<Vec<_>>();
        let fixture = Fixture::new();
        let source = fixture.file("read", &data);
        for new in [vec![], vec![1], vec![2; 17]] {
            let patches = vec![
                Patch {
                    start: 0,
                    end: 0,
                    old: vec![],
                    new: new.clone(),
                },
                Patch {
                    start: 3,
                    end: 11,
                    old: data[3..11].to_vec(),
                    new: new.clone(),
                },
                Patch {
                    start: 35,
                    end: 35,
                    old: vec![],
                    new: new.clone(),
                },
                Patch {
                    start: 97,
                    end: 128,
                    old: data[97..].to_vec(),
                    new: new.clone(),
                },
            ];
            let expected = reference(&data, &patches);
            let plan = Transform::new(data.len() as u64, &patches).unwrap();
            for start in 0..=expected.len() {
                for length in 0..=17.min(expected.len() - start) {
                    let mut bytes = vec![0; length];
                    plan.read(&source, start as u64, &mut bytes).unwrap();
                    assert_eq!(bytes, &expected[start..start + length]);
                }
            }
            let reversed = inverse(&patches).unwrap();
            assert_eq!(reference(&expected, &reversed), data);
        }
    }
    #[test]
    fn interrupted_transfer_can_resume_or_restore_without_full_backup() {
        let data = (0..257).map(|i| (i * 17) as u8).collect::<Vec<_>>();
        let patches = vec![
            Patch {
                start: 2,
                end: 10,
                old: data[2..10].to_vec(),
                new: b"longer provider value".to_vec(),
            },
            Patch {
                start: 113,
                end: 128,
                old: data[113..128].to_vec(),
                new: vec![],
            },
            Patch {
                start: 257,
                end: 257,
                old: vec![],
                new: b"tail".to_vec(),
            },
        ];
        let expected = reference(&data, &patches);
        let plan = Transform::new(data.len() as u64, &patches).unwrap();
        for interrupt in [0, 1, 4, 8] {
            for persist in [false, true] {
                for rollback in [false, true] {
                    let fixture = Fixture::new();
                    let source = fixture.file("source", &data);
                    let destination = fixture.file("destination", &[]);
                    platform::sparse(&destination, true).unwrap();
                    destination.set_len(expected.len() as u64).unwrap();
                    let mut saved = plan.start();
                    let mut steps = 0;
                    let result = plan.run_batches(
                        &source,
                        &destination,
                        saved,
                        plan.output_size,
                        32,
                        |next| {
                            if steps == interrupt {
                                if persist {
                                    saved = next;
                                }
                                return Err("interrupted".into());
                            }
                            saved = next;
                            steps += 1;
                            Ok(())
                        },
                    );
                    assert!(result.is_err());
                    if rollback {
                        let missing_from = saved.input;
                        platform::sparse(&source, true).unwrap();
                        source.set_len(data.len() as u64).unwrap();
                        let reverse = inverse(&patches).unwrap();
                        let restore = Transform::new(expected.len() as u64, &reverse).unwrap();
                        restore
                            .run_batches(
                                &destination,
                                &source,
                                restore.start(),
                                missing_from,
                                31,
                                |_| Ok(()),
                            )
                            .unwrap();
                        let mut actual = vec![0; data.len()];
                        platform::read_exact_at(&source, &mut actual, 0).unwrap();
                        assert_eq!(actual, data, "interrupt={interrupt} persist={persist}");
                    } else {
                        plan.run(&source, &destination, saved, plan.output_size, |_| Ok(()))
                            .unwrap();
                        let mut actual = vec![0; expected.len()];
                        platform::read_exact_at(&destination, &mut actual, 0).unwrap();
                        assert_eq!(actual, expected, "interrupt={interrupt} persist={persist}");
                        assert_eq!(source.metadata().unwrap().len(), 0);
                    }
                }
            }
        }
    }
}
