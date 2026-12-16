//! Thin safe wrappers over the Windows Event Log API and file shares. All `unsafe` lives here.

use std::collections::HashMap;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_NOT_FOUND, GetLastError, LocalFree,
};
use windows_sys::Win32::NetworkManagement::NetManagement::{
    NetUseAdd, NetUseDel, USE_INFO_5, USE_NOFORCE,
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
    /// Set once the server's log files can be read.
    share: Mutex<Option<Share>>,
}

impl Server {
    /// `user` is `DOMAIN\user`, `user@domain` or a local account of the server. Empty means the
    /// account that runs this program. Windows connects on first use, so wrong details show
    /// up as errors of later calls.
    pub fn connect(name: &str, user: &str, password: &str) -> Result<Self> {
        let (domain, account) = split_user(user);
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
        Ok(Self { name: name.to_owned(), session, cache: Cache::default(), share: Mutex::default() })
    }

    /// Connects to the server's admin share, where its log files are. Reading those is many
    /// times faster than the event log API. Without access to the share, loading uses the API.
    /// An unreachable share can take a long time to fail.
    pub fn open_share(&self, user: &str, password: &str) {
        let share = Share::connect(&format!(r"\\{}\ADMIN$", self.name), user, password);
        *self.share.lock().unwrap() = share;
    }

    /// Ends the connection to the share. Windows would keep it after this program has ended, and
    /// other programs could use it. Can take minutes if the network is down.
    pub fn close_share(&self) {
        let share = self.share.lock().unwrap().take();
        drop(share);
    }
}

/// Splits `DOMAIN\user`. The domain is empty for `user@domain` and `.\user`.
fn split_user(user: &str) -> (&str, &str) {
    let (domain, account) = user.split_once('\\').unwrap_or(("", user));
    (if domain == "." { "" } else { domain }, account)
}

/// A connection to a file share of a server. Dropping it closes the connection.
struct Share(Vec<u16>);

