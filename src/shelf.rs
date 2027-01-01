//! Where in the log each record is, so that the spans of one run can be read back without reading the rest.
//!
//! A run remembers its records by `Place`, which never changes. Where a place is in its file does change, when a prune
//! puts a shorter file in a segment's stead, so that is looked up here.

use crate::model::Span;
use crate::wal::{name, read_record};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// One record of the log: its segment, and which of the segment's records it was when this process first saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub segment: u32,
    record: u32,
}

/// Stands in the place of a record that is not in the log any more.
const GONE: u32 = u32::MAX;

#[derive(Default)]
pub struct Shelf {
    dir: PathBuf,
    /// For each segment, where each of its records begins.
    offsets: RwLock<HashMap<u32, Vec<u32>>>,
    /// For each segment about to be replaced, where its records begin now and where they will. What is missing goes.
    moves: Mutex<HashMap<u32, HashMap<u32, u32>>>,
    /// Segments deleted to keep to a limit that the store has not dealt with yet.
    lost: Mutex<Vec<u32>>,
}

impl Shelf {
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), ..Self::default() }
    }

    /// Takes note of a record that begins at `offset`.
    pub fn add(&self, segment: u64, offset: u64) -> Place {
        let mut offsets = self.offsets.write().unwrap();
        let records = offsets.entry(segment as u32).or_default();
        records.push(u32::try_from(offset).unwrap_or(GONE));
        Place { segment: segment as u32, record: records.len() as u32 - 1 }
    }

    /// Forgets what replacements were being prepared.
    pub fn nothing_moves(&self) {
        self.moves.lock().unwrap().clear();
    }

    pub fn will_move(&self, segment: u64, moved: HashMap<u32, u32>) {
        self.moves.lock().unwrap().insert(segment as u32, moved);
    }

    /// Runs `swap`, which puts a segment's replacement in its stead, so that nobody looks a record up in between.
    pub fn replace(&self, segment: u64, swap: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let mut offsets = self.offsets.write().unwrap();
        swap()?;
        if let (Some(moved), Some(records)) = (self.moves.lock().unwrap().remove(&(segment as u32)), offsets.get_mut(&(segment as u32))) {
            for offset in records {
                *offset = moved.get(offset).copied().unwrap_or(GONE);
            }
        }
        Ok(())
    }

    /// The segment was deleted because nothing in it was to stay.
    pub fn remove(&self, segment: u64) {
        self.offsets.write().unwrap().remove(&(segment as u32));
    }

    /// The segment was deleted to keep to a limit, whatever was in it.
    pub fn lose(&self, segment: u64) {
        self.remove(segment);
        self.lost.lock().unwrap().push(segment as u32);
    }

    /// The segments lost since this was last asked.
    pub fn take_lost(&self) -> HashSet<u32> {
        self.lost.lock().unwrap().drain(..).collect()
    }

    /// Opens the files the places are in, and says where in each file. Places that are gone are left out.
    fn find(&self, places: &[Place]) -> io::Result<(HashMap<u32, File>, Vec<(Place, u32)>)> {
        let offsets = self.offsets.read().unwrap();
        let (mut files, mut found) = (HashMap::new(), Vec::with_capacity(places.len()));
        for place in places {
            let Some(offset) = offsets.get(&place.segment).and_then(|records| records.get(place.record as usize)).filter(|offset| **offset != GONE) else { continue };
            if !files.contains_key(&place.segment) {
                // A file opened while the table is held is the one the table speaks of, even if it is replaced right after.
                match File::open(self.dir.join(name(place.segment as u64))) {
                    Ok(file) => { files.insert(place.segment, file); }
                    // Just deleted to keep to a limit.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                }
            }
            found.push((*place, *offset));
        }
        Ok((files, found))
    }
}

/// How many records with several runs in them a reader keeps at hand: the runs asked for next are often in the same ones.
const AT_HAND: usize = 4;

/// Reads runs back from the log.
pub struct Reader<'a> {
    shelf: &'a Shelf,
    at_hand: VecDeque<(Place, Arc<Vec<Span>>)>,
}

impl<'a> Reader<'a> {
    pub fn new(shelf: &'a Shelf) -> Self {
        Self { shelf, at_hand: VecDeque::new() }
    }

    /// Every span the run `id` has in the records at `places`, in the order they arrived.
    pub fn spans(&mut self, id: &str, places: &[Place]) -> io::Result<Vec<Span>> {
        let (files, found) = self.shelf.find(places)?;
        let mut out = Vec::new();
        for (place, offset) in found {
            if let Some((_, spans)) = self.at_hand.iter().find(|(known, _)| *known == place) {
                out.extend(spans.iter().filter(|span| span.trace_id == id).cloned());
                continue;
            }
            let damaged = || io::Error::new(io::ErrorKind::InvalidData, format!("a record in log segment {} is damaged", name(place.segment as u64)));
            let payload = read_record(&files[&place.segment], offset as u64)?.ok_or_else(damaged)?;
            let spans: Vec<Span> = serde_json::from_slice(&payload).map_err(|_| damaged())?;
            if spans.iter().all(|span| span.trace_id == id) {
                out.extend(spans);
                continue;
            }
            out.extend(spans.iter().filter(|span| span.trace_id == id).cloned());
            if self.at_hand.len() >= AT_HAND {
                self.at_hand.pop_front();
            }
            self.at_hand.push_back((place, Arc::new(spans)));
        }
        Ok(out)
    }
}

/// How many threads share work that is done run by run.
pub fn hands() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8)
}

/// Does `work` for every item, several at once, each with a reader at hand. The answers come in the order of the items.
pub fn share_out<T: Sync, R: Send>(shelf: &Shelf, items: &[T], work: impl Fn(&mut Reader, &T) -> R + Sync) -> Vec<R> {
    let share = items.len().div_ceil(hands()).max(1);
    let one = |items: &[T]| {
        let mut reader = Reader::new(shelf);
        items.iter().map(|item| work(&mut reader, item)).collect::<Vec<R>>()
    };
    if items.len() <= share {
        return one(items);
    }
    std::thread::scope(|scope| {
        let tasks: Vec<_> = items.chunks(share).map(|items| scope.spawn(|| one(items))).collect();
        tasks.into_iter().flat_map(|task| task.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
    })
}
