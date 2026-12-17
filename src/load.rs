//! Reads events from .evtx files and live channels on background threads.

use crate::event::{Builder, Segment};
use crate::raw;
use crate::winevt::{self, Server, Template};
use evtx::{EvtxChunkData, ParserSettings};
use jiff::Timestamp;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc::Sender};
use std::time::{Duration, Instant};

pub const HEADER: u64 = 4096;
pub const CHUNK: u64 = 65536;
/// File chunks per segment, about 1 MB of log.
const CHUNKS_PER_SEGMENT: u64 = 16;
/// Threads that read one channel. A server got no faster with more than four.
const READERS: usize = 4;
/// Threads that look up message texts.
const LOOKUPS: usize = 32;
/// Events that a reader of a channel takes at a time.
const BLOCK: usize = 4096;
/// Looking up texts slows the event log API down, so for this long the rows go first.
const ROWS_FIRST: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub enum Source {
    File(PathBuf),
    Channel {
        name: String,
        /// `None` for this computer.
        server: Option<Arc<Server>>,
        /// Only read events this recent.
        hours: Option<u32>,
    },
}

impl Source {
    pub fn name(&self) -> String {
        match self {
            Source::File(p) => p.display().to_string(),
            Source::Channel { name, server, hours } => {
                let mut text = name.clone();
                if let Some(server) = server {
                    text += &format!(" on {}", server.name);
                }
                if let Some(hours) = hours {
                    text += &format!(", last {hours} h");
                }
                text
            }
        }
    }

    pub fn local_channel(name: &str) -> Self {
        Source::Channel { name: name.to_owned(), server: None, hours: None }
    }
}

pub enum Msg {
    Segment(Segment),
    /// Fraction of the rows that were sent. At 1, only texts of messages are still missing.
    Progress(f32),
    /// The number of unreadable records and chunks, or why loading failed.
    Done(Result<usize, String>),
}

/// Loads everything from `source`. `wake` runs after each message.
pub fn load(source: &Source, cancel: &AtomicBool, tx: &Sender<Msg>, wake: &(dyn Fn() + Sync)) {
    let server = match source {
        Source::Channel { server, .. } => server.as_deref(),
        Source::File(_) => None,
    };
    let pool = |threads| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();
        pool.map_err(|e| format!("Cannot start worker threads: {e}"))
    };
    let run = || {
        // These threads mostly wait for Windows, so their number does not depend on the cores.
        pool(LOOKUPS)?.in_place_scope(|lookups| {
            let (start, templates) = (Instant::now(), Mutex::default());
            let out = Output { tx, wake, cancel, server, lookups, start, templates };
            let result = match source {
                Source::File(path) => {
                    // A pool of its own, so that filtering does not queue behind parsing. One core
                    // stays free for the window.
                    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
                    pool((cores - 1).max(1))?.install(|| load_file(path, &out))
                }
                Source::Channel { name, server, hours } => {
                    load_channel(name, server.as_ref(), *hours, &out)
                }
            };
            out.look_up_templates();
            let _ = tx.send(Msg::Progress(1.0));
            wake();
            result
        })
    };
    let result = run();
    let _ = tx.send(Msg::Done(result));
    wake();
}

/// Where the loaders deliver events.
pub struct Output<'a, 'scope> {
    tx: &'a Sender<Msg>,
    wake: &'scope (dyn Fn() + Sync),
    cancel: &'scope AtomicBool,
    server: Option<&'scope Server>,
    /// Runs the lookups of message texts, so that rows do not wait for them.
    lookups: &'a rayon::Scope<'scope>,
    start: Instant,
    /// The templates that came up so far, and those of them that still need a lookup.
    templates: Mutex<(HashSet<usize>, Vec<Arc<Template>>)>,
}