impl Share {
    fn connect(path: &str, user: &str, password: &str) -> Option<Self> {
        let (domain, account) = split_user(user);
        let [mut path, mut account_w, mut domain_w, mut password_w] =
            [path, account, domain, password].map(wide);
        // Asks for compression, as `net use /requestcompression:yes` does. Logs shrink to a
        // fifth. The block is a tag, its own size as a u16, and a switch at byte 8. The Windows
        // headers describe it, windows-sys does not.
        let mut compress = *b"ComP\x10\0\0\0\x01\0\0\0\0\0\0\0";
        let mut info = USE_INFO_5::default();
        info.ui4_ui3.ui3_ui2.ui2_remote = path.as_mut_ptr();
        if !account.is_empty() {
            info.ui4_ui3.ui3_ui2.ui2_username = account_w.as_mut_ptr();
            info.ui4_ui3.ui3_ui2.ui2_domainname = domain_w.as_mut_ptr();
            info.ui4_ui3.ui3_ui2.ui2_password = password_w.as_mut_ptr();
        }
        info.ui5_use_options_length = compress.len() as u32;
        info.ui5_use_options = compress.as_mut_ptr();
        let error = unsafe { NetUseAdd(null(), 5, (&raw const info).cast(), null_mut()) };
        (error == 0).then_some(Self(path))
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        unsafe { NetUseDel(null(), self.0.as_ptr(), USE_NOFORCE) };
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

/// Moves the cursor to the bookmarked event, or close to it if that event is gone.
pub fn seek_near(query: &Handle, bookmark: &Handle) -> Result<()> {
    check(unsafe { EvtSeek(query.0, 0, bookmark.0, 0, EvtSeekRelativeToBookmark) })
}

/// Remembers where in its log `event` is.
pub fn bookmark(event: &Handle) -> Result<Handle> {
    let bookmark = handle(unsafe { EvtCreateBookmark(null()) })?;
    check(unsafe { EvtUpdateBookmark(bookmark.0, event.0) })?;
    Ok(bookmark)
}

/// A bookmark for the event with this record number.
pub fn bookmark_at(channel: &str, number: u64) -> Result<Handle> {
    let channel = channel.replace('&', "&amp;").replace('\'', "&apos;").replace('<', "&lt;");
    let xml = format!(
        "<BookmarkList><Bookmark Channel='{channel}' RecordId='{number}' IsCurrent='true'/>\
         </BookmarkList>"
    );
    handle(unsafe { EvtCreateBookmark(wide(&xml).as_ptr()) })
}

/// The event's number in the log it was read from. For a forwarded event, the EventRecordID in
/// its XML is its number on the computer that sent it.
pub fn record_number(event: &Handle) -> Result<u64> {
    let xml = render(&bookmark(event)?, EvtRenderBookmark)?;
    let number = xml.split_once("RecordId='").and_then(|(_, rest)| rest.split('\'').next());
    number.and_then(|n| n.parse().ok()).ok_or(ERROR_NOT_FOUND)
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
    render(event, EvtRenderEventXml)
}

fn render(item: &Handle, what: EVT_RENDER_FLAGS) -> Result<String> {
    read_wide(|size, buf, used| unsafe {
        let mut props = 0;
        // This call counts bytes, the others count characters.
        let ok = EvtRender(0, item.0, what, size * 2, buf.cast(), used, &mut props);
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

/// Where the file of a live log can be read. `None` if it is out of reach.
pub fn log_file(server: Option<&Server>, channel: &str) -> Option<PathBuf> {
    if server.is_some_and(|s| s.share.lock().unwrap().is_none()) {
        return None;
    }
    let channel = wide(channel);
    let config = handle(unsafe { EvtOpenChannelConfig(session(server), channel.as_ptr(), 0) }).ok()?;
    // The path's characters follow the first value.
    let mut buf = [EVT_VARIANT::default(); 64];
    let path = unsafe {
        let (size, property) = (size_of_val(&buf) as u32, EvtChannelLoggingConfigLogFilePath);
        let mut used = 0;
        check(EvtGetChannelConfigProperty(config.0, property, 0, size, buf.as_mut_ptr(), &mut used))
            .ok()?;
        if buf[0].Type != EvtVarTypeString as u32 {
            return None;
        }
        let text = buf[0].Anonymous.StringVal;
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    let windows = match server {
        Some(server) => format!(r"\\{}\ADMIN$", server.name),
        None => std::env::var("SystemRoot").ok()?,
    };
    place_log(&path, &windows, server.is_some())
}

/// Turns a log's configured path into one that this computer can open.
fn place_log(path: &str, windows: &str, remote: bool) -> Option<PathBuf> {
    const ROOT: &str = r"%SystemRoot%\";
    match path.split_at_checked(ROOT.len()) {
        // Not `join`, which would let a server name a file on yet another computer.
        Some((root, rest)) if root.eq_ignore_ascii_case(ROOT) => {
            Some(format!(r"{windows}\{rest}").into())
        }
        // ponytail: a server's logs that were moved to another drive use the slower API. Connect
        // to that drive's share too if this matters.
        _ if remote || path.contains('%') => None,
        _ => Some(path.into()),
    }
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

/// The message template of one kind of event. Finding its text can take Windows many
/// milliseconds, so rows hold on to this and the text arrives later.
pub struct Template {
    /// Provider, event ID, version and qualifiers.
    key: TemplateKey,
    text: OnceLock<Option<Box<str>>>,
}

impl Template {
    pub fn provider(&self) -> &str {
        &self.key.0
    }

    /// `None` if there is no text, or none yet.
    pub fn text(&self) -> Option<&str> {
        self.text.get()?.as_deref()
    }

    pub fn is_looked_up(&self) -> bool {
        self.text.get().is_some()
    }

    /// Finds the text. This computer is asked first because it is much faster, then the server
    /// that the event came from.
    pub fn look_up(&self, server: Option<&Server>) {
        self.text.get_or_init(|| {
            let (name, id, version, qualifiers) = &self.key;
            let ask = |cache: &Cache, server: Option<&Server>| {
                let provider = cache.provider(server, name);
                provider.get()?.as_ref()?.template(server.is_some(), *id, *version, *qualifiers)
            };
            let text = ask(&LOCAL, None).or_else(|| server.and_then(|s| ask(&s.cache, Some(s))));
            text.map(Into::into)
        });
    }
}

/// What one computer knows about event providers.
#[derive(Default)]
struct Cache {
    providers: Mutex<HashMap<String, Arc<OnceLock<Option<Provider>>>>>,
    templates: Mutex<HashMap<TemplateKey, Arc<Template>>>,
}

impl Cache {
    fn provider(&self, server: Option<&Server>, name: &str) -> Arc<OnceLock<Option<Provider>>> {
        // Opening one takes a while, so others must not have to wait for it.
        let slot = self.providers.lock().unwrap().entry(name.to_owned()).or_default().clone();
        slot.get_or_init(|| Provider::open(server, name));
        slot
    }
}

static LOCAL: LazyLock<Cache> = LazyLock::new(Cache::default);

/// The template of an event, at once. Its text may still have to be looked up.
pub fn template(
    server: Option<&Server>,
    name: &str,
    id: u32,
    version: u32,
    qualifiers: u32,
) -> Arc<Template> {
    let cache = server.map_or(&*LOCAL, |s| &s.cache);
    let key = (name.to_owned(), id, version, qualifiers);
    let mut templates = cache.templates.lock().unwrap();
    let new = || Arc::new(Template { key: key.clone(), text: OnceLock::new() });
    templates.entry(key.clone()).or_insert_with(new).clone()
}

/// The message exactly as Event Viewer shows it.
pub fn format_event(server: Option<&Server>, event: &Handle, provider: &str) -> Option<String> {
    let ask = |cache: &Cache, server: Option<&Server>| {
        cache.provider(server, provider).get()?.as_ref()?.format_event(event)
    };
    ask(&LOCAL, None).or_else(|| server.and_then(|s| ask(&s.cache, Some(s))))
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
    use super::*;

    #[test]
    fn quotes_arguments() {
        assert_eq!(quote_arg("Security"), r#""Security""#);
        assert_eq!(quote_arg(r#"a:="b c" "C:\x\" d\"#), r#""a:=\"b c\" \"C:\x\\\" d\\""#);
    }

    #[test]
    fn places_log_files() {
        let standard = r"%systemroot%\System32\Winevt\Logs\System.evtx";
        let share = r"\\srv1\ADMIN$";
        let want = r"\\srv1\ADMIN$\System32\Winevt\Logs\System.evtx";
        assert_eq!(place_log(standard, share, true), Some(want.into()));
        assert_eq!(place_log(r"D:\Logs\System.evtx", share, true), None);
        let elsewhere = place_log(r"%SystemRoot%\\\srv2\x\a.evtx", share, true).unwrap();
        assert!(elsewhere.to_str().unwrap().starts_with(r"\\srv1\ADMIN$\"));
        let moved = r"D:\Logs\System.evtx";
        assert_eq!(place_log(moved, r"C:\Windows", false), Some(moved.into()));
    }
}
