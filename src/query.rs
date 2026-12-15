//! The filter language: `id:4624,4625 level:error -provider:veeam after:2h "free text"`.

use crate::event::{Field, LEVELS, Segment};
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use regex::{Regex, RegexBuilder};
use std::ops::Range;

pub const HELP: &str = "\
id:4624,4625   id:4600-4700   level:error,warning
provider:veeam   channel:system   computer:srv1   user:bob
after:2h   before:2026-12-01   after:\"2026-12-01 14:30\"
word   \"exact phrase\"   -anything excludes it

Commas mean OR. Spaces mean AND.
provider:=\"Exact Name\" matches the whole value.";

/// One whitespace separated part of the query, before its meaning is checked.
struct Token {
    range: Range<usize>,
    negated: bool,
    /// Lowercase. `None` for free text.
    field: Option<String>,
    values: Vec<Value>,
}

struct Value {
    text: String,
    exact: bool,
}

enum Test {
    Ids(Vec<(u32, u32)>),
    /// Bit n is `LEVELS[n]`.
    Levels(u8),
    Name(Field, Vec<Value>),
    After(i64),
    Before(i64),
    Text(Regex),
}

#[derive(Default)]
pub struct Query {
    /// Each with its "negated" flag. All must hold.
    tests: Vec<(bool, Test)>,
}

impl Query {
    pub fn parse(input: &str) -> Result<Self, String> {
        Self::parse_at(input, Timestamp::now())
    }

    fn parse_at(input: &str, now: Timestamp) -> Result<Self, String> {
        let mut tests = Vec::new();
        for token in tokenize(input)? {
            tests.push((token.negated, token.test(now)?));
        }
        // Cheap tests first. Text has to build each message.
        tests.sort_by_key(|(_, t)| matches!(t, Test::Text(_)));
        Ok(Self { tests })
    }

    pub fn add_text(&mut self, regex: Regex) {
        self.tests.push((false, Test::Text(regex)));
    }

    /// What to highlight in matching rows.
    pub fn highlights(&self) -> impl Iterator<Item = &Regex> {
        self.tests.iter().filter_map(|(negated, t)| match t {
            Test::Text(r) if !negated => Some(r),
            _ => None,
        })
    }

    /// The indexes of the matching rows.
    pub fn filter(&self, segment: &Segment) -> Vec<u32> {
        // Names repeat a lot, so test each distinct string once.
        let names: Vec<Vec<bool>> = self
            .tests
            .iter()
            .map(|(_, test)| match test {
                Test::Name(_, values) => {
                    segment.strings.iter().map(|s| name_matches(s, values)).collect()
                }
                _ => Vec::new(),
            })
            .collect();
        let mut text = String::new();
        (0..segment.rows.len() as u32)
            .filter(|&i| {
                let (i, row) = (i as usize, &segment.rows[i as usize]);
                text.clear();
                self.tests.iter().zip(&names).all(|((negated, test), names)| {
                    let hit = match test {
                        Test::Ids(ids) => ids.iter().any(|&(a, b)| a <= row.id && row.id <= b),
                        Test::Levels(mask) => mask >> row.level & 1 == 1,
                        Test::Name(field, values) => {
                            names[row.string_index(*field)]
                                || *field == Field::User && user_in_data(segment, i, values)
                        }
                        Test::After(t) => row.time >= *t,
                        Test::Before(t) => row.time <= *t,
                        Test::Text(regex) => {
                            if text.is_empty() {
                                write_searchable(segment, i, &mut text);
                            }
                            regex.is_match(&text)
                        }
                    };
                    hit != *negated
                })
            })
            .collect()
    }
}

/// The text that free text search looks at.
fn write_searchable(segment: &Segment, row: usize, out: &mut String) {
    segment.write_message(row, out);
    out.push('\n');
    if segment.has_template(row) {
        // The template may leave some values out.
        out.push_str(segment.raw_values(row));
        out.push('\n');
    }
    for field in [Field::Provider, Field::Computer, Field::User] {
        out.push_str(segment.text(row, field));
        out.push('\n');
    }
}

fn name_matches(text: &str, values: &[Value]) -> bool {
    let text = text.to_lowercase();
    values.iter().any(|v| if v.exact { text == v.text } else { text.contains(&v.text) })
}

