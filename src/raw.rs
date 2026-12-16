//! Reads a live log from its file instead of through the event log API, which is many times
//! faster. Windows writes to the file at the same time, and the newest events may not be in it
//! yet. So only blocks with a valid checksum count, and the API supplies whatever is missing.

use crate::event::Builder;
use crate::load::{self, CHUNK, HEADER, Output, open_evtx};
use crate::winevt::{self, Server};
use evtx::EvtxChunkData;
use std::fs::File;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Chunks per read, 256 KB.
const RUN: u64 = 4;

pub struct LogFile {
    /// One handle per reader, because Windows does not run reads on the same handle in parallel.
    files: Vec<File>,
    chunks: u64,
    /// The oldest record number in the log.
    oldest: u64,
}

/// Opens the file of a channel. `None` if only the API can read this log.
pub fn open(server: Option<&Server>, channel: &str) -> Option<LogFile> {
    let path = winevt::log_file(server, channel)?;
    // One core stays free for the window.
    let readers = std::thread::available_parallelism().map_or(2, |n| (n.get() - 1).clamp(2, 16));
    std::thread::scope(|scope| {
        let oldest = scope.spawn(|| {
            let query = winevt::query_after(server, channel, None).ok()?;
            winevt::record_number(winevt::next(&query, 1).ok()?.first()?).ok()
        });
        let files: Vec<_> = (0..readers).map(|_| scope.spawn(|| open_evtx(&path).ok())).collect();
        let files = files.into_iter().map(|f| f.join().unwrap()).collect::<Option<Vec<_>>>()?;
        let chunks = files[0].1;
        let files = files.into_iter().map(|(file, _)| file).collect();
        Some(LogFile { files, chunks, oldest: oldest.join().unwrap()? })
    })
}

impl LogFile {
    /// Sends the events older than record number `before`. `builder` makes empty builders that
    /// leave out events from before the wanted time. Returns the record numbers that were not
    /// read and how many records were damaged, or `None` if the file was of no use.
    pub fn read(
        self,
        before: u64,
        builder: &(dyn Fn() -> Builder + Sync),
        out: &Output,
    ) -> Option<(Vec<Range<u64>>, usize)> {
        let wanted = self.oldest..before;
        if wanted.is_empty() {
            return Some((Vec::new(), 0));
        }
        let total = (before - self.oldest) as f32;
        let newest = newest_chunk(self.chunks, self.files.len(), |reader, chunk| {
            first_record(&self.files[reader], chunk)
        });
        let runs = self.chunks.div_ceil(RUN);
        let (next, done, bad) = (AtomicU64::new(0), AtomicBool::new(false), AtomicU64::new(0));
        let covered = Mutex::new(Vec::<Range<u64>>::new());

        let read_runs = |file: &File| {
            while !done.load(Relaxed) && !out.cancelled() {
                let age = next.fetch_add(1, Relaxed);
                if age >= runs {
                    break;
                }
                // The log writes its chunks in a ring, so older ones come before the newest one,
                // then from the end of the file.
                let run = (newest / RUN + runs - age) % runs;
                let mut data = vec![0; (RUN * CHUNK) as usize];
                let Ok(len) = load::read_at(file, HEADER + run * RUN * CHUNK, &mut data) else {
                    continue;
                };
                let (mut events, mut errors) = (builder(), 0);
                for chunk in data[..len].chunks_exact(CHUNK as usize) {
                    let Ok(mut chunk) = EvtxChunkData::new(chunk.to_vec(), true) else { continue };
                    let last = chunk.header.last_event_record_id;
                    let ids = chunk.header.first_event_record_id.max(wanted.start)
                        ..last.saturating_add(1).min(before);
                    if ids.is_empty() {
                        continue;
                    }
                    {
                        let mut covered = covered.lock().unwrap();
                        if covered.iter().any(|c| c.start < ids.end && ids.start < c.end) {
                            continue;
                        }
                        covered.push(ids.clone());
                    }
                    errors += load::read_records(&mut chunk, |id, xml| {
                        if ids.contains(&id) {
                            events.push(xml, 0);
                        }
                        true
                    });
                }
                // The runs after this one most likely hold even older events, so they are left to
                // the API, which can tell without sending them. The first run proves nothing: in a
                // full ring, the oldest chunks follow the newest one.
                if age > 0 && events.len() == 0 && events.skipped > 0 {
                    done.store(true, Relaxed);
                }
                bad.fetch_add((errors + events.bad) as u64, Relaxed);
                let read: u64 = covered.lock().unwrap().iter().map(|r| r.end - r.start).sum();
                out.send(events, (read as f32 / total).min(0.99));
            }
        };
        std::thread::scope(|scope| {
            for file in &self.files {
                scope.spawn(|| read_runs(file));
            }
        });
        let covered = covered.into_inner().unwrap();
        if covered.is_empty() {
            return None;
        }
        Some((holes(covered, wanted), bad.into_inner() as usize))
    }
}

/// The number of the first record in a chunk, or 0 if the chunk is empty.
fn first_record(file: &File, chunk: u64) -> u64 {
    let mut head = [0; 32];
    match load::read_at(file, HEADER + chunk * CHUNK, &mut head) {
        Ok(32) if head.starts_with(b"ElfChnk\0") => {
            u64::from_le_bytes(head[24..].try_into().unwrap())
        }
        _ => 0,
    }
}

/// Finds the chunk with the newest records. `first(reader, chunk)` says where a chunk starts.
/// From chunk 0 on the numbers rise up to the newest chunk. Behind it are older or empty ones.
fn newest_chunk(chunks: u64, readers: usize, first: impl Fn(usize, u64) -> u64 + Sync) -> u64 {
    let (mut low, mut high) = (0, chunks);
    while high - low > 1 {
        let step = (high - low).div_ceil(readers as u64);
        let first = &first;
        low = std::thread::scope(|scope| {
            let probes: Vec<_> = (low..high)
                .step_by(step as usize)
                .enumerate()
                .map(|(reader, chunk)| scope.spawn(move || (first(reader, chunk), chunk)))
                .collect();
            probes.into_iter().map(|p| p.join().unwrap()).max().unwrap().1
        });
        high = high.min(low + step);
    }
    low
}

/// The parts of `wanted` that `covered` lacks, newest first.
fn holes(mut covered: Vec<Range<u64>>, wanted: Range<u64>) -> Vec<Range<u64>> {
    covered.sort_by_key(|r| r.start);
    let (mut at, mut holes) = (wanted.start, Vec::new());
    for r in covered {
        if r.start > at {
            holes.push(at..r.start);
        }
        at = at.max(r.end);
    }
    if at < wanted.end {
        holes.push(at..wanted.end);
    }
    holes.reverse();
    holes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_newest_chunk_of_a_ring() {
        for chunks in [1, 2, 5, 16, 17, 70] {
            for newest in 0..chunks {
                // Once around the ring, and on the first round with empty chunks at the end.
                let full = |chunk| if chunk <= newest { 5000 + chunk * 70 } else { 1 + chunk * 4 };
                let fresh = |chunk| if chunk <= newest { 1 + chunk * 70 } else { 0 };
                assert_eq!(newest_chunk(chunks, 16, |_, c| full(c)), newest, "of {chunks}");
                assert_eq!(newest_chunk(chunks, 4, |_, c| fresh(c)), newest, "of {chunks}");
            }
        }
    }

    #[test]
    fn finds_what_the_file_lacks() {
        assert_eq!(holes(vec![50..80, 10..40], 5..90), [80..90, 40..50, 5..10]);
        assert_eq!(holes(vec![10..40, 40..90], 10..90), []);
    }
}
