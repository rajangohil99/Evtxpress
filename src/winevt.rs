//! Thin safe wrappers over the Windows Event Log API. All `unsafe` lives here.

use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_NOT_FOUND, GetLastError, LocalFree,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::LookupAccountSidW;
use windows_sys::Win32::System::EventLog::*;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub const ACCESS_DENIED: u32 = 5;
pub const SERVER_UNAVAILABLE: u32 = 1722;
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

/// Starts this program again with administrator rights. False if the user said no.
pub fn run_as_admin(args: &[&str]) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let args: Vec<_> = args.iter().map(|a| quote_arg(a)).collect();
    let [verb, exe, args] = ["runas", &exe.to_string_lossy(), &args.join(" ")].map(wide);
    let (none, show) = (null(), SW_SHOWNORMAL);
    let result = unsafe {
        ShellExecuteW(null_mut(), verb.as_ptr(), exe.as_ptr(), args.as_ptr(), none, show)
    };
    // Documented as: anything above 32 is success.
    result as usize > 32
}

/// Quotes an argument the way that programs on Windows take it apart.
fn quote_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '"' {
            // Backslashes are only special in front of a quote.
            out.extend(std::iter::repeat_n('\\', slashes + 1));
        }
        slashes = if c == '\\' { slashes + 1 } else { 0 };
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', slashes));
    out.push('"');
    out
}

/// A signed-in connection to another computer's event logs.
pub struct Server {
    pub name: String,
    session: Handle,
    cache: Cache,
}

impl Server {
    /// `user` is `DOMAIN\user`, `user@domain` or a local account of the server. Empty means the
    /// account that runs this program. Windows connects on first use, so wrong details show
    /// up as errors of later calls.
    pub fn connect(name: &str, user: &str, password: &str) -> Result<Self> {
        let (domain, account) = user.split_once('\\').unwrap_or(("", user));
        let domain = if domain == "." { "" } else { domain };
        let [mut server, mut account_w, mut domain_w, mut password_w] =
            [name, account, domain, password].map(wide);
        let ptr = |text: &str, buf: &mut Vec<u16>| {
            if text.is_empty() { null_mut() } else { buf.as_mut_ptr() }
        };
        let login = EVT_RPC_LOGIN {
            Server: server.as_mut_ptr(),
            User: ptr(account, &mut account_w),
            Domain: ptr(domain, &mut domain_w),
            Password: ptr(account, &mut password_w),
            Flags: EvtRpcLoginAuthNegotiate,
        };
        let login = (&raw const login).cast();
        let session = handle(unsafe { EvtOpenSession(EvtRpcLogin, login, 0, 0) })?;
        Ok(Self { name: name.to_owned(), session, cache: Cache::default() })
    }
}

/// The session handle of a server, or 0 for this computer.
fn session(server: Option<&Server>) -> EVT_HANDLE {
    server.map_or(0, |s| s.session.0)
}

/// Opens a query over a live channel or an .evtx file, newest event first.
pub fn query(
    server: Option<&Server>,
    path: &str,
    xpath: Option<&str>,
    is_file: bool,
) -> Result<Handle> {
    let path = wide(path);
    let xpath = xpath.map(wide);
    let source = if is_file { EvtQueryFilePath } else { EvtQueryChannelPath };
    handle(unsafe {
        EvtQuery(
            session(server),
            path.as_ptr(),
            xpath.as_ref().map_or(null(), |x| x.as_ptr()),
            source | EvtQueryReverseDirection,
        )
    })
}

