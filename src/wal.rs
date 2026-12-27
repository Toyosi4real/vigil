//! The log on disk. Every batch of spans is appended to a segment file before it is acknowledged,
//! each record carrying its length and a checksum, so a crash mid-write costs at most the record being written.
//!
//! Record layout: `[length: u32 LE][crc32 of payload: u32 LE][payload: JSON array of spans]`.

use crate::model::Span;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// A segment is closed and a new one started once it passes this size.
pub const SEGMENT_BYTES: u64 = 32 * 1024 * 1024;
/// A single record larger than this is treated as corruption, not as data.
const RECORD_LIMIT: u32 = 64 * 1024 * 1024;

pub struct Wal {
    dir: PathBuf,
    file: File,
    number: u64,
    size: u64,
    dirty: bool,
    segment_bytes: u64,
}

/// What reading the log back found.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replay {
    pub segments: usize,
    pub records: usize,
    pub spans: usize,
    /// Bytes cut from the end of the newest segment because a record was only partly written.
    pub torn_bytes: u64,
    /// Segments, other than the newest, that had a damaged record; everything before the damage is kept.
    pub damaged_segments: usize,
}

fn name(number: u64) -> String {
    format!("{number:08}.seg")
}

fn segments(dir: &Path) -> io::Result<Vec<u64>> {
    let mut numbers: Vec<u64> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().to_str().and_then(|n| n.strip_suffix(".seg")).and_then(|n| n.parse().ok()))
        .collect();
    numbers.sort_unstable();
    Ok(numbers)
}

/// Reads one segment. Returns the offset just past the last good record and whether the file ended cleanly there.
fn read_segment(path: &Path, mut each: impl FnMut(Vec<Span>)) -> io::Result<(u64, bool, usize)> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;
    let (mut at, mut records) = (0usize, 0usize);
    loop {
        if at == bytes.len() {
            return Ok((at as u64, true, records));
        }
        if bytes.len() - at < 8 {
            return Ok((at as u64, false, records));
        }
        let length = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let crc = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap());
        let end = at + 8 + length as usize;
        if length > RECORD_LIMIT || end > bytes.len() {
            return Ok((at as u64, false, records));
        }
        let payload = &bytes[at + 8..end];
        if crc32fast::hash(payload) != crc {
            return Ok((at as u64, false, records));
        }
        match serde_json::from_slice::<Vec<Span>>(payload) {
            Ok(spans) => each(spans),
            Err(_) => return Ok((at as u64, false, records)),
        }
        records += 1;
        at = end;
    }
}

impl Wal {
    /// Opens the log in `dir`, handing every stored batch to `each` in the order it was written.
    pub fn open(dir: &Path, mut each: impl FnMut(Vec<Span>)) -> io::Result<(Self, Replay)> {
        Self::open_sized(dir, SEGMENT_BYTES, &mut each)
    }

    pub fn open_sized(dir: &Path, segment_bytes: u64, each: &mut dyn FnMut(Vec<Span>)) -> io::Result<(Self, Replay)> {
        fs::create_dir_all(dir)?;
        let numbers = segments(dir)?;
        let mut replay = Replay { segments: numbers.len(), ..Replay::default() };
        let mut tail = 0u64;
        for (position, number) in numbers.iter().enumerate() {
            let path = dir.join(name(*number));
            let mut spans = 0usize;
            let (good, clean, records) = read_segment(&path, |batch| {
                spans += batch.len();
                each(batch)
            })?;
            replay.records += records;
            replay.spans += spans;
            let newest = position == numbers.len() - 1;
            if newest {
                tail = good;
                if !clean {
                    // A half-written record at the very end: cut it off so the next append starts on a clean boundary.
                    let length = fs::metadata(&path)?.len();
                    replay.torn_bytes = length - good;
                    OpenOptions::new().write(true).open(&path)?.set_len(good)?;
                }
            } else if !clean {
                replay.damaged_segments += 1;
            }
        }
        let number = numbers.last().copied().unwrap_or(1);
        let file = OpenOptions::new().create(true).append(true).open(dir.join(name(number)))?;
        Ok((Self { dir: dir.to_path_buf(), file, number, size: tail, dirty: false, segment_bytes }, replay))
    }