/// `user:` also finds accounts in EventData, such as SubjectUserName. An exact match means
/// the User column alone, which is what a right-click on that column asks for.
fn user_in_data(segment: &Segment, row: usize, values: &[Value]) -> bool {
    values.iter().any(|v| !v.exact)
        && segment.fields(row).any(|(name, value)| {
            let name = name.as_bytes();
            let ends = |s: &[u8]| {
                name.len() >= s.len() && name[name.len() - s.len()..].eq_ignore_ascii_case(s)
            };
            (ends(b"user") || ends(b"username") || ends(b"accountname"))
                && values.iter().any(|v| !v.exact && value.to_lowercase().contains(&v.text))
        })
}

/// A case-insensitive matcher for plain text, or for a regular expression.
pub fn text_regex(text: &str, is_regex: bool) -> Result<Regex, String> {
    let pattern = if is_regex { text.to_owned() } else { regex::escape(text) };
    RegexBuilder::new(&pattern).case_insensitive(true).multi_line(true).build().map_err(|e| {
        // The last line of a syntax error says what is wrong.
        let text = e.to_string();
        let line = text.lines().last().unwrap_or("").trim();
        format!("Invalid regex: {}", line.strip_prefix("error: ").unwrap_or(line))
    })
}

impl Token {
    fn test(mut self, now: Timestamp) -> Result<Test, String> {
        let Some(field) = self.field.take() else {
            return Ok(Test::Text(text_regex(&self.values[0].text, false)?));
        };
        let name = |field, mut values: Vec<Value>| {
            for v in &mut values {
                v.text = v.text.to_lowercase();
            }
            Ok(Test::Name(field, values))
        };
        let time = |values: &[Value]| match values {
            [v] => parse_time(&v.text, now),
            _ => Err(format!("{field}: takes one time")),
        };
        match field.as_str() {
            "id" => {
                let ids = self.values.iter().map(|v| parse_ids(&v.text));
                Ok(Test::Ids(ids.collect::<Result<_, _>>()?))
            }
            "level" => {
                let mut mask = 0;
                for v in &self.values {
                    mask |= parse_level(&v.text)?;
                }
                Ok(Test::Levels(mask))
            }
            "provider" | "source" => name(Field::Provider, self.values),
            "channel" | "log" => name(Field::Channel, self.values),
            "computer" => name(Field::Computer, self.values),
            "user" => name(Field::User, self.values),
            "after" => Ok(Test::After(time(&self.values)?)),
            "before" => Ok(Test::Before(time(&self.values)?)),
            _ => Err(format!(
                "Unknown field \"{field}\". Put the text in quotes to search for it."
            )),
        }
    }
}

fn parse_ids(text: &str) -> Result<(u32, u32), String> {
    let (a, b) = text.split_once('-').unwrap_or((text, text));
    match (a.parse(), b.parse()) {
        (Ok(a), Ok(b)) if a <= b => Ok((a, b)),
        _ => Err(format!("\"{text}\" is not an event ID or a range like 4600-4700")),
    }
}

fn parse_level(text: &str) -> Result<u8, String> {
    let text = text.to_lowercase();
    let bit = match text.as_str() {
        "audit" => return Ok(1 << 6 | 1 << 7),
        "success" => 6,
        "failure" => 7,
        "1" | "2" | "3" | "4" | "5" => text.parse().unwrap(),
        // Three letters are enough, so `info`, `err`, `warn` and `crit` work.
        _ => (1..LEVELS.len())
            .find(|&i| text.len() >= 3 && LEVELS[i].to_lowercase().starts_with(&text))
            .ok_or(format!(
                "Unknown level \"{text}\". Use critical, error, warning, info, verbose, \
                 success or failure."
            ))?,
    };
    Ok(1 << bit)
}

/// `2h` ago, or a local date and time. Returns microseconds since 1970.
fn parse_time(text: &str, now: Timestamp) -> Result<i64, String> {
    let bad = || {
        format!("\"{text}\" is not a time. Use 30m, 2h, 7d, 2026-12-01 or \"2026-12-01 14:30\"")
    };
    let unit = match text.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        Some('w') => 7 * 86400,
        _ => 0,
    };
    if unit > 0 {
        let n: i64 = text[..text.len() - 1].parse().map_err(|_| bad())?;
        let ago = n.checked_mul(unit * 1_000_000).filter(|&ago| ago >= 0).ok_or_else(bad)?;
        return now.as_microsecond().checked_sub(ago).ok_or_else(bad);
    }
    let local: DateTime = text.parse().map_err(|_| bad())?;
    Ok(local.to_zoned_datetime(TimeZone::system()).map_err(|_| bad())?.timestamp().as_microsecond())
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut at = 0;
    loop {
        at += input[at..].len() - input[at..].trim_start().len();
        let start = at;
        if at == input.len() {
            return Ok(tokens);
        }
        let negated = input[at..].starts_with('-');
        at += negated as usize;

        let name_len = input[at..].bytes().take_while(u8::is_ascii_alphabetic).count();
        let mut values = Vec::new();
        let mut field = None;
        if name_len > 0 && input[at + name_len..].starts_with(':') {
            let name = input[at..at + name_len].to_lowercase();
            at += name_len + 1;
            loop {
                let exact = input[at..].starts_with('=');
                at += exact as usize;
                let quoted = input[at..].starts_with('"');
                let text = read_value(input, &mut at, true)?;
                if text.is_empty() && !(exact && quoted) {
                    return Err(format!("{name}: needs a value"));
                }
                values.push(Value { text, exact });
                if !input[at..].starts_with(',') {
                    break;
                }
                at += 1;
            }
            field = Some(name);
        } else {
            let text = read_value(input, &mut at, false)?;
            if text.is_empty() {
                return Err("Nothing to search for after \"-\" or inside quotes".into());
            }
            values.push(Value { text, exact: false });
        }
        if input[at..].chars().next().is_some_and(|c| !c.is_whitespace()) {
            return Err("Put a space after the closing quote".into());
        }
        tokens.push(Token { range: start..at, negated, field, values });
    }
}