impl Output<'_, '_> {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Relaxed)
    }

    pub fn send(&self, builder: Builder, progress: f32) {
        let segment = builder.finish();
        {
            let (seen, waiting) = &mut *self.templates.lock().unwrap();
            let new = segment.templates.iter().filter(|t| !t.is_looked_up());
            waiting.extend(new.filter(|t| seen.insert(Arc::as_ptr(t) as usize)).cloned());
        }
        post(segment, progress, self.tx, self.wake);
        if self.start.elapsed() > ROWS_FIRST {
            self.look_up_templates();
        }
    }

    fn look_up_templates(&self) {
        let mut new = std::mem::take(&mut self.templates.lock().unwrap().1);
        let (server, cancel, wake) = (self.server, self.cancel, self.wake);
        new.sort_by(|a, b| a.provider().cmp(b.provider()));
        // Lookups in one provider wait for each other, so they share a task.
        for group in new.chunk_by(|a, b| a.provider() == b.provider()) {
            let group = group.to_vec();
            self.lookups.spawn(move |_| {
                for template in group {
                    if !cancel.load(Relaxed) {
                        template.look_up(server);
                        wake();
                    }
                }
            });
        }
    }
}

fn post(segment: Segment, progress: f32, tx: &Sender<Msg>, wake: &(dyn Fn() + Sync)) {
    if !segment.rows.is_empty() {
        let _ = tx.send(Msg::Segment(segment));
    }
    let _ = tx.send(Msg::Progress(progress));
    wake();
}

/// How often a live view asks for new events.
pub const WATCH_INTERVAL: Duration = Duration::from_secs(3);

/// Sends only the events that arrive from now on, until cancelled.
pub fn watch(source: &Source, cancel: &AtomicBool, tx: &Sender<Msg>, wake: &(dyn Fn() + Sync)) {
    let result = match source {
        Source::File(_) => Err("A file gets no new events.".to_owned()),
        Source::Channel { name, server, .. } => {
            watch_channel(name, server.as_ref(), cancel, tx, wake)
                .map_err(|code| explain(server.as_deref(), &format!("the {name} log"), code))
        }
    };
    let _ = tx.send(Msg::Done(result));
    wake();
}

fn watch_channel(
    name: &str,
    server: Option<&Arc<Server>>,
    cancel: &AtomicBool,
    tx: &Sender<Msg>,
    wake: &(dyn Fn() + Sync),
) -> winevt::Result<usize> {
    let remote = server.map(|s| &**s);
    let newest = winevt::next(&winevt::query(remote, name, None, false)?, 1)?.pop();
    // Stays `None` while the log is empty. Then every event is a new one.
    let mut last = newest.as_ref().map(winevt::bookmark).transpose()?;
    let (mut bad, mut failures) = (0, 0);
    loop {
        let wait = Instant::now();
        while wait.elapsed() < WATCH_INTERVAL {
            if cancel.load(Relaxed) {
                return Ok(bad);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        match read_after(name, server, &mut last, cancel, tx, wake) {
            Ok(n) => (bad, failures) = (bad + n, 0),
            // A short network problem loses nothing, because the bookmark stays in place.
            Err(_) if failures < 3 => failures += 1,
            Err(code) => return Err(code),
        }
    }
}

/// Sends the events after `last` and moves it along. Returns how many were unreadable.
fn read_after(
    name: &str,
    server: Option<&Arc<Server>>,
    last: &mut Option<winevt::Handle>,
    cancel: &AtomicBool,
    tx: &Sender<Msg>,
    wake: &(dyn Fn() + Sync),
) -> winevt::Result<usize> {
    let (mut batch, mut bad) = (64, 0);
    let mut query = winevt::query_after(server.map(|s| &**s), name, last.as_ref())?;
    while !cancel.load(Relaxed) {
        let events = match winevt::next(&query, batch) {
            Err(winevt::BATCH_TOO_LARGE) if batch > 1 => {
                batch = 1;
                query = winevt::query_after(server.map(|s| &**s), name, last.as_ref())?;
                continue;
            }
            events => events?,
        };
        let Some(newest) = events.last() else { break };
        *last = Some(winevt::bookmark(newest)?);
        let mut builder = Builder::new(server.cloned());
        events.iter().for_each(|e| add_event(&mut builder, e));
        bad += builder.bad;
        let segment = builder.finish();
        for template in &segment.templates {
            template.look_up(server.map(|s| &**s));
        }
        post(segment, 0.0, tx, wake);
    }
    Ok(bad)
}

/// Opens a log file and counts its chunks.
pub fn open_evtx(path: &Path) -> Result<(File, u64), String> {
    let read = || -> io::Result<(File, u64, [u8; 8])> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut magic = [0; 8];
        read_at(&file, 0, &mut magic)?;
        Ok((file, len, magic))
    };
    let (file, len, magic) = read().map_err(|e| {
        let hint = match e.kind() {
            io::ErrorKind::PermissionDenied => " Run Evtxpress as administrator, or copy the file.",
            _ => "",
        };
        format!("Cannot open {}: {e}.{hint}", path.display())
    })?;
    if &magic != b"ElfFile\0" {
        return Err(format!("{} is not an .evtx event log.", path.display()));
    }
    Ok((file, len.saturating_sub(HEADER).div_ceil(CHUNK)))
}

/// Fills `buf` from `offset`. Returns how much the file had.
pub fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match file.seek_read(&mut buf[done..], offset + done as u64)? {
            0 => break,
            n => done += n,
        }
    }
    Ok(done)
}