    /// Appends one batch. The bytes are handed to the operating system before this returns; `sync` makes them durable.
    pub fn append(&mut self, spans: &[Span]) -> io::Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        let payload = serde_json::to_vec(spans).map_err(io::Error::other)?;
        if self.size > 0 && self.size + payload.len() as u64 + 8 > self.segment_bytes {
            self.sync()?;
            self.number += 1;
            self.file = OpenOptions::new().create(true).append(true).open(self.dir.join(name(self.number)))?;
            self.size = 0;
        }
        let mut record = Vec::with_capacity(payload.len() + 8);
        record.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        record.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
        record.extend_from_slice(&payload);
        self.file.write_all(&record)?;
        self.size += record.len() as u64;
        self.dirty = true;
        Ok(())
    }

    /// Forces what has been appended onto the disk. Cheap to call when nothing is waiting.
    pub fn sync(&mut self) -> io::Result<()> {
        if self.dirty {
            self.file.sync_data()?;
            self.dirty = false;
        }
        Ok(())
    }

    /// Deletes the oldest closed segments until the log fits in `limit` bytes. Returns how many were removed.
    pub fn prune(&mut self, limit: u64) -> io::Result<usize> {
        let numbers = segments(&self.dir)?;
        let mut sizes = Vec::new();
        for number in &numbers {
            sizes.push(fs::metadata(self.dir.join(name(*number)))?.len());
        }
        let mut total: u64 = sizes.iter().sum();
        let mut removed = 0;
        for (number, size) in numbers.iter().zip(&sizes) {
            if total <= limit || *number == self.number {
                break;
            }
            fs::remove_file(self.dir.join(name(*number)))?;
            total -= size;
            removed += 1;
        }
        Ok(removed)
    }

    /// Segment count and total bytes on disk.
    pub fn usage(&self) -> (usize, u64) {
        let numbers = segments(&self.dir).unwrap_or_default();
        let bytes = numbers.iter().filter_map(|n| fs::metadata(self.dir.join(name(*n))).ok()).map(|m| m.len()).sum();
        (numbers.len(), bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;

    fn span(trace: &str, id: &str) -> Span {
        Span {
            trace_id: trace.into(), span_id: id.into(), parent_id: None, name: "step".into(), kind: Kind::Other, service: "svc".into(),
            start_ns: 1, end_ns: 2, error: None, model: None, input_tokens: 0, output_tokens: 0, cached_tokens: 0, tool: None, tool_args: None,
            finish: None, input: None, output: Some("x".repeat(200)), attrs: Default::default(), cost: None,
        }
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vigil-wal-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn reopen(dir: &Path) -> (Vec<Span>, Replay) {
        let mut all = Vec::new();
        let (_, replay) = Wal::open(dir, |batch| all.extend(batch)).unwrap();
        (all, replay)
    }

    #[test]
    fn what_was_appended_comes_back_in_order() {
        let dir = scratch("order");
        {
            let (mut wal, _) = Wal::open(&dir, |_| {}).unwrap();
            wal.append(&[span("a", "1"), span("a", "2")]).unwrap();
            wal.append(&[span("b", "3")]).unwrap();
            wal.sync().unwrap();
        }
        let (all, replay) = reopen(&dir);
        assert_eq!(all.iter().map(|s| s.span_id.as_str()).collect::<Vec<_>>(), ["1", "2", "3"]);
        assert_eq!((replay.records, replay.spans, replay.torn_bytes), (2, 3, 0));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_half_written_record_is_cut_off_and_the_log_stays_usable() {
        let dir = scratch("torn");
        {
            let (mut wal, _) = Wal::open(&dir, |_| {}).unwrap();
            wal.append(&[span("a", "1")]).unwrap();
            wal.append(&[span("a", "2")]).unwrap();
        }
        // Simulate a crash partway through the second record.
        let path = dir.join(name(1));
        let length = fs::metadata(&path).unwrap().len();
        OpenOptions::new().write(true).open(&path).unwrap().set_len(length - 40).unwrap();
        let (all, replay) = reopen(&dir);
        assert_eq!(all.len(), 1);
        assert!(replay.torn_bytes > 0);
        // Appending after recovery must produce a log that reads back whole.
        {
            let (mut wal, _) = Wal::open(&dir, |_| {}).unwrap();
            wal.append(&[span("a", "3")]).unwrap();
        }
        let (all, replay) = reopen(&dir);
        assert_eq!(all.iter().map(|s| s.span_id.as_str()).collect::<Vec<_>>(), ["1", "3"]);
        assert_eq!(replay.torn_bytes, 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_flipped_bit_is_caught_by_the_checksum() {
        let dir = scratch("flip");
        {
            let (mut wal, _) = Wal::open(&dir, |_| {}).unwrap();
            wal.append(&[span("a", "1")]).unwrap();
            wal.append(&[span("a", "2")]).unwrap();
        }
        let path = dir.join(name(1));
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 20;
        bytes[last] ^= 0x01;
        fs::write(&path, bytes).unwrap();
        let (all, replay) = reopen(&dir);
        assert_eq!(all.len(), 1, "the damaged record must not be returned");
        assert!(replay.torn_bytes > 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn damage_in_an_older_segment_costs_only_the_rest_of_that_segment() {
        let dir = scratch("older");
        {
            // About 350 bytes a record and 1,000 a segment: two records to a segment.
            let (mut wal, _) = Wal::open_sized(&dir, 1_000, &mut |_| {}).unwrap();
            for i in 0..6 {
                wal.append(&[span("a", &i.to_string())]).unwrap();
            }
            assert_eq!(wal.usage().0, 3);
        }
        // Flip a bit in the second record of the first segment.
        let path = dir.join(name(1));
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 20;
        bytes[last] ^= 0x01;
        fs::write(&path, &bytes).unwrap();
        let (all, replay) = reopen(&dir);
        assert_eq!(all.iter().map(|s| s.span_id.as_str()).collect::<Vec<_>>(), ["0", "2", "3", "4", "5"]);
        assert_eq!((replay.damaged_segments, replay.torn_bytes), (1, 0));
        assert_eq!(fs::read(&path).unwrap(), bytes, "a closed segment is left as it was found, not cut");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn segments_roll_over_and_old_ones_can_be_pruned() {
        let dir = scratch("roll");
        {
            let (mut wal, _) = Wal::open_sized(&dir, 1_000, &mut |_| {}).unwrap();
            for i in 0..20 {
                wal.append(&[span("a", &i.to_string())]).unwrap();
            }
            assert!(wal.usage().0 > 3, "small segments should have rolled over");
            let before = wal.usage().1;
            let removed = wal.prune(before / 2).unwrap();
            assert!(removed > 0);
            assert!(wal.usage().1 <= before / 2 + 1_000);
        }
        let (all, _) = reopen(&dir);
        assert!(!all.is_empty() && all.len() < 20);
        assert_eq!(all.last().unwrap().span_id, "19", "the newest data survives pruning");
        fs::remove_dir_all(dir).unwrap();
    }
}