/// A quoted string (`""` is a quote inside it), or text up to a space or, in a list, a comma.
fn read_value(input: &str, at: &mut usize, in_list: bool) -> Result<String, String> {
    let rest = &input[*at..];
    let Some(quoted) = rest.strip_prefix('"') else {
        let end = rest.find(|c: char| c.is_whitespace() || in_list && c == ',');
        let end = end.unwrap_or(rest.len());
        *at += end;
        return Ok(rest[..end].to_owned());
    };
    let mut text = String::new();
    let mut chars = quoted.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != '"' {
            text.push(c);
        } else if chars.next_if(|&(_, c)| c == '"').is_some() {
            text.push('"');
        } else {
            *at += 1 + i + 1;
            return Ok(text);
        }
    }
    Err("Missing closing quote".into())
}

/// Quotes a value if the parser would not read it back as is.
fn quote(text: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '\\' | '/');
    if !text.is_empty() && text.chars().all(plain) {
        text.to_owned()
    } else {
        format!("\"{}\"", text.replace('"', "\"\""))
    }
}

fn append(query: &mut String, term: &str) {
    if !query.is_empty() && !query.ends_with(' ') {
        query.push(' ');
    }
    query.push_str(term);
}

/// Adds `field:value` to the query text. An included value joins an existing list for the
/// same field, so including two IDs shows both.
pub fn add_value(query: &mut String, field: &str, value: &str, exclude: bool) {
    let exact = matches!(field, "provider" | "channel" | "computer" | "user");
    let value = format!("{}{}", if exact { "=" } else { "" }, quote(value));
    let list = tokenize(query).unwrap_or_default().into_iter();
    match list.filter(|t| t.negated == exclude && t.field.as_deref() == Some(field)).next_back() {
        Some(token) => query.insert_str(token.range.end, &format!(",{value}")),
        None => append(query, &format!("{}{field}:{value}", if exclude { "-" } else { "" })),
    }
}

pub fn add_phrase(query: &mut String, text: &str, exclude: bool) {
    let text = text.replace('"', "\"\"");
    append(query, &format!("{}\"{text}\"", if exclude { "-" } else { "" }));
}

