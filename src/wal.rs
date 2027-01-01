//! The log on disk. Every batch of spans is appended to a segment file before it is acknowledged,
//! each record carrying its length and a checksum, so a crash mid-write costs at most the record being written.
//!
//! Record layout: `[length: u32 LE][crc32 of payload: u32 LE][payload: JSON array of spans]`.
//! That layout is format 1; `FORMAT` goes up if it ever changes.

use crate::model::Span;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The version of the record layout above.
pub const FORMAT: u32 = 1;
/// A segment is closed and a new one started once it passes this size.
pub const SEGMENT_BYTES: u64 = 32 * 1024 * 1024;
/// A single record larger than this is treated as corruption, not as data.
const RECORD_LIMIT: u32 = 64 * 1024 * 1024;
/// A record is closed once it holds this much. One more span, itself no larger than a request, stays far below the limit.
const RECORD_FULL: usize = 4 * 1024 * 1024;

/// The segment being written, behind the three operations the log needs of it, so that a test can stand in a disk
/// that fails partway.
trait Segment: Write + Send {
    fn sync(&mut self) -> io::Result<()>;
    /// Cuts the segment back to its first `length` bytes.
    fn cut(&mut self, length: u64) -> io::Result<()>;
}

impl Segment for File {
    fn sync(&mut self) -> io::Result<()> {
        self.sync_data()
    }
    fn cut(&mut self, length: u64) -> io::Result<()> {
        self.set_len(length)
    }
}

pub struct Wal {
    dir: PathBuf,
    file: Box<dyn Segment>,
    number: u64,
    size: u64,
    dirty: bool,
    /// The segment ends in part of a record that could not be cut off. Nothing more may be written to it: reading it
    /// back stops at the damage, and whatever came after would be lost.
    torn: bool,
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
    /// Segments with a damaged record inside them. Every record that can still be found is kept.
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

/// Makes the names in a folder durable: on most Unix file systems a file that was just created or renamed can be gone
/// after a power cut, however well its contents were synced, until its folder is synced too. A file system that cannot
/// do that is no reason to fail.
pub fn sync_folder(dir: &Path) {
    #[cfg(unix)]
    let _ = File::open(dir).and_then(|dir| dir.sync_all());
    #[cfg(not(unix))]
    let _ = dir;
}

/// Adds `payload` to `out` as one record: its length, its checksum, and itself.
fn frame(payload: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    out.extend_from_slice(payload);
}

/// One record's place in a segment: where its payload begins and ends, if that much of it is there.
fn record(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let length = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?);
    let end = at + 8 + length as usize;
    (length <= RECORD_LIMIT && end <= bytes.len()).then_some((at + 8, end))
}

/// Whether a whole record with the right checksum starts at `at`.
fn sound(bytes: &[u8], at: usize) -> bool {
    record(bytes, at).is_some_and(|(from, to)| crc32fast::hash(&bytes[from..to]).to_le_bytes() == bytes[at + 4..at + 8])
}

/// What reading one segment found.
struct Found {
    /// The offset just past the last good record.
    good: u64,
    /// The file goes on after that, with something that cannot be read.
    torn: bool,
    records: usize,
    /// Damaged records that were stepped over, because good ones follow.
    stepped_over: usize,
}

