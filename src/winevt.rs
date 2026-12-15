//! Thin safe wrappers over the Windows Event Log API. All `unsafe` lives here.

use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, GetLastError, LocalFree,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::LookupAccountSidW;
use windows_sys::Win32::System::EventLog::*;

pub const ACCESS_DENIED: u32 = 5;
/// EvtNext returns this when a batch of large events does not fit its internal buffer.
pub const BATCH_TOO_LARGE: u32 = 1734;

pub type Result<T> = std::result::Result<T, u32>;

/// An owned EVT_HANDLE. The API allows use from any thread.
pub struct Handle(EVT_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { EvtClose(self.0) };
    }
}

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

fn handle(h: EVT_HANDLE) -> Result<Handle> {
    if h == 0 { Err(last_error()) } else { Ok(Handle(h)) }
}

fn check(ok: i32) -> Result<()> {
    if ok == 0 { Err(last_error()) } else { Ok(()) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Text up to the first NUL.
fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Calls `f(size, buffer, &mut used)` (sizes in UTF-16 units), growing the buffer as asked.
fn read_wide(mut f: impl FnMut(u32, *mut u16, *mut u32) -> i32) -> Result<String> {
    let mut buf = vec![0u16; 2048];
    loop {
        let mut used = 0;
        match check(f(buf.len() as u32, buf.as_mut_ptr(), &mut used)) {
            Ok(()) => return Ok(from_wide(&buf)),
            Err(ERROR_INSUFFICIENT_BUFFER) if used as usize > buf.len() => {
                buf.resize(used as usize, 0)
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn error_text(code: u32) -> String {
    std::io::Error::from_raw_os_error(code as i32).to_string()
}

/// Opens a query over a live channel or an .evtx file, newest event first.
pub fn query(path: &str, xpath: Option<&str>, is_file: bool) -> Result<Handle> {
    let path = wide(path);
    let xpath = xpath.map(wide);
    let source = if is_file { EvtQueryFilePath } else { EvtQueryChannelPath };
    handle(unsafe {
        EvtQuery(
            0,
            path.as_ptr(),
            xpath.as_ref().map_or(null(), |x| x.as_ptr()),
            source | EvtQueryReverseDirection,
        )
    })
}

/// The next `batch` events at most. Empty at the end of the result set.
pub fn next(query: &Handle, batch: usize) -> Result<Vec<Handle>> {
    let mut raw = vec![0isize; batch];
    let mut got = 0;
    let ok = unsafe { EvtNext(query.0, batch as u32, raw.as_mut_ptr(), 5000, 0, &mut got) };
    match check(ok) {
        Ok(()) => Ok(raw[..got as usize].iter().map(|&h| Handle(h)).collect()),
        Err(ERROR_NO_MORE_ITEMS) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Moves the cursor to the `n`th event of the result set.
pub fn seek(query: &Handle, n: i64) -> Result<()> {
    check(unsafe { EvtSeek(query.0, n, 0, 0, EvtSeekRelativeToFirst | EvtSeekStrict) })
}

pub fn render_xml(event: &Handle) -> Result<String> {
    read_wide(|size, buf, used| unsafe {
        let mut props = 0;
        // This call counts bytes, the others count characters.
        let ok = EvtRender(0, event.0, EvtRenderEventXml, size * 2, buf.cast(), used, &mut props);
        *used = (*used).div_ceil(2);
        ok
    })
}

pub fn channels() -> Vec<String> {
    let Ok(list) = handle(unsafe { EvtOpenChannelEnum(0, 0) }) else {
        return Vec::new();
    };
    std::iter::from_fn(|| {
        read_wide(|size, buf, used| unsafe { EvtNextChannelPath(list.0, size, buf, used) }).ok()
    })
    .collect()
}

pub fn record_count(channel: &str) -> Result<u64> {
    let path = wide(channel);
    let log = handle(unsafe { EvtOpenLog(0, path.as_ptr(), EvtOpenChannelPath) })?;
    let mut value = EVT_VARIANT::default();
    let mut used = 0;
    let size = size_of::<EVT_VARIANT>() as u32;
    check(unsafe { EvtGetLogInfo(log.0, EvtLogNumberOfLogRecords, size, &mut value, &mut used) })?;
    Ok(unsafe { value.Anonymous.UInt64Val })
}

/// A provider's metadata plus the message IDs of its manifest events.
struct Provider {
    meta: Handle,
    message_ids: HashMap<(u32, u32), u32>,
}

impl Provider {
    fn open(name: &str) -> Option<Self> {
        let wname = wide(name);
        let meta =
            handle(unsafe { EvtOpenPublisherMetadata(0, wname.as_ptr(), null(), 0, 0) }).ok()?;
        let mut message_ids = HashMap::new();
        if let Ok(events) = handle(unsafe { EvtOpenEventMetadataEnum(meta.0, 0) }) {
            while let Ok(event) = handle(unsafe { EvtNextEventMetadata(events.0, 0) }) {
                let get = |property| {
                    let mut value = EVT_VARIANT::default();
                    let mut used = 0;
                    let size = size_of::<EVT_VARIANT>() as u32;
                    check(unsafe {
                        EvtGetEventMetadataProperty(
                            event.0, property, 0, size, &mut value, &mut used,
                        )
                    })
                    .ok()
                    .map(|()| unsafe { value.Anonymous.UInt32Val })
                };
                if let (Some(id), Some(version), Some(message)) = (
                    get(EventMetadataEventID),
                    get(EventMetadataEventVersion),
                    get(EventMetadataEventMessageID),
                ) && message != u32::MAX
                {
                    message_ids.insert((id, version), message);
                }
            }
        }
        Some(Self { meta, message_ids })
    }

    /// The raw template, with `%1` style placeholders.
    fn template(&self, id: u32, version: u32, qualifiers: u32) -> Option<String> {
        // Classic providers have no manifest. Their message ID is the full 32-bit event ID.
        let message = match self.message_ids.get(&(id, version)) {
            Some(&m) => m,
            None => qualifiers << 16 | id,
        };
        read_wide(|size, buf, used| unsafe {
            EvtFormatMessage(
                self.meta.0, 0, message, 0, null(), EvtFormatMessageId, size, buf, used,
            )
        })
        .ok()
    }
}

static PROVIDERS: Mutex<Option<HashMap<String, Option<Arc<Provider>>>>> = Mutex::new(None);

fn provider(name: &str) -> Option<Arc<Provider>> {
    let mut lock = PROVIDERS.lock().unwrap();
    let cache = lock.get_or_insert_default();
    if let Some(p) = cache.get(name) {
        return p.clone();
    }
    let p = Provider::open(name).map(Arc::new);
    cache.insert(name.to_owned(), p.clone());
    p
}

type TemplateKey = (String, u32, u32, u32);
static TEMPLATES: Mutex<Option<HashMap<TemplateKey, Option<Arc<str>>>>> = Mutex::new(None);

/// The message template of an event, if this machine has the provider installed.
pub fn template(name: &str, id: u32, version: u32, qualifiers: u32) -> Option<Arc<str>> {
    let key = (name.to_owned(), id, version, qualifiers);
    if let Some(t) = TEMPLATES.lock().unwrap().get_or_insert_default().get(&key) {
        return t.clone();
    }
    let t: Option<Arc<str>> = provider(name)
        .and_then(|p| p.template(id, version, qualifiers))
        .map(Into::into);
    TEMPLATES.lock().unwrap().get_or_insert_default().insert(key, t.clone());
    t
}

/// The message exactly as Event Viewer shows it.
pub fn format_event(event: &Handle, provider_name: &str) -> Option<String> {
    let p = provider(provider_name)?;
    read_wide(|size, buf, used| unsafe {
        EvtFormatMessage(
            p.meta.0, event.0, 0, 0, null(), EvtFormatMessageEvent, size, buf, used,
        )
    })
    .ok()
    // Windows puts invisible direction marks around dates.
    .map(|text| text.replace(['\u{200e}', '\u{200f}'], ""))
}

static ACCOUNTS: Mutex<Option<HashMap<String, Arc<str>>>> = Mutex::new(None);

/// `DOMAIN\user` for a SID, or the SID itself if Windows cannot resolve it.
pub fn account_name(sid: &str) -> Arc<str> {
    if let Some(name) = ACCOUNTS.lock().unwrap().get_or_insert_default().get(sid) {
        return name.clone();
    }
    let name: Arc<str> = lookup_sid(sid).unwrap_or_else(|| sid.to_owned()).into();
    ACCOUNTS.lock().unwrap().get_or_insert_default().insert(sid.to_owned(), name.clone());
    name
}

fn lookup_sid(sid: &str) -> Option<String> {
    let text = wide(sid);
    let mut psid = null_mut();
    let (mut name, mut domain) = ([0u16; 257], [0u16; 257]);
    let (mut name_len, mut domain_len, mut kind) = (257, 257, 0);
    unsafe {
        check(ConvertStringSidToSidW(text.as_ptr(), &mut psid)).ok()?;
        let ok = LookupAccountSidW(
            null(),
            psid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        );
        LocalFree(psid);
        check(ok).ok()?;
    }
    let (name, domain) = (from_wide(&name), from_wide(&domain));
    Some(if domain.is_empty() { name } else { format!("{domain}\\{name}") })
}