/// Calls `f(record_id, xml)` for each record of a chunk until it returns false.
/// Returns how many errors it met.
fn read_chunk(file: &File, chunk: u64, f: impl FnMut(u64, &str) -> bool) -> usize {
    // A file that was cut off ends in a partial chunk. Zeros read as free space.
    let mut data = vec![0; CHUNK as usize];
    if read_at(file, HEADER + chunk * CHUNK, &mut data).is_err() {
        return 1;
    }
    if data[..8].iter().all(|&b| b == 0) {
        return 0; // never used
    }
    match EvtxChunkData::new(data, false) {
        Ok(mut data) => read_records(&mut data, f),
        Err(_) => 1,
    }
}

/// The same for a chunk in memory.
pub fn read_records(data: &mut EvtxChunkData, mut f: impl FnMut(u64, &str) -> bool) -> usize {
    let Ok(mut records) = data.parse(Arc::new(ParserSettings::new().indent(false))) else {
        return 1;
    };
    let mut bad = 0;
    for record in records.iter() {
        match record.and_then(|r| r.into_xml()) {
            Ok(r) => {
                if !f(r.event_record_id, &r.data) {
                    break;
                }
            }
            Err(_) => bad += 1,
        }
    }
    bad
}

fn load_file(path: &Path, out: &Output) -> Result<usize, String> {
    let (file, chunks) = open_evtx(path)?;
    let (done, bad) = (AtomicU64::new(0), AtomicU64::new(0));
    (0..chunks.div_ceil(CHUNKS_PER_SEGMENT)).into_par_iter().for_each(|group| {
        if out.cancelled() {
            return;
        }
        let first = group * CHUNKS_PER_SEGMENT;
        let last = (first + CHUNKS_PER_SEGMENT).min(chunks);
        let mut builder = Builder::new(None);
        let mut errors = 0;
        for chunk in first..last {
            errors += read_chunk(&file, chunk, |_, xml| {
                builder.push(xml, chunk as u32);
                true
            });
        }
        bad.fetch_add((errors + builder.bad) as u64, Relaxed);
        let done = done.fetch_add(last - first, Relaxed) + last - first;
        out.send(builder, done as f32 / chunks as f32);
    });
    Ok(bad.into_inner() as usize)
}

pub const NEEDS_ADMIN: &str = " needs administrator rights.";

/// Explains an error of the event log API in terms of what to do about it.
pub fn explain(server: Option<&Server>, what: &str, code: u32) -> String {
    let text = winevt::error_text(code);
    match (server, code) {
        (None, winevt::ACCESS_DENIED) => format!("Reading {what}{NEEDS_ADMIN}"),
        (None, _) => format!("Cannot read {what}: {text}"),
        (Some(s), winevt::ACCESS_DENIED | 1326) => format!(
            "{} refused access to {what}. The account must be in the server's Event Log Readers \
             group, or an administrator. If you entered a password, check it.",
            s.name
        ),
        (Some(s), winevt::SERVER_UNAVAILABLE) => format!(
            "Cannot reach the event log service on {}. Check the name and the VPN. The server's \
             firewall must allow its \"Remote Event Log Management\" rules.",
            s.name
        ),
        (Some(s), 1825) => format!(
            "{} did not accept your sign-in. If it is not in a domain, use another account: \
             {}\\user.",
            s.name,
            s.name.split('.').next().unwrap_or("").to_uppercase()
        ),
        (Some(s), _) => format!("Cannot read {what} on {}: {text}", s.name),
    }
}