fn read_segment(path: &Path, mut each: impl FnMut(Vec<Span>)) -> io::Result<Found> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;
    let mut out = Found { good: 0, torn: false, records: 0, stepped_over: 0 };
    let (mut at, mut passed) = (0, 0);
    while at < bytes.len() {
        let Some((from, to)) = record(&bytes, at) else { break };
        let spans = if sound(&bytes, at) { serde_json::from_slice::<Vec<Span>>(&bytes[from..to]).ok() } else { None };
        match spans {
            Some(spans) => {
                each(spans);
                out.records += 1;
                out.stepped_over += std::mem::take(&mut passed);
                out.good = to as u64;
            }
            // A bad byte inside a record leaves its length right, and the next one in its place.
            None if sound(&bytes, to) => passed += 1,
            None => break,
        }
        at = to;
    }
    out.torn = out.good < bytes.len() as u64;
    Ok(out)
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
        // Nearly all the time goes into decoding, so a few segments are decoded at once and handed on in their order.
        let hands = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8);
        let mut decoded = numbers.chunks(hands).flat_map(|group| std::thread::scope(|scope| {
            let tasks: Vec<_> = group.iter().map(|number| scope.spawn(move || {
                let mut batches = Vec::new();
                read_segment(&dir.join(name(*number)), |batch| batches.push(batch)).map(|read| (read, batches))
            })).collect();
            tasks.into_iter().map(|task| task.join().unwrap_or_else(|_| Err(io::Error::other("a segment could not be decoded")))).collect::<Vec<_>>()
        }));
        for (position, number) in numbers.iter().enumerate() {
            let path = dir.join(name(*number));
            let (read, batches) = decoded.next().unwrap_or_else(|| Err(io::Error::other("a segment was not read")))?;
            let spans: usize = batches.iter().map(Vec::len).sum();
            batches.into_iter().for_each(&mut *each);
            replay.records += read.records;
            replay.spans += spans;
            let newest = position == numbers.len() - 1;
            if read.stepped_over > 0 || (!newest && read.torn) {
                replay.damaged_segments += 1;
            }
            if newest {
                tail = read.good;
                if read.torn {
                    // A half-written record at the very end: cut it off so the next append starts on a clean boundary.
                    let length = fs::metadata(&path)?.len();
                    replay.torn_bytes = length - read.good;
                    OpenOptions::new().write(true).open(&path)?.set_len(read.good)?;
                }
            }
        }
        let number = numbers.last().copied().unwrap_or(1);
        let file = OpenOptions::new().create(true).append(true).open(dir.join(name(number)))?;
        sync_folder(dir);
        Ok((Self { dir: dir.to_path_buf(), file: Box::new(file), number, size: tail, dirty: false, torn: false, segment_bytes }, replay))
    }

    /// Appends one batch. The bytes are handed to the operating system before this returns; `sync` makes them durable.
    pub fn append(&mut self, spans: &[Span]) -> io::Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        // One record nearly always. A batch that would come near the record limit is spread over several, written in
        // one go so that it is still kept whole or not at all.
        let mut records = Vec::new();
        let mut payload = vec![b'['];
        for span in spans {
            if payload.len() > 1 {
                payload.push(b',');
            }
            serde_json::to_writer(&mut payload, span).map_err(io::Error::other)?;
            if payload.len() >= RECORD_FULL {
                payload.push(b']');
                frame(&payload, &mut records);
                payload.truncate(1);
            }
        }
        if payload.len() > 1 {
            payload.push(b']');
            frame(&payload, &mut records);
        }
        self.write(&records)
    }

    /// Writes framed records, starting a new segment first when this one is full or damaged. A write that fails, as on
    /// a full disk, leaves the log as it was: what did reach the segment is cut off again.
    fn write(&mut self, records: &[u8]) -> io::Result<()> {
        if self.torn || (self.size > 0 && self.size + records.len() as u64 > self.segment_bytes) {
            self.roll()?;
        }
        if let Err(error) = self.file.write_all(records) {
            self.torn = self.file.cut(self.size).is_err();
            return Err(error);
        }
        self.size += records.len() as u64;
        self.dirty = true;
        Ok(())
    }

    /// Closes the segment being written and starts the next one.
    fn roll(&mut self) -> io::Result<()> {
        self.sync()?;
        // The number moves on only once the file is there: it is what keeps a prune off the segment being written.
        self.file = Box::new(OpenOptions::new().create(true).append(true).open(self.dir.join(name(self.number + 1)))?);
        sync_folder(&self.dir);
        self.number += 1;
        self.size = 0;
        self.torn = false;
        Ok(())
    }

    /// Forces what has been appended onto the disk. Cheap to call when nothing is waiting.
    pub fn sync(&mut self) -> io::Result<()> {
        if self.dirty {
            self.file.sync()?;
            self.dirty = false;
        }
        Ok(())
    }

    /// The closed segments a prune would delete, oldest first, with their sizes: those the log must lose to fit in
    /// `limit` bytes, and those last written before `before`. The segment being written is never one of them.
    pub fn doomed(&self, limit: u64, before: Option<SystemTime>) -> io::Result<Vec<(u64, u64)>> {
        let mut closed = Vec::new();
        let mut total = 0u64;
        for number in segments(&self.dir)? {
            let meta = fs::metadata(self.dir.join(name(number)))?;
            total += meta.len();
            if number != self.number {
                closed.push((number, meta.len(), meta.modified().ok()));
            }
        }
        let mut out = Vec::new();
        for (number, size, modified) in closed {
            // Everything in a segment arrived before the segment was last written, so an old enough segment holds only old runs.
            let expired = before.zip(modified).is_some_and(|(before, modified)| modified < before);
            if total <= limit && !expired {
                break;
            }
            total -= size;
            out.push((number, size));
        }
        Ok(out)
    }

    /// Deletes the oldest closed segments until the log fits in `limit` bytes, and any last written before `before`.
    /// Returns how many were removed.
    pub fn prune(&mut self, limit: u64, before: Option<SystemTime>) -> io::Result<usize> {
        let doomed = self.doomed(limit, before)?;
        for (number, _) in &doomed {
            fs::remove_file(self.dir.join(name(*number)))?;
        }
        Ok(doomed.len())
    }

    /// Replaces the whole log with `spans`, in the order given. The new segments are written and made durable before
    /// the old ones are deleted, so a crash partway leaves both and nothing is lost: a span read twice is kept once.
    pub fn rewrite<'a>(&mut self, spans: &mut dyn Iterator<Item = &'a Span>) -> io::Result<()> {
        let old = segments(&self.dir)?;
        self.roll()?;
        // Records of a few megabytes at most, however large the runs are, so none comes near the record limit.
        let full = (self.segment_bytes / 8).clamp(1, RECORD_FULL as u64) as usize;
        let mut record = Vec::new();
        let mut payload = vec![b'['];
        for span in spans {
            if payload.len() > 1 {
                payload.push(b',');
            }
            // The cost is worked out from the price table on load and is never stored.
            serde_json::to_writer(&mut payload, &Span { cost: None, ..span.clone() }).map_err(io::Error::other)?;
            if payload.len() >= full {
                payload.push(b']');
                record.clear();
                frame(&payload, &mut record);
                self.write(&record)?;
                payload.truncate(1);
            }
        }
        if payload.len() > 1 {
            payload.push(b']');
            record.clear();
            frame(&payload, &mut record);
            self.write(&record)?;
        }
        self.dirty = true;
        self.sync()?;
        for number in old {
            fs::remove_file(self.dir.join(name(number)))?;
        }
        Ok(())
    }

    /// Puts a full disk under the log.
    #[cfg(test)]
    pub fn break_disk(&mut self) {
        self.file = Box::new(tests::Full { file: OpenOptions::new().append(true).open(self.dir.join(name(self.number))).unwrap(), room: 0, cuts: true });
        self.dirty = true;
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
            start_ns: 1, end_ns: 2, error: None, model: None, input_tokens: 0, output_tokens: 0, cached_tokens: 0, cache_write_tokens: 0, tool: None, tool_args: None,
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
    fn a_batch_larger_than_a_record_may_be_is_read_back_whole_with_what_followed_it() {
        let dir = scratch("large");
        // A request of a few megabytes: many small spans under one long service name, which the log repeats on each.
        let service = "s".repeat(16 * 1024);
        let batch: Vec<Span> = (0..4_500).map(|i| Span { service: service.clone(), ..span("a", &i.to_string()) }).collect();
        {
            let (mut wal, _) = Wal::open(&dir, |_| {}).unwrap();
            wal.append(&batch).unwrap();
            assert!(wal.usage().1 > RECORD_LIMIT as u64);
            wal.append(&[span("b", "after")]).unwrap();
        }
        let (all, replay) = reopen(&dir);
        assert_eq!((all.len(), replay.torn_bytes, replay.damaged_segments), (4_501, 0, 0));
        assert_eq!(all.last().unwrap().span_id, "after");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A disk with room for so many more bytes, which may also refuse to shorten a file.
    pub struct Full {
        pub file: File,
        pub room: usize,
        pub cuts: bool,
    }
    impl Write for Full {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.room == 0 {
                return Err(io::Error::other("no space left on device"));
            }
            let written = self.file.write(&bytes[..bytes.len().min(self.room)])?;
            self.room -= written;
            Ok(written)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }
    impl Segment for Full {
        fn sync(&mut self) -> io::Result<()> {
            if self.room == 0 { Err(io::Error::other("no space left on device")) } else { self.file.sync_data() }
        }
        fn cut(&mut self, length: u64) -> io::Result<()> {
            if self.cuts { self.file.set_len(length) } else { Err(io::Error::other("input/output error")) }
        }
    }

    #[test]
    fn batches_acknowledged_after_a_write_that_failed_partway_are_not_lost() {
        for cuts in [true, false] {
            let dir = scratch(if cuts { "full-cut" } else { "full-uncut" });
            {
                let (mut wal, _) = Wal::open(&dir, |_| {}).unwrap();
                wal.append(&[span("a", "1")]).unwrap();
                let file = OpenOptions::new().append(true).open(dir.join(name(1))).unwrap();
                wal.file = Box::new(Full { file, room: 100, cuts });
                assert!(wal.append(&[span("a", "2")]).is_err(), "the disk filled up inside this record");
                // Room again: from here on every batch is acknowledged, so every one must be there after a restart.
                wal.file = Box::new(OpenOptions::new().append(true).open(dir.join(name(1))).unwrap());
                wal.append(&[span("a", "3")]).unwrap();
                wal.append(&[span("a", "4")]).unwrap();
            }
            let (all, replay) = reopen(&dir);
            assert_eq!(all.iter().map(|s| s.span_id.as_str()).collect::<Vec<_>>(), ["1", "3", "4"], "cuts: {cuts}");
            // Where the damage could not be cut off, the log went on in a new segment and left it behind.
            assert_eq!((replay.segments, replay.damaged_segments, replay.torn_bytes), if cuts { (1, 0, 0) } else { (2, 1, 0) });
            fs::remove_dir_all(dir).unwrap();
        }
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
            let removed = wal.prune(before / 2, None).unwrap();
            assert!(removed > 0);
            assert!(wal.usage().1 <= before / 2 + 1_000);
        }
        let (all, _) = reopen(&dir);
        assert!(!all.is_empty() && all.len() < 20);
        assert_eq!(all.last().unwrap().span_id, "19", "the newest data survives pruning");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn segments_last_written_before_a_cutoff_are_pruned_whatever_the_size_limit() {
        let dir = scratch("aged");
        let (mut wal, _) = Wal::open_sized(&dir, 1_000, &mut |_| {}).unwrap();
        for i in 0..8 {
            wal.append(&[span("a", &i.to_string())]).unwrap();
        }
        let count = wal.usage().0;
        assert!(count >= 4);
        // The two oldest segments were last written two hours ago.
        let old = SystemTime::now() - std::time::Duration::from_secs(7_200);
        for number in [1, 2] {
            OpenOptions::new().write(true).open(dir.join(name(number))).unwrap().set_modified(old).unwrap();
        }
        let hour_ago = SystemTime::now() - std::time::Duration::from_secs(3_600);
        assert!(wal.doomed(u64::MAX, None).unwrap().is_empty());
        assert_eq!(wal.doomed(u64::MAX, Some(hour_ago)).unwrap().iter().map(|d| d.0).collect::<Vec<_>>(), [1, 2], "listing them deletes nothing");
        assert_eq!(wal.usage().0, count);
        assert_eq!(wal.prune(u64::MAX, Some(hour_ago)).unwrap(), 2);
        assert_eq!(wal.usage().0, count - 2);
        // Even a cutoff in the future leaves the segment being written alone.
        wal.prune(u64::MAX, Some(SystemTime::now() + std::time::Duration::from_secs(60))).unwrap();
        assert_eq!(wal.usage().0, 1);
        drop(wal);
        let (all, _) = reopen(&dir);
        assert_eq!(all.last().unwrap().span_id, "7");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_rewritten_log_holds_exactly_what_it_was_given_and_takes_appends_after() {
        let dir = scratch("rewrite");
        {
            let (mut wal, _) = Wal::open_sized(&dir, 1_000, &mut |_| {}).unwrap();
            let all: Vec<Span> = (0..12).map(|i| span("a", &i.to_string())).collect();
            for one in &all {
                wal.append(std::slice::from_ref(one)).unwrap();
            }
            let before = wal.usage().1;
            let priced = Span { cost: Some(1.5), ..all[11].clone() };
            let keep = [all[3].clone(), all[7].clone(), priced];
            wal.rewrite(&mut keep.iter()).unwrap();
            assert!(wal.usage().1 < before / 2, "the old segments are gone");
            wal.append(&[span("b", "new")]).unwrap();
        }
        let (all, replay) = reopen(&dir);
        assert_eq!(all.iter().map(|s| s.span_id.as_str()).collect::<Vec<_>>(), ["3", "7", "11", "new"]);
        assert_eq!((replay.torn_bytes, replay.damaged_segments), (0, 0));
        assert!(all.iter().all(|s| s.cost.is_none()));
        let text = fs::read_dir(&dir).unwrap().map(|e| fs::read(e.unwrap().path()).unwrap()).map(|b| String::from_utf8_lossy(&b).into_owned()).collect::<String>();
        assert!(!text.contains("\"cost\""), "a cost is never written to the log");
        // Rewriting to nothing leaves an empty, usable log.
        {
            let (mut wal, _) = Wal::open_sized(&dir, 1_000, &mut |_| {}).unwrap();
            wal.rewrite(&mut std::iter::empty()).unwrap();
            assert_eq!(wal.usage().1, 0);
        }
        assert!(reopen(&dir).0.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_record_costs_itself_and_not_the_good_ones_after_it() {
        let dir = scratch("bitrot");
        {
            let (mut wal, _) = Wal::open(&dir, |_| {}).unwrap();
            for id in ["1", "2", "3", "4"] {
                wal.append(&[span("a", id)]).unwrap();
            }
        }
        let path = dir.join(name(1));
        let mut bytes = fs::read(&path).unwrap();
        let (_, first) = record(&bytes, 0).unwrap();
        bytes[first + 40] ^= 0x20;
        fs::write(&path, &bytes).unwrap();
        for _ in 0..2 {
            let (all, replay) = reopen(&dir);
            assert_eq!(all.iter().map(|s| s.span_id.as_str()).collect::<Vec<_>>(), ["1", "3", "4"]);
            assert_eq!((replay.records, replay.damaged_segments, replay.torn_bytes), (3, 1, 0), "nothing good is cut off the newest segment");
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