/// Replaces the `after:` or `before:` term. `None` removes it.
pub fn set_time(query: &mut String, field: &str, value: Option<&str>) {
    for token in tokenize(query).unwrap_or_default().into_iter().rev() {
        if token.field.as_deref() == Some(field) {
            query.replace_range(token.range, "");
        }
    }
    *query = query.trim().to_owned();
    if let Some(value) = value {
        append(query, &format!("{field}:{}", quote(value)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Builder, tests::xml};

    fn sample() -> Segment {
        let mut b = Builder::new(None);
        let bob = [("TargetUserName", "bob"), ("SubjectUserName", "SYSTEM")];
        b.push(&xml("2026-12-01T10:00:00Z", 4624, 4, "Auth", &bob), 0);
        b.push(&xml("2026-12-01T11:00:00Z", 4625, 2, "Auth", &[("Why", "bad password")]), 0);
        b.push(&xml("2026-12-01T12:00:00Z", 7036, 3, "Veeam Agent", &[("m", "Backup 100%")]), 0);
        b.push(&xml("2026-12-01T13:00:00Z", 4634, 4, "Veeam", &[("m", "C:\\temp \"x\"")]), 0);
        b.finish()
    }

    fn run(query: &str) -> Vec<u32> {
        let now = "2026-12-01T13:30:00Z".parse().unwrap();
        Query::parse_at(query, now).unwrap_or_else(|e| panic!("{query}: {e}")).filter(&sample())
    }

    fn error(query: &str) -> String {
        Query::parse(query).err().unwrap_or_else(|| panic!("{query} should fail"))
    }

    #[test]
    fn fields() {
        assert_eq!(run(""), [0, 1, 2, 3]);
        assert_eq!(run("id:4624,4625"), [0, 1]);
        assert_eq!(run("id:4620-4630,7036"), [0, 1, 2]);
        assert_eq!(run("level:error,warn"), [1, 2]);
        assert_eq!(run("LEVEL:Info"), [0, 3]);
        assert_eq!(run("provider:veeam"), [2, 3]);
        assert_eq!(run("provider:=veeam"), [3]);
        assert_eq!(run("provider:=\"veeam agent\",auth"), [0, 1, 2]);
        assert_eq!(run("user:BOB"), [0]);
        assert_eq!(run("user:system"), [0], "also looks in EventData");
        assert!(run("user:=system").is_empty(), "exact means the column");
        assert_eq!(run("user:=\"\""), [1, 2, 3]);
        assert_eq!(run("computer:pc1 channel:test"), [0, 1, 2, 3]);
    }

    #[test]
    fn combining_and_negating() {
        assert_eq!(run("provider:auth level:error"), [1]);
        assert_eq!(run("-id:4624,4625"), [2, 3]);
        assert_eq!(run("-provider:veeam -password"), [0]);
        assert!(run("id:4624,4625 level:error provider:veeam").is_empty());
    }

    #[test]
    fn text() {
        assert_eq!(run("PASSWORD bad"), [1]);
        assert_eq!(run("\"bad password\""), [1]);
        assert!(run("\"password bad\"").is_empty());
        assert_eq!(run("100%"), [2], "plain text is not a pattern");
        assert_eq!(run("\"C:\\temp \"\"x\"\"\""), [3]);
        let mut q = Query::default();
        q.add_text(text_regex(r"back.p \d+", true).unwrap());
        assert_eq!(q.filter(&sample()), [2]);
        assert_eq!(q.highlights().count(), 1);
    }

    #[test]
    fn times() {
        assert_eq!(run("after:2h"), [2, 3]);
        assert_eq!(run("before:90m"), [0, 1, 2], "bounds are inclusive");
        assert_eq!(run("after:3h before:1h"), [1, 2]);
        let time = Timestamp::from_microsecond(sample().rows[1].time).unwrap();
        let local = time.to_zoned_datetime(TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string();
        assert_eq!(run(&format!("after:\"{local}\"")), [1, 2, 3]);
        assert_eq!(run("after:2026-01-01 before:2027-01-01"), [0, 1, 2, 3]);
        assert_eq!(run("after:9999w"), [0, 1, 2, 3]);
    }

    #[test]
    fn errors_are_reported() {
        assert!(error("foo:bar").contains("Unknown field \"foo\""));
        assert!(error("id:abc").contains("abc"));
        assert!(error("id:9-1").contains("9-1"));
        assert!(error("id:").contains("needs a value"));
        assert!(error("id:1,").contains("needs a value"));
        assert!(error("level:bad").contains("Unknown level"));
        assert!(error("\"open").contains("closing quote"));
        assert!(error("\"a\"b").contains("space"));
        assert!(error("after:soon").contains("not a time"));
        assert!(error("after:é").contains("not a time"));
        assert!(error("after:999999999999999w").contains("not a time"));
        assert!(error("after:1h,2h").contains("one time"));
        assert!(error("-").contains("Nothing"));
        assert!(text_regex("a(", true).unwrap_err().contains("unclosed"));
    }

    #[test]
    fn editing_the_query() {
        let mut q = String::new();
        add_value(&mut q, "id", "4624", false);
        add_value(&mut q, "id", "4625", false);
        add_value(&mut q, "provider", "Veeam Agent", true);
        add_value(&mut q, "user", "CORP\\bob", false);
        assert_eq!(q, "id:4624,4625 -provider:=\"Veeam Agent\" user:=CORP\\bob");
        set_time(&mut q, "after", Some("2h"));
        set_time(&mut q, "after", Some("2026-12-01 10:00"));
        assert!(q.ends_with("bob after:\"2026-12-01 10:00\""));
        set_time(&mut q, "after", None);
        assert!(q.ends_with("bob"));
        add_phrase(&mut q, "say \"hi\"", true);
        assert!(q.ends_with(" -\"say \"\"hi\"\"\"") && Query::parse(&q).is_ok());
    }
}