fn add_event(builder: &mut Builder, event: &winevt::Handle) {
    match winevt::render_xml(event) {
        Ok(xml) => builder.push(&xml, 0),
        Err(_) => builder.bad += 1,
    }
}

fn load_channel(
    name: &str,
    server: Option<&Arc<Server>>,
    hours: Option<u32>,
    out: &Output,
) -> Result<usize, String> {
    let remote = server.map(|s| &**s);
    let fail = |code| explain(remote, &format!("the {name} log"), code);
    let after = hours.map(|h| Timestamp::from_second(Timestamp::now().as_second() - h as i64 * 3600));
    let after = after.and_then(|t| t.ok());
    let builder = || {
        let mut builder = Builder::new(server.cloned());
        builder.after = after.map_or(i64::MIN, |t| t.as_microsecond());
        builder
    };
    // With this, the computer that holds the log leaves old events out, so they never travel.
    let xpath = after.map(|t| format!("*[System[TimeCreated[@SystemTime >= '{t}']]]"));
    let xpath = xpath.as_deref();

    let (newest, start, sent, mut bad, file) = std::thread::scope(|scope| {
        let file = scope.spawn(|| raw::open(remote, name));
        let newest = newest_events(remote, name)?;
        let mut first = builder();
        let mut start = None;
        for (i, event) in newest.iter().enumerate() {
            let skipped = first.skipped;
            add_event(&mut first, event);
            if first.skipped == skipped {
                start.get_or_insert(i);
            }
        }
        let (sent, bad) = (newest.len() - first.skipped, first.bad);
        out.send(first, 0.0);
        Ok((newest, start, sent, bad, file.join().unwrap()))
    })
    .map_err(fail)?;
    let Some(last) = newest.last() else { return Ok(0) };

    if let Some(file) = file
        && let Ok(before) = winevt::record_number(last)
        && let Some((missing, errors)) = file.read(before, &builder, out)
    {
        bad += errors;
        for numbers in missing {
            bad += read_numbers(name, remote, xpath, numbers, &builder, out).map_err(fail)?;
        }
        return Ok(bad);
    }
    // All readers count from the newest event that is recent enough, so new events do not shift
    // their positions.
    let start = match start {
        Some(i) => winevt::bookmark(&newest[i]),
        None => match winevt::query(remote, name, xpath, false).and_then(|q| winevt::next(&q, 1)) {
            Ok(events) if events.is_empty() => return Ok(bad),
            events => events.and_then(|e| winevt::bookmark(&e[0])),
        },
    };
    let start = start.map_err(fail)?;
    Ok(bad + read_channel(name, remote, xpath, (&start, sent), &builder, out).map_err(fail)?)
}

/// The 64 newest events, or fewer if they are large.
fn newest_events(server: Option<&Server>, name: &str) -> winevt::Result<Vec<winevt::Handle>> {
    let mut batch = 64;
    loop {
        match winevt::next(&winevt::query(server, name, None, false)?, batch) {
            Err(winevt::BATCH_TOO_LARGE) if batch > 1 => batch /= 4,
            events => return events,
        }
    }
}