/// Moves the cursor to the `n`th event after the bookmarked one. False if there is none.
pub fn seek(query: &Handle, bookmark: &Handle, n: usize) -> Result<bool> {
    let flags = EvtSeekRelativeToBookmark | EvtSeekStrict;
    match check(unsafe { EvtSeek(query.0, n as i64, bookmark.0, 0, flags) }) {
        Ok(()) => Ok(true),
        Err(ERROR_NOT_FOUND) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Remembers where in its log `event` is.
pub fn bookmark(event: &Handle) -> Result<Handle> {
    let bookmark = handle(unsafe { EvtCreateBookmark(null()) })?;
    check(unsafe { EvtUpdateBookmark(bookmark.0, event.0) })?;
    Ok(bookmark)
}

/// Opens a query over the events after `bookmark`, oldest first. No bookmark means all events.
pub fn query_after(
    server: Option<&Server>,
    channel: &str,
    bookmark: Option<&Handle>,
) -> Result<Handle> {
    let path = wide(channel);
    let query = handle(unsafe {
        EvtQuery(session(server), path.as_ptr(), null(), EvtQueryChannelPath)
    })?;
    if let Some(bookmark) = bookmark {
        check(unsafe { EvtSeek(query.0, 1, bookmark.0, 0, EvtSeekRelativeToBookmark) })?;
    }
    Ok(query)
}

/// The next `batch` events at most. Empty at the end of the result set.
pub fn next(query: &Handle, batch: usize) -> Result<Vec<Handle>> {
    let mut raw = vec![0isize; batch];
    let mut got = 0;
    let ok = unsafe { EvtNext(query.0, batch as u32, raw.as_mut_ptr(), 30_000, 0, &mut got) };
    match check(ok) {
        Ok(()) => Ok(raw[..got as usize].iter().map(|&h| Handle(h)).collect()),
        Err(ERROR_NO_MORE_ITEMS) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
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

pub fn channels(server: Option<&Server>) -> Result<Vec<String>> {
    let list = handle(unsafe { EvtOpenChannelEnum(session(server), 0) })?;
    let names = std::iter::from_fn(|| {
        read_wide(|size, buf, used| unsafe { EvtNextChannelPath(list.0, size, buf, used) }).ok()
    });
    Ok(names.collect())
}

pub fn record_count(server: Option<&Server>, channel: &str) -> Result<u64> {
    let path = wide(channel);
    let log = handle(unsafe { EvtOpenLog(session(server), path.as_ptr(), EvtOpenChannelPath) })?;
    let mut value = EVT_VARIANT::default();
    let mut used = 0;
    let size = size_of::<EVT_VARIANT>() as u32;
    check(unsafe { EvtGetLogInfo(log.0, EvtLogNumberOfLogRecords, size, &mut value, &mut used) })?;
    Ok(unsafe { value.Anonymous.UInt64Val })
}

/// A provider's metadata plus the message IDs of its manifest events.
struct Provider {
    meta: Handle,
    /// Filled on first use. Over the network this takes seconds for a large provider.
    message_ids: OnceLock<HashMap<(u32, u32), u32>>,
}

impl Provider {
    fn open(server: Option<&Server>, name: &str) -> Option<Self> {
        let name = wide(name);
        let meta = unsafe {
            EvtOpenPublisherMetadata(session(server), name.as_ptr(), null(), 0, 0)
        };
        Some(Self { meta: handle(meta).ok()?, message_ids: OnceLock::new() })
    }

    fn read_message_ids(&self) -> HashMap<(u32, u32), u32> {
        let mut message_ids = HashMap::new();
        let Ok(events) = handle(unsafe { EvtOpenEventMetadataEnum(self.meta.0, 0) }) else {
            return message_ids;
        };
        while let Ok(event) = handle(unsafe { EvtNextEventMetadata(events.0, 0) }) {
            let get = |property| {
                let mut value = EVT_VARIANT::default();
                let mut used = 0;
                let size = size_of::<EVT_VARIANT>() as u32;
                check(unsafe {
                    EvtGetEventMetadataProperty(event.0, property, 0, size, &mut value, &mut used)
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
        message_ids
    }

    fn message(&self, message_id: u32) -> Option<String> {
        read_wide(|size, buf, used| unsafe {
            EvtFormatMessage(
                self.meta.0, 0, message_id, 0, null(), EvtFormatMessageId, size, buf, used,
            )
        })
        .ok()
    }

    /// The raw template, with `%1` style placeholders.
    fn template(&self, remote: bool, id: u32, version: u32, qualifiers: u32) -> Option<String> {
        // Classic events have no manifest. Their message ID is the full 32-bit event ID.
        let classic = qualifiers << 16 | id;
        if remote && qualifiers != 0 && let Some(text) = self.message(classic) {
            return Some(text); // spares reading the manifest over the network
        }
        let ids = self.message_ids.get_or_init(|| self.read_message_ids());
        self.message(ids.get(&(id, version)).copied().unwrap_or(classic))
    }

    fn format_event(&self, event: &Handle) -> Option<String> {
        let text = read_wide(|size, buf, used| unsafe {
            EvtFormatMessage(
                self.meta.0, event.0, 0, 0, null(), EvtFormatMessageEvent, size, buf, used,
            )
        });
        // Windows puts invisible direction marks around dates.
        text.ok().map(|text| text.replace(['\u{200e}', '\u{200f}'], ""))
    }
}

type TemplateKey = (String, u32, u32, u32);

/// What one computer knows about event providers.
#[derive(Default)]
struct Cache {
    providers: Mutex<HashMap<String, Option<Arc<Provider>>>>,
    templates: Mutex<HashMap<TemplateKey, Option<Arc<str>>>>,
}

impl Cache {
    fn provider(&self, server: Option<&Server>, name: &str) -> Option<Arc<Provider>> {
        let mut cache = self.providers.lock().unwrap();
        if let Some(p) = cache.get(name) {
            return p.clone();
        }
        let p = Provider::open(server, name).map(Arc::new);
        cache.insert(name.to_owned(), p.clone());
        p
    }

    fn template(&self, server: Option<&Server>, key: TemplateKey) -> Option<Arc<str>> {
        if let Some(t) = self.templates.lock().unwrap().get(&key) {
            return t.clone();
        }
        let t: Option<Arc<str>> = self
            .provider(server, &key.0)
            .and_then(|p| p.template(server.is_some(), key.1, key.2, key.3))
            .map(Into::into);
        self.templates.lock().unwrap().insert(key, t.clone());
        t
    }
}

static LOCAL: LazyLock<Cache> = LazyLock::new(Cache::default);

/// The message template of an event. This computer is asked first because it is much faster,
/// then the server that the event came from.
pub fn template(
    server: Option<&Server>,
    name: &str,
    id: u32,
    version: u32,
    qualifiers: u32,
) -> Option<Arc<str>> {
    let key = (name.to_owned(), id, version, qualifiers);
    LOCAL
        .template(None, key.clone())
        .or_else(|| server.and_then(|s| s.cache.template(Some(s), key)))
}

/// The message exactly as Event Viewer shows it.
pub fn format_event(server: Option<&Server>, event: &Handle, provider: &str) -> Option<String> {
    let local = LOCAL.provider(None, provider).and_then(|p| p.format_event(event));
    local.or_else(|| {
        server.and_then(|s| s.cache.provider(Some(s), provider)?.format_event(event))
    })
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

#[cfg(test)]
mod tests {
    use super::quote_arg;

    #[test]
    fn quotes_arguments() {
        assert_eq!(quote_arg("Security"), r#""Security""#);
        assert_eq!(quote_arg(r#"a:="b c" "C:\x\" d\"#), r#""a:=\"b c\" \"C:\x\\\" d\\""#);
    }
}
