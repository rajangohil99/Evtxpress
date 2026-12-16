//! Compact in-memory events. Rows live in immutable segments, so the UI and the filter
//! threads can read them without locks while the loader keeps adding more.

use crate::winevt::{self, Server, Template};
use jiff::{Timestamp, tz::TimeZone};
use roxmltree::{Document, Node};
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::{Arc, LazyLock};

/// Separates values in `Segment::data`. XML text cannot contain it.
const SEP: char = '\x1f';

pub const LEVELS: [&str; 8] = [
    "", "Critical", "Error", "Warning", "Information", "Verbose", "Audit Success", "Audit Failure",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Field {
    Provider,
    Channel,
    Computer,
    User,
}

/// One event. The `u32` string fields index `Segment::strings`.
pub struct Row {
    /// Microseconds since 1970, UTC.
    pub time: i64,
    pub record_id: u64,
    /// Which 64 KB chunk of the file holds the record. Unused for live channels.
    pub chunk: u32,
    pub id: u32,
    provider: u32,
    channel: u32,
    computer: u32,
    user: u32,
    /// Index into `Segment::templates`.
    template: u32,
    names: u32,
    /// Where this row's values end in `Segment::data`. They start where the previous row's end.
    data_end: u32,
    /// Index into `LEVELS`.
    pub level: u8,
}

impl Row {
    pub fn string_index(&self, field: Field) -> usize {
        (match field {
            Field::Provider => self.provider,
            Field::Channel => self.channel,
            Field::Computer => self.computer,
            Field::User => self.user,
        }) as usize
    }
}

#[derive(Default)]
pub struct Segment {
    pub rows: Vec<Row>,
    /// Distinct strings of this segment. Index 0 is empty.
    pub strings: Vec<Arc<str>>,
    pub templates: Vec<Arc<Template>>,
    data: String,
}

impl Segment {
    pub fn text(&self, row: usize, field: Field) -> &str {
        &self.strings[self.rows[row].string_index(field)]
    }

    /// The event's values joined by an unprintable separator. Good enough to search in.
    pub fn raw_values(&self, row: usize) -> &str {
        let start = if row == 0 { 0 } else { self.rows[row - 1].data_end };
        &self.data[start as usize..self.rows[row].data_end as usize]
    }

    /// EventData name/value pairs. Classic events have empty names.
    pub fn fields(&self, row: usize) -> impl Iterator<Item = (&str, &str)> {
        let names = self.strings[self.rows[row].names as usize].split(SEP);
        // No fields at all looks like one empty field. Drop it.
        names.zip(self.raw_values(row).split(SEP)).filter(|(n, v)| !(n.is_empty() && v.is_empty()))
    }

    fn template(&self, row: usize) -> Option<&str> {
        self.templates[self.rows[row].template as usize].text()
    }

    pub fn has_template(&self, row: usize) -> bool {
        self.template(row).is_some()
    }

    /// Appends the message: the provider's template if known, else the EventData pairs.
    pub fn write_message(&self, row: usize, out: &mut String) {
        if let Some(template) = self.template(row) {
            let values: Vec<&str> = self.raw_values(row).split(SEP).collect();
            expand(template, &values, out);
            return;
        }
        for (i, (name, value)) in self.fields(row).enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            if !name.is_empty() {
                let _ = write!(out, "{name}: ");
            }
            out.push_str(value);
        }
    }

    pub fn message(&self, row: usize) -> String {
        let mut s = String::new();
        self.write_message(row, &mut s);
        s
    }

    #[cfg(test)]
    pub fn memory(&self) -> usize {
        self.rows.capacity() * size_of::<Row>()
            + self.data.capacity()
            + self.strings.capacity() * size_of::<Arc<str>>()
    }
}