/// Sends the events with these record numbers.
fn read_numbers(
    name: &str,
    server: Option<&Server>,
    xpath: Option<&str>,
    numbers: Range<u64>,
    builder: &(dyn Fn() -> Builder + Sync),
    out: &Output,
) -> winevt::Result<usize> {
    let query = winevt::query(server, name, xpath, false)?;
    let (mut batch, mut bad, mut end) = (64, 0, numbers.end);
    winevt::seek_near(&query, &winevt::bookmark_at(name, end)?)?;
    while end > numbers.start && !out.cancelled() {
        let events = match winevt::next(&query, batch) {
            Err(winevt::BATCH_TOO_LARGE) if batch > 1 => {
                batch /= 4;
                winevt::seek_near(&query, &winevt::bookmark_at(name, end)?)?;
                continue;
            }
            events => events?,
        };
        if events.is_empty() {
            break;
        }
        let mut found = builder();
        for event in &events {
            let number = winevt::record_number(event)?;
            if numbers.contains(&number) && number < end {
                add_event(&mut found, event);
            }
            end = end.min(number);
        }
        bad += found.bad;
        out.send(found, 0.99);
    }
    Ok(bad)
}

/// Sends the events through the API, from the `sent`th after `start` on.
fn read_channel(
    name: &str,
    server: Option<&Server>,
    xpath: Option<&str>,
    (start, sent): (&winevt::Handle, usize),
    builder: &(dyn Fn() -> Builder + Sync),
    out: &Output,
) -> winevt::Result<usize> {
    let (total, read, bad) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let (next_block, end) = (AtomicU64::new(0), AtomicBool::new(false));

    let read_blocks = || -> winevt::Result<()> {
        let query = winevt::query(server, name, xpath, false)?;
        // Larger batches mean fewer round trips to a server, but the first rows should be quick.
        let (mut batch, max_batch) = (64, if server.is_some() { 256 } else { 64 });
        while !end.load(Relaxed) {
            let mut at = sent + next_block.fetch_add(1, Relaxed) as usize * BLOCK;
            let block_end = at + BLOCK;
            let mut found = winevt::seek(&query, start, at)?;
            while found && at < block_end && !out.cancelled() {
                let events = match winevt::next(&query, batch.min(block_end - at)) {
                    Err(winevt::BATCH_TOO_LARGE) if batch > 1 => {
                        batch /= 4;
                        found = winevt::seek(&query, start, at)?;
                        continue;
                    }
                    events => events?,
                };
                found = !events.is_empty();
                at += events.len();
                batch = if batch == 64 { max_batch } else { batch };
                let mut builder = builder();
                events.iter().for_each(|e| add_event(&mut builder, e));
                bad.fetch_add(builder.bad as u64, Relaxed);
                let read = read.fetch_add(events.len() as u64, Relaxed) + events.len() as u64;
                let progress = match total.load(Relaxed) {
                    0 => 0.0,
                    total => (read as f32 / total as f32).min(0.99),
                };
                out.send(builder, progress);
            }
            if !found || out.cancelled() {
                end.store(true, Relaxed);
            }
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        // A busy server can take seconds to answer this, so the events do not wait for it.
        scope.spawn(|| total.store(winevt::record_count(server, name).unwrap_or(0), Relaxed));
        let readers: Vec<_> = (0..READERS)
            .map(|_| scope.spawn(|| read_blocks().inspect_err(|_| end.store(true, Relaxed))))
            .collect();
        readers.into_iter().map(|r| r.join().unwrap()).collect::<winevt::Result<()>>()
    })?;
    Ok(bad.into_inner() as usize)
}

/// What the detail pane loads on demand for the selected event.
pub struct Detail {
    pub xml: String,
    /// The message as Windows renders it. `None` if the provider is not installed here.
    pub message: Option<String>,
}

pub fn detail(source: &Source, chunk: u32, record_id: u64, provider: &str) -> Detail {
    let (path, server) = match source {
        Source::File(p) => (p.display().to_string(), None),
        Source::Channel { name, server, .. } => (name.clone(), server.as_deref()),
    };
    let is_file = matches!(source, Source::File(_));
    let xpath = format!("*[System[EventRecordID={record_id}]]");
    let event = winevt::query(server, &path, Some(&xpath), is_file)
        .and_then(|q| winevt::next(&q, 1))
        .map(|mut events| events.pop());
    let mut xml = None;
    if let Source::File(path) = source
        && let Ok((file, _)) = open_evtx(path)
    {
        // Windows refuses some damaged files, so the file's XML comes from our own parser.
        read_chunk(&file, chunk as u64, |id, text| {
            if id == record_id {
                xml = Some(text.to_owned());
            }
            xml.is_none()
        });
    }
    let (message, rendered) = match &event {
        Ok(Some(e)) => (winevt::format_event(server, e, provider), winevt::render_xml(e).ok()),
        _ => (None, None),
    };
    let xml = match xml.or(rendered) {
        Some(x) => indent_xml(&x),
        None => match event {
            Err(code) => format!("Cannot read this event: {}", winevt::error_text(code)),
            Ok(_) => "This event is no longer in the log.".to_owned(),
        },
    };
    Detail { xml, message }
}

