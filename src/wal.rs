//! The log on disk. Every batch of spans is appended to a segment file before it is acknowledged,
//! each record carrying its length and a checksum, so a crash mid-write costs at most the record being written.
//!
//! Record layout: `[length: u32 LE][crc32 of payload: u32 LE][payload: JSON array of spans]`.
//! That layout is format 1; `FORMAT` goes up if it ever changes.

use crate::model::Span;
use crate::settings::write_atomically;
use crate::shelf::{Place, Shelf};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::Arc;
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
    /// What makes everything written so far durable, as a job of its own that needs no hold on the log while it runs.
    fn flush_later(&self) -> io::Result<Flush>;
    /// Cuts the segment back to its first `length` bytes.
    fn cut(&mut self, length: u64) -> io::Result<()>;
}

pub type Flush = Box<dyn FnOnce() -> io::Result<()> + Send>;

impl Segment for File {
    fn sync(&mut self) -> io::Result<()> {
        self.sync_data()
    }
    fn flush_later(&self) -> io::Result<Flush> {
        let file = self.try_clone()?;
        Ok(Box::new(move || file.sync_data()))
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
    /// Where every record is, for whoever wants to read one again.
    pub shelf: Arc<Shelf>,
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

pub fn name(number: u64) -> String {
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

/// The payload of the record at `at`, if a whole one with the right checksum is there.
pub fn read_record(mut file: &File, at: u64) -> io::Result<Option<Vec<u8>>> {
    let length = file.metadata()?.len();
    if at + 8 > length {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(at))?;
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    let (size, checksum) = header_of(&header);
    if size > RECORD_LIMIT || at + 8 + size as u64 > length {
        return Ok(None);
    }
    let mut payload = vec![0; size as usize];
    file.read_exact(&mut payload)?;
    Ok((crc32fast::hash(&payload) == checksum).then_some(payload))
}

/// The length and the checksum a record begins with.
fn header_of(header: &[u8; 8]) -> (u32, u32) {
    let number = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    (number(0), number(4))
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

/// Hands every good record of a segment to `each`, in order: where it begins, its payload, and the spans in it. Only one
/// record is held at a time, so a segment of any size can be read in little memory.
fn read_segment(path: &Path, mut each: impl FnMut(u64, &[u8], Vec<Span>)) -> io::Result<Found> {
    let file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut out = Found { good: 0, torn: false, records: 0, stepped_over: 0 };
    let (mut at, mut passed) = (0u64, 0);
    let (mut header, mut payload) = ([0; 8], Vec::new());
    while at + 8 <= length {
        reader.read_exact(&mut header)?;
        let (size, checksum) = header_of(&header);
        let to = at + 8 + size as u64;
        if size > RECORD_LIMIT || to > length {
            break;
        }
        payload.resize(size as usize, 0);
        reader.read_exact(&mut payload)?;
        let spans = if crc32fast::hash(&payload) == checksum { serde_json::from_slice::<Vec<Span>>(&payload).ok() } else { None };
        match spans {
            Some(spans) => {
                each(at, &payload, spans);
                out.records += 1;
                out.stepped_over += std::mem::take(&mut passed);
                out.good = to;
            }
            // A bad byte inside a record leaves its length right, and the next one in its place.
            None if read_record(&File::open(path)?, to)?.is_some() => passed += 1,
            None => break,
        }
        at = to;
    }
    out.torn = out.good < length;
    Ok(out)
}

/// Taking runs out of the closed segments, one segment at a time.
pub struct Sweep {
    dir: PathBuf,
    segments: Vec<u64>,
    shelf: Arc<Shelf>,
}

/// What a sweep will do once it is committed. It is written to the log's folder first, so that a sweep interrupted
/// partway through is finished at the next start and never leaves half of a run behind.
#[derive(Default, Serialize, Deserialize)]
pub struct Plan {
    /// Segments whose replacement is ready beside them.
    replace: Vec<u64>,
    /// Segments with nothing left in them.
    delete: Vec<u64>,
}

const PLAN: &str = "sweep.json";

fn replacement(number: u64) -> String {
    format!("{number:08}.new")
}

/// Finishes a sweep that was committed but interrupted, and clears away what one that was not had written.
fn settle(dir: &Path, shelf: &Shelf) -> io::Result<()> {
    match fs::read(dir.join(PLAN)) {
        Ok(text) => carry_out(dir, &serde_json::from_slice(&text).map_err(|error| io::Error::other(format!("{} cannot be read: {error}", dir.join(PLAN).display())))?, shelf)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|kind| kind == "new") {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Does what a plan says, or what is left of it, and then forgets the plan.
fn carry_out(dir: &Path, plan: &Plan, shelf: &Shelf) -> io::Result<()> {
    let done_before = |result: io::Result<()>| match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    for number in &plan.replace {
        shelf.replace(*number, || done_before(fs::rename(dir.join(replacement(*number)), dir.join(name(*number)))))?;
    }
    for number in &plan.delete {
        done_before(fs::remove_file(dir.join(name(*number))))?;
        shelf.remove(*number);
    }
    // The plan may only go once what it says is sure to last.
    sync_folder(dir);
    done_before(fs::remove_file(dir.join(PLAN)))?;
    sync_folder(dir);
    Ok(())
}

impl Sweep {
    /// Writes a replacement for every segment that holds a run `keep` says no to, leaving the log itself as it is. When
    /// this fails nothing has been removed.
    pub fn prepare(&self, keep: impl Fn(&str) -> bool) -> io::Result<Plan> {
        self.shelf.nothing_moves();
        let mut plan = Plan::default();
        for number in &self.segments {
            if let Err(error) = self.filter(*number, &keep, &mut plan) {
                for number in &self.segments {
                    let _ = fs::remove_file(self.dir.join(replacement(*number)));
                }
                return Err(error);
            }
        }
        Ok(plan)
    }

    fn filter(&self, number: u64, keep: &impl Fn(&str) -> bool, plan: &mut Plan) -> io::Result<()> {
        let path = self.dir.join(name(number));
        let (mut kept, mut removed, mut failed) = (Vec::new(), false, None);
        let mut moved = HashMap::new();
        let found = read_segment(&path, |at, payload, mut spans| {
            let before = spans.len();
            spans.retain(|span| keep(&span.trace_id));
            if !spans.is_empty() {
                moved.insert(at as u32, kept.len() as u32);
            }
            if spans.len() == before {
                frame(payload, &mut kept);
                return;
            }
            removed = true;
            if !spans.is_empty() {
                match serde_json::to_vec(&spans) {
                    Ok(payload) => frame(&payload, &mut kept),
                    Err(error) => failed = Some(io::Error::other(error)),
                }
            }
        })?;
        if let Some(error) = failed {
            return Err(error);
        }
        // Bytes that cannot be read may be a run that was to go, so they do not stay either.
        if !removed && !found.torn && found.stepped_over == 0 {
            return Ok(());
        }
        if kept.is_empty() {
            plan.delete.push(number);
            return Ok(());
        }
        let mut file = File::create(self.dir.join(replacement(number)))?;
        file.write_all(&kept)?;
        // The age limit goes by when a segment was last written to, which this is not.
        file.set_modified(fs::metadata(&path)?.modified()?)?;
        file.sync_all()?;
        self.shelf.will_move(number, moved);
        plan.replace.push(number);
        Ok(())
    }

    /// Puts the plan down for good. From here on it will be carried out, if need be by the next start.
    pub fn commit(&self, plan: &Plan) -> io::Result<()> {
        if let Err(error) = serde_json::to_string(plan).map_err(io::Error::other).and_then(|text| write_atomically(&self.dir.join(PLAN), &text)) {
            for number in &plan.replace {
                let _ = fs::remove_file(self.dir.join(replacement(*number)));
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn carry_out(&self, plan: &Plan) -> io::Result<()> {
        carry_out(&self.dir, plan, &self.shelf)
    }
}

impl Wal {
    /// Opens the log in `dir`, handing every stored batch to `each` in the order it was written, with the place of the
    /// record it is in. Up to `hands` segments are decoded at once, and held in memory for it; one is not.
    pub fn open(dir: &Path, segment_bytes: u64, hands: usize, each: &mut dyn FnMut(Place, Vec<Span>)) -> io::Result<(Self, Replay)> {
        fs::create_dir_all(dir)?;
        let shelf = Arc::new(Shelf::new(dir));
        settle(dir, &shelf)?;
        let numbers = segments(dir)?;
        let mut replay = Replay { segments: numbers.len(), ..Replay::default() };
        let mut tail = 0u64;
        // Nearly all the time goes into decoding, so a few segments are decoded at once and handed on in their order.
        let mut decoded = numbers.chunks(hands.max(1)).filter(|_| hands > 1).flat_map(|group| std::thread::scope(|scope| {
            let tasks: Vec<_> = group.iter().map(|number| scope.spawn(move || {
                let mut batches = Vec::new();
                read_segment(&dir.join(name(*number)), |at, _, batch| batches.push((at, batch))).map(|read| (read, batches))
            })).collect();
            tasks.into_iter().map(|task| task.join().unwrap_or_else(|_| Err(io::Error::other("a segment could not be decoded")))).collect::<Vec<_>>()
        }));
        for (position, number) in numbers.iter().enumerate() {
            let path = dir.join(name(*number));
            let mut spans = 0;
            let mut hand_on = |at: u64, batch: Vec<Span>| {
                spans += batch.len();
                each(shelf.add(*number, at), batch);
            };
            let read = if hands > 1 {
                let (read, batches) = decoded.next().unwrap_or_else(|| Err(io::Error::other("a segment was not read")))?;
                batches.into_iter().for_each(|(at, batch)| hand_on(at, batch));
                read
            } else {
                read_segment(&path, |at, _, batch| hand_on(at, batch))?
            };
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
        Ok((Self { dir: dir.to_path_buf(), file: Box::new(file), number, size: tail, dirty: false, torn: false, segment_bytes, shelf }, replay))
    }

    /// Appends one batch. The bytes are handed to the operating system before this returns; `sync` makes them durable.
    /// Returns the place each span went to.
    pub fn append(&mut self, spans: &[Span]) -> io::Result<Vec<Place>> {
        if spans.is_empty() {
            return Ok(Vec::new());
        }
        // One record nearly always. A batch that would come near the record limit is spread over several, written in
        // one go so that it is still kept whole or not at all.
        let mut records = Vec::new();
        // Where each record begins among these, and how many spans it holds.
        let mut starts: Vec<(u64, usize)> = Vec::new();
        let mut held = 0;
        let mut payload = vec![b'['];
        for span in spans {
            if payload.len() > 1 {
                payload.push(b',');
            }
            serde_json::to_writer(&mut payload, span).map_err(io::Error::other)?;
            held += 1;
            if payload.len() >= RECORD_FULL {
                payload.push(b']');
                starts.push((records.len() as u64, std::mem::take(&mut held)));
                frame(&payload, &mut records);
                payload.truncate(1);
            }
        }
        if payload.len() > 1 {
            payload.push(b']');
            starts.push((records.len() as u64, held));
            frame(&payload, &mut records);
        }
        self.write(&records)?;
        let base = self.size - records.len() as u64;
        Ok(starts.into_iter().flat_map(|(at, held)| std::iter::repeat_n(self.shelf.add(self.number, base + at), held)).collect())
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

    /// The same as `sync` in two halves, so that appends need not wait for the disk: this takes note of what is waiting
    /// and returns the job that makes it durable. If that job fails, `unsynced` puts the note back.
    pub fn sync_later(&mut self) -> io::Result<Option<Flush>> {
        if !self.dirty {
            return Ok(None);
        }
        let flush = self.file.flush_later()?;
        self.dirty = false;
        Ok(Some(flush))
    }

    pub fn unsynced(&mut self) {
        self.dirty = true;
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
            self.shelf.lose(*number);
        }
        Ok(doomed.len())
    }

    /// Closes the segment being written, so that everything stored so far is in closed segments, and returns the work
    /// of taking runs out of those. That work needs no hold on the log: appends go to a segment it never touches.
    /// `prune` must not run until it is done.
    pub fn sweep(&mut self) -> io::Result<Sweep> {
        settle(&self.dir, &self.shelf)?;
        if self.size > 0 || self.torn {
            self.roll()?;
        }
        let segments = segments(&self.dir)?.into_iter().filter(|number| *number < self.number).collect();
        Ok(Sweep { dir: self.dir.clone(), segments, shelf: self.shelf.clone() })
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

    fn open_sized(dir: &Path, segment_bytes: u64) -> io::Result<(Wal, Replay)> {
        Wal::open(dir, segment_bytes, 1, &mut |_, _| {})
    }

    fn reopen(dir: &Path) -> (Vec<Span>, Replay) {
        // However many segments are decoded at once, the log reads the same.
        let (one, several) = (read_back(dir, 1), read_back(dir, 8));
        assert_eq!(one.0, several.0);
        // What was torn off the end is only there to be found the first time.
        assert_eq!(Replay { torn_bytes: 0, ..one.1 }, several.1);
        one
    }

    fn read_back(dir: &Path, hands: usize) -> (Vec<Span>, Replay) {
        let mut all = Vec::new();
        let (_, replay) = Wal::open(dir, SEGMENT_BYTES, hands, &mut |_, batch| all.extend(batch)).unwrap();
        (all, replay)
    }

    #[test]
    fn what_was_appended_comes_back_in_order() {
        let dir = scratch("order");
        {
            let (mut wal, _) = open_sized(&dir, SEGMENT_BYTES).unwrap();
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
            let (mut wal, _) = open_sized(&dir, SEGMENT_BYTES).unwrap();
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
            let (mut wal, _) = open_sized(&dir, SEGMENT_BYTES).unwrap();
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
            let (mut wal, _) = open_sized(&dir, SEGMENT_BYTES).unwrap();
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
        fn flush_later(&self) -> io::Result<Flush> {
            if self.room == 0 { Err(io::Error::other("no space left on device")) } else { Segment::flush_later(&self.file) }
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
                let (mut wal, _) = open_sized(&dir, SEGMENT_BYTES).unwrap();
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
            let (mut wal, _) = open_sized(&dir, SEGMENT_BYTES).unwrap();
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
            let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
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
            let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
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
        let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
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

    fn sweep(wal: &mut Wal, keep: impl Fn(&str) -> bool) {
        let sweep = wal.sweep().unwrap();
        let plan = sweep.prepare(keep).unwrap();
        sweep.commit(&plan).unwrap();
        sweep.carry_out(&plan).unwrap();
    }

    fn ids(spans: &[Span]) -> Vec<&str> {
        spans.iter().map(|s| s.span_id.as_str()).collect()
    }

    /// Everything in the log's folder but its segments.
    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| !n.ends_with(".seg")).collect()
    }

    #[test]
    fn a_sweep_takes_out_whole_runs_and_leaves_segments_without_them_untouched() {
        let dir = scratch("sweep");
        {
            let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
            // Two records to a segment: [a a] [a b] [b b] and then one batch holding both runs.
            for (trace, id) in [("a", "1"), ("a", "2"), ("a", "3"), ("b", "4"), ("b", "5"), ("b", "6")] {
                wal.append(&[span(trace, id)]).unwrap();
            }
            wal.append(&[span("a", "7"), span("b", "8")]).unwrap();
            assert_eq!(wal.usage().0, 4);
            let old = SystemTime::now() - std::time::Duration::from_secs(7_200);
            OpenOptions::new().write(true).open(dir.join(name(2))).unwrap().set_modified(old).unwrap();
            let untouched = fs::read(dir.join(name(3))).unwrap();
            sweep(&mut wal, |trace| trace == "b");
            assert!(!dir.join(name(1)).exists(), "a segment with nothing left in it is deleted");
            assert_eq!(fs::read(dir.join(name(3))).unwrap(), untouched);
            let age = SystemTime::now().duration_since(fs::metadata(dir.join(name(2))).unwrap().modified().unwrap()).unwrap();
            assert!(age.as_secs() >= 7_000, "a rewritten segment is as old as it was, for the age limit");
            wal.append(&[span("c", "new")]).unwrap();
        }
        let (all, replay) = reopen(&dir);
        assert_eq!(ids(&all), ["4", "5", "6", "8", "new"]);
        assert_eq!((replay.torn_bytes, replay.damaged_segments), (0, 0));
        assert!(leftovers(&dir).is_empty());
        // Sweeping everything out leaves an empty, usable log.
        {
            let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
            sweep(&mut wal, |_| false);
            assert_eq!(wal.usage(), (1, 0));
        }
        assert!(reopen(&dir).0.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn batches_are_appended_at_every_stage_of_a_sweep_and_none_is_lost() {
        let dir = scratch("sweep-append");
        {
            let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
            for i in 0..8 {
                wal.append(&[span(if i % 2 == 0 { "old" } else { "kept" }, &i.to_string())]).unwrap();
            }
            let sweep = wal.sweep().unwrap();
            wal.append(&[span("old", "a")]).unwrap();
            let plan = sweep.prepare(|trace| trace == "kept").unwrap();
            wal.append(&[span("new", "b")]).unwrap();
            sweep.commit(&plan).unwrap();
            wal.append(&[span("new", "c")]).unwrap();
            sweep.carry_out(&plan).unwrap();
            wal.append(&[span("new", "d")]).unwrap();
        }
        let (all, _) = reopen(&dir);
        assert_eq!(ids(&all), ["1", "3", "5", "7", "a", "b", "c", "d"], "what arrives during a sweep is not part of it");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_sweep_cut_short_is_undone_before_it_is_committed_and_finished_after() {
        for (committed, renamed) in [(false, false), (true, false), (true, true)] {
            let dir = scratch(&format!("sweep-crash-{committed}-{renamed}"));
            {
                let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
                for i in 0..6 {
                    wal.append(&[span(if i % 2 == 0 { "old" } else { "kept" }, &i.to_string())]).unwrap();
                }
                let sweep = wal.sweep().unwrap();
                let plan = sweep.prepare(|trace| trace == "kept").unwrap();
                assert_eq!(plan.replace, [1, 2, 3]);
                if committed {
                    sweep.commit(&plan).unwrap();
                }
                if renamed {
                    fs::rename(dir.join(replacement(1)), dir.join(name(1))).unwrap();
                }
            }
            let (all, _) = reopen(&dir);
            let expected: &[&str] = if committed { &["1", "3", "5"] } else { &["0", "1", "2", "3", "4", "5"] };
            assert_eq!(ids(&all), expected, "committed: {committed}, renamed: {renamed}");
            assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_sweep_that_cannot_write_removes_nothing_and_clears_up() {
        let dir = scratch("sweep-fails");
        {
            let (mut wal, _) = open_sized(&dir, 1_000).unwrap();
            for i in 0..4 {
                wal.append(&[span(if i % 2 == 0 { "old" } else { "kept" }, &i.to_string())]).unwrap();
            }
            let sweep = wal.sweep().unwrap();
            // A folder where the second replacement should go stands in for a disk that will not take it.
            fs::create_dir(dir.join(replacement(2))).unwrap();
            assert!(sweep.prepare(|trace| trace == "kept").is_err());
            assert!(!dir.join(replacement(1)).exists());
            fs::remove_dir(dir.join(replacement(2))).unwrap();
        }
        assert_eq!(reopen(&dir).0.len(), 4);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_record_costs_itself_and_not_the_good_ones_after_it() {
        let dir = scratch("bitrot");
        {
            let (mut wal, _) = open_sized(&dir, SEGMENT_BYTES).unwrap();
            for id in ["1", "2", "3", "4"] {
                wal.append(&[span("a", id)]).unwrap();
            }
        }
        let path = dir.join(name(1));
        let mut bytes = fs::read(&path).unwrap();
        let first = 8 + header_of(bytes[..8].try_into().unwrap()).0 as usize;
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