/// Fills a message template (`%1`, `%2!s!`, `%n`, ...) the way FormatMessage does.
fn expand(template: &str, values: &[&str], out: &mut String) {
    let mut rest = template;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let Some(c) = rest.chars().next() else {
            out.push('%');
            return;
        };
        if ('1'..='9').contains(&c) {
            let digits = rest.bytes().take(2).take_while(u8::is_ascii_digit).count();
            let number: usize = rest[..digits].parse().unwrap();
            match values.get(number - 1) {
                Some(v) => out.push_str(v),
                None => {
                    out.push('%');
                    out.push_str(&rest[..digits]);
                }
            }
            rest = &rest[digits..];
            // Skip a printf style format such as `!s!`.
            if let Some(end) = rest.strip_prefix('!').and_then(|r| r.find('!')) {
                rest = &rest[end + 2..];
            }
            continue;
        }
        rest = &rest[c.len_utf8()..];
        match c {
            '0' => return,
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push(' '),
            // `%%1833` names a parameter string. Keep it whole, as the raw data does.
            '%' if rest.starts_with(|c: char| c.is_ascii_digit()) => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push_str(rest);
}

pub fn format_time(micros: i64) -> String {
    match Timestamp::from_microsecond(micros) {
        Ok(t) => t.to_zoned_datetime(TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        Err(_) => String::new(),
    }
}

#[derive(Default)]
pub struct Builder {
    segment: Segment,
    interned: HashMap<Arc<str>, u32>,
    templates: HashMap<(u32, u32, u32, u32), u32>,
    /// Records whose XML could not be read.
    pub bad: usize,
    /// Events before this time are left out and counted in `skipped`.
    pub after: i64,
    pub skipped: usize,
    /// Where to ask for message templates that this computer lacks.
    server: Option<Arc<Server>>,
}

impl Builder {
    pub fn new(server: Option<Arc<Server>>) -> Self {
        let mut b = Self { server, after: i64::MIN, ..Self::default() };
        b.intern("");
        b
    }

    fn intern(&mut self, s: &str) -> u32 {
        match self.interned.get(s) {
            Some(&i) => i,
            None => self.intern_arc(s.into()),
        }
    }

    fn intern_arc(&mut self, s: Arc<str>) -> u32 {
        let next = self.segment.strings.len() as u32;
        let i = *self.interned.entry(s.clone()).or_insert(next);
        if i == next {
            self.segment.strings.push(s);
        }
        i
    }

    /// Adds one event from its XML, the common format of both sources.
    pub fn push(&mut self, xml: &str, chunk: u32) {
        let ok = match Document::parse(xml) {
            Ok(doc) => self.push_doc(&doc, chunk),
            // Event text may hold control characters, which strict XML forbids.
            Err(_) => Document::parse(&clean_xml(xml)).ok().and_then(|d| self.push_doc(&d, chunk)),
        };
        if ok.is_none() {
            self.bad += 1;
        }
    }

    fn push_doc(&mut self, doc: &Document, chunk: u32) -> Option<()> {
        let root = doc.root_element();
        let system = child(root, "System")?;
        let text = |name| child(system, name).and_then(|n| n.text()).unwrap_or("").trim();
        let attr = |name, attr| child(system, name).and_then(|n| n.attribute(attr)).unwrap_or("");

        let time: Timestamp = attr("TimeCreated", "SystemTime").parse().ok()?;
        if time.as_microsecond() < self.after {
            self.skipped += 1;
            return Some(());
        }
        let id = text("EventID").parse().ok()?;
        let version = text("Version").parse().unwrap_or(0);
        let qualifiers = attr("EventID", "Qualifiers").parse().unwrap_or(0);
        let keywords =
            u64::from_str_radix(text("Keywords").trim_start_matches("0x"), 16).unwrap_or(0);
        let level = match text("Level").parse().unwrap_or(0) {
            0 if keywords & 1 << 52 != 0 => 7,
            0 if keywords & 1 << 53 != 0 => 6,
            level @ 1..=5 => level,
            // Event Viewer shows level 0 and custom levels as Information.
            _ => 4,
        };

        let (mut names, data_start) = (String::new(), self.segment.data.len());
        let mut count = 0;
        let mut add = |name: &str, value: &str, data: &mut String| {
            if count > 0 {
                names.push(SEP);
                data.push(SEP);
            }
            names.push_str(name);
            data.push_str(value);
            count += 1;
        };
        let data = &mut self.segment.data;
        for section in root.children().filter(Node::is_element) {
            match section.tag_name().name() {
                "System" | "RenderingInfo" => {}
                "EventData" => {
                    for n in section.children().filter(Node::is_element) {
                        match n.tag_name().name() {
                            // Raw bytes are only useful in the XML view.
                            "Binary" => {}
                            "Data" => add(
                                n.attribute("Name").unwrap_or(""),
                                n.text().unwrap_or(""),
                                data,
                            ),
                            _ => leaves(n, &mut |name, value| add(name, value, data)),
                        }
                    }
                }
                _ => {
                    for n in section.children().filter(Node::is_element) {
                        leaves(n, &mut |name, value| add(name, value, data));
                    }
                }
            }
        }

        let user = match attr("Security", "UserID") {
            "" => user_from_data(&names, &self.segment.data[data_start..]),
            sid => winevt::account_name(sid),
        };
        let provider_name = match attr("Provider", "Name") {
            "" => attr("Provider", "EventSourceName"),
            name => name,
        };
        let provider = self.intern(provider_name);
        let key = (provider, id, version, qualifiers);
        let template = match self.templates.get(&key) {
            Some(&t) => t,
            None => {
                let server = self.server.as_deref();
                let t = winevt::template(server, provider_name, id, version, qualifiers);
                self.segment.templates.push(t);
                let t = self.segment.templates.len() as u32 - 1;
                self.templates.insert(key, t);
                t
            }
        };
        let row = Row {
            time: time.as_microsecond(),
            record_id: text("EventRecordID").parse().unwrap_or(0),
            chunk,
            id,
            provider,
            channel: self.intern(text("Channel")),
            computer: self.intern(text("Computer")),
            user: self.intern_arc(user),
            template,
            names: self.intern(&names),
            data_end: self.segment.data.len() as u32,
            level,
        };
        self.segment.rows.push(row);
        Some(())
    }

    pub fn len(&self) -> usize {
        self.segment.rows.len()
    }

    pub fn finish(mut self) -> Segment {
        self.segment.rows.shrink_to_fit();
        self.segment.strings.shrink_to_fit();
        self.segment.data.shrink_to_fit();
        self.segment
    }
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|n| n.tag_name().name() == name)
}

fn leaves(node: Node, add: &mut impl FnMut(&str, &str)) {
    if node.children().any(|n| n.is_element()) {
        for n in node.children().filter(Node::is_element) {
            leaves(n, add);
        }
    } else {
        add(node.attribute("Name").unwrap_or(node.tag_name().name()), node.text().unwrap_or(""));
    }
}

/// Security events carry no user in System. Take the target account, else the subject.
fn user_from_data(names: &str, values: &str) -> Arc<str> {
    let get = |want: String| {
        let mut pairs = names.split(SEP).zip(values.split(SEP));
        pairs.find(|(n, _)| *n == want).map(|(_, v)| v).filter(|v| !matches!(*v, "" | "-"))
    };
    for who in ["Target", "Subject"] {
        if let Some(user) = get(format!("{who}UserName")) {
            return match get(format!("{who}DomainName")) {
                Some(domain) => format!("{domain}\\{user}").into(),
                None => user.into(),
            };
        }
    }
    "".into()
}

/// Replaces characters that XML 1.0 forbids, raw or as `&#x1;` references.
fn clean_xml(xml: &str) -> String {
    static REFS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"&#(?:x([0-9a-fA-F]+)|([0-9]+));").unwrap());
    let valid = |c: char| matches!(c, '\t' | '\n' | '\r' | ' '..='\u{FFFD}' | '\u{10000}'..);
    let xml: String = xml.chars().map(|c| if valid(c) { c } else { ' ' }).collect();
    REFS.replace_all(&xml, |c: &regex::Captures| {
        let code = match (c.get(1), c.get(2)) {
            (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16).ok(),
            (_, dec) => dec.and_then(|d| d.as_str().parse().ok()),
        };
        match code.and_then(char::from_u32) {
            Some(ch) if valid(ch) => c[0].to_owned(),
            _ => " ".to_owned(),
        }
    })
    .into_owned()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// An event from a provider that no machine has.
    pub fn xml(time: &str, id: u32, level: u8, provider: &str, data: &[(&str, &str)]) -> String {
        let data: String =
            data.iter().map(|(n, v)| format!("<Data Name='{n}'>{v}</Data>")).collect();
        format!(
            "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System>\
             <Provider Name='{provider}'/><EventID Qualifiers='0'>{id}</EventID><Level>{level}\
             </Level><Keywords>0x80000000000000</Keywords><TimeCreated SystemTime='{time}'/>\
             <EventRecordID>7</EventRecordID><Channel>Test</Channel><Computer>PC1</Computer>\
             <Security/></System><EventData>{data}</EventData></Event>"
        )
    }

    #[test]
    fn reads_columns_and_falls_back_to_event_data() {
        let mut b = Builder::new(None);
        let data = [("TargetUserName", "bob"), ("TargetDomainName", "CORP"), ("X", "a&amp;b")];
        b.push(&xml("2026-12-01T10:00:00.1234567Z", 4624, 2, "No Such Provider", &data), 3);
        b.push(&xml("2026-12-01T10:00:01Z", 1, 0, "No Such Provider", &[]), 3);
        let s = b.finish();
        assert_eq!((s.rows[0].id, s.rows[0].level, s.rows[0].chunk), (4624, 2, 3));
        assert_eq!(s.rows[0].time % 1_000_000, 123_456);
        assert_eq!(s.text(0, Field::User), "CORP\\bob");
        assert_eq!(s.message(0), "TargetUserName: bob, TargetDomainName: CORP, X: a&b");
        assert_eq!(s.fields(0).last(), Some(("X", "a&b")));
        assert_eq!((s.rows[1].level, s.message(1).as_str()), (4, ""));
        assert_eq!(s.fields(1).count(), 0);
    }

    #[test]
    fn survives_control_characters_and_counts_garbage() {
        let mut b = Builder::new(None);
        b.push(&xml("2026-12-01T10:00:00Z", 1, 4, "P", &[("a", "x&#x1;y\u{2}z&#65;")]), 0);
        b.push("<Event><System/></Event>", 0);
        b.push("not xml", 0);
        assert_eq!(b.bad, 2);
        assert_eq!(b.finish().message(0), "a: x y zA");
    }

    #[test]
    fn expands_templates() {
        let mut out = String::new();
        let values = ["svc", "stopped", "3", "4", "5", "6", "7", "8", "9", "ten"];
        expand("%1 is %2!s!.%n%t100%% %%1833 %10 %11%0 hidden", &values, &mut out);
        assert_eq!(out, "svc is stopped.\n\t100% %%1833 ten %11");
    }
}