/// One element per line. Text content stays as it is.
fn indent_xml(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() * 5 / 4);
    let mut depth = 0usize;
    for (i, line) in xml.trim().split("><").enumerate() {
        let closing = line.starts_with('/');
        if i > 0 {
            out.push_str(">\n");
            depth = depth.saturating_sub(closing as usize);
            out.extend(std::iter::repeat_n("  ", depth));
            out.push('<');
        }
        out.push_str(line);
        let self_closing = line.ends_with('/') || line.ends_with("/>") || line.contains("?>");
        if !closing && !self_closing && !line.contains("</") {
            depth += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indents_xml() {
        let xml = "<a><b x='1'/><c>text</c><d><e></e></d></a>";
        let want = "<a>\n  <b x='1'/>\n  <c>text</c>\n  <d>\n    <e>\n    </e>\n  </d>\n</a>";
        assert_eq!(indent_xml(xml), want);
    }

    fn load_all(source: &Source) -> (Vec<Segment>, Result<usize, String>) {
        let (tx, rx) = std::sync::mpsc::channel();
        load(source, &AtomicBool::new(false), &tx, &|| {});
        let (mut segments, mut result) = (Vec::new(), Ok(0));
        for msg in rx.try_iter() {
            match msg {
                Msg::Segment(s) => segments.push(s),
                Msg::Done(r) => result = r,
                Msg::Progress(_) => {}
            }
        }
        (segments, result)
    }

    #[test]
    fn rejects_files_that_are_not_logs() {
        let path = std::env::temp_dir().join(format!("evtxpress-{}.evtx", std::process::id()));
        std::fs::write(&path, "hello, not a log").unwrap();
        let (segments, result) = load_all(&Source::File(path.clone()));
        std::fs::remove_file(path).unwrap();
        assert!(segments.is_empty() && result.unwrap_err().contains("not an .evtx"));
    }

    fn chosen_source() -> Source {
        let name = std::env::var("EVTXPRESS_LOG").expect("set EVTXPRESS_LOG");
        let var = |name| std::env::var(name).unwrap_or_default();
        match (name.ends_with(".evtx"), var("EVTXPRESS_SERVER")) {
            (true, _) => Source::File(name.into()),
            (_, server) if server.is_empty() => Source::local_channel(&name),
            (_, server) => {
                let (user, password) = (var("EVTXPRESS_USER"), var("EVTXPRESS_PASSWORD"));
                let server = Server::connect(&server, &user, &password).unwrap();
                if var("EVTXPRESS_API").is_empty() {
                    let start = Instant::now();
                    server.open_share(&user, &password);
                    println!("admin share: {:.2?}", start.elapsed());
                }
                let server = Some(Arc::new(server));
                Source::Channel { name, server, hours: var("EVTXPRESS_HOURS").parse().ok() }
            }
        }
    }

    /// Run by hand like `measure`. Watches a log for 25 seconds.
    #[test]
    #[ignore]
    fn watches() {
        let (source, cancel) = (chosen_source(), AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let start = jiff::Timestamp::now().as_microsecond();
        std::thread::scope(|scope| {
            scope.spawn(|| watch(&source, &cancel, &tx, &|| {}));
            std::thread::sleep(Duration::from_secs(25));
            cancel.store(true, Relaxed);
        });
        let mut ids = Vec::new();
        for msg in rx.try_iter() {
            match msg {
                Msg::Segment(s) => {
                    for (i, row) in s.rows.iter().enumerate() {
                        let late = (row.time - start) as f32 / 1e6;
                        println!("{late:.1} s: {} {}", row.id, s.text(i, crate::event::Field::Provider));
                        ids.push(row.record_id);
                    }
                }
                Msg::Done(result) => println!("done: {result:?}"),
                Msg::Progress(_) => {}
            }
        }
        println!("{} new events", ids.len());
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "out of order or repeated");
    }

    /// Run by hand: EVTXPRESS_LOG=<file or channel> cargo test --release -- --ignored --nocapture
    /// For a server, also set EVTXPRESS_SERVER, EVTXPRESS_USER, EVTXPRESS_PASSWORD and
    /// EVTXPRESS_HOURS.
    #[test]
    #[ignore]
    fn measure() {
        let source = chosen_source();
        if let Source::Channel { server, .. } = &source {
            let start = Instant::now();
            let logs = crate::list_channels(server.as_deref()).unwrap().len();
            println!("{logs} logs listed in {:.2?}", start.elapsed());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let start = Instant::now();
        let loader = source.clone();
        std::thread::spawn(move || load(&loader, &AtomicBool::new(false), &tx, &|| {}));
        let (mut segments, mut result, mut first) = (Vec::new(), Ok(0), None);
        let mut last = start.elapsed();
        for msg in rx {
            match msg {
                Msg::Segment(s) => {
                    first.get_or_insert_with(|| start.elapsed());
                    last = start.elapsed();
                    segments.push(s);
                }
                Msg::Done(r) => result = r,
                Msg::Progress(_) => {}
            }
        }
        let loaded = start.elapsed();
        println!("first rows after {first:.2?}, last rows after {last:.2?}");
        let rows: usize = segments.iter().map(|s| s.rows.len()).sum();
        if matches!(source, Source::Channel { .. }) {
            let ids = segments.iter().flat_map(|s| s.rows.iter().map(|r| r.record_id));
            let ids: std::collections::HashSet<_> = ids.collect();
            let (low, high) = (ids.iter().min().unwrap(), ids.iter().max().unwrap());
            println!("{} distinct record IDs, spanning {}", ids.len(), high - low + 1);
        }
        let memory: usize = segments.iter().map(Segment::memory).sum();
        println!("{rows} events with messages in {loaded:.2?}, {} MB, bad: {result:?}", memory >> 20);

        for text in ["error", "\"zzzz not there\""] {
            let query = crate::query::Query::parse(text).unwrap();
            let start = Instant::now();
            let hits: usize = segments.par_iter().map(|s| query.filter(s).len()).sum();
            println!("search {text}: {hits} hits in {:.2?}", start.elapsed());
        }

        for f in crate::filters::BUILT_IN {
            let query = crate::query::Query::parse(f.query).unwrap();
            let mut ids = std::collections::BTreeMap::new();
            for s in &segments {
                for row in query.filter(s) {
                    *ids.entry(s.rows[row as usize].id).or_insert(0) += 1;
                }
            }
            println!("filter {}: {ids:?}", f.name);
        }

        // How often does our template rendering equal what Windows prints?
        let (mut same, mut no_template, mut different) = (0, 0, 0);
        let mut seen = std::collections::HashSet::new();
        let step = (rows / 300).max(1);
        let all = segments.iter().flat_map(|s| (0..s.rows.len()).map(move |i| (s, i)));
        for (s, i) in all.step_by(step) {
            let row = &s.rows[i];
            let provider = s.text(i, crate::event::Field::Provider);
            let Some(theirs) = detail(&source, row.chunk, row.record_id, provider).message else {
                continue;
            };
            let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            let ours = s.message(i);
            if !s.has_template(i) {
                no_template += 1;
            } else if squash(&ours) == squash(&theirs) {
                same += 1;
                continue;
            } else {
                different += 1;
            }
            if seen.insert((provider.to_owned(), row.id)) {
                let cut = |s: &str| squash(s).chars().take(160).collect::<String>();
                println!("{provider} {}\n  ours   {}\n  theirs {}", row.id, cut(&ours), cut(&theirs));
            }
        }
        println!("messages: {same} same, {different} different, {no_template} without template");
    }
}
