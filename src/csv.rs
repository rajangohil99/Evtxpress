//! CSV export.

use crate::event::{Field, LEVELS, Segment, format_time};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

pub fn export(path: &Path, segments: &[Arc<Segment>], rows: &[(u32, u32)]) -> io::Result<()> {
    let mut out = BufWriter::new(File::create(path)?);
    // The byte order mark makes Excel read UTF-8.
    write!(out, "\u{feff}Time,Level,Event ID,Provider,Channel,Computer,User,Message\r\n")?;
    for &(segment, row) in rows {
        let (s, i) = (&segments[segment as usize], row as usize);
        let row = &s.rows[i];
        let text = |field| cell(s.text(i, field));
        write!(
            out,
            "{},{},{},{},{},{},{},{}\r\n",
            format_time(row.time),
            LEVELS[row.level as usize],
            row.id,
            text(Field::Provider),
            text(Field::Channel),
            text(Field::Computer),
            text(Field::User),
            cell(&s.message(i)),
        )?;
    }
    out.flush()
}

/// Quotes a cell. Event text is untrusted, so text that a spreadsheet would run as a formula
/// gets a leading apostrophe.
fn cell(text: &str) -> String {
    let first = text.trim_start().chars().next();
    let formula = matches!(first, Some('=' | '+' | '-' | '@' | '＝' | '＋' | '－' | '＠'))
        || text.starts_with(['\t', '\r', '\n']);
    let guard = if formula { "'" } else { "" };
    format!("\"{guard}{}\"", text.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Builder, tests::xml};

    #[test]
    fn guards_formulas() {
        assert_eq!(cell("plain, \"text\""), "\"plain, \"\"text\"\"\"");
        assert_eq!(cell("=cmd|' /C calc'!A0"), "\"'=cmd|' /C calc'!A0\"");
        for bad in ["+1", "-1", "@SUM(A1)", " =1", "\t=1", "\r=1", "\n=1", "＝1"] {
            assert!(cell(bad).starts_with("\"'"), "{bad:?}");
        }
        assert_eq!(cell("a=b"), "\"a=b\"");
    }

    #[test]
    fn writes_selected_rows() {
        let mut b = Builder::new(None);
        b.push(&xml("2026-12-01T10:00:00Z", 1, 2, "=evil()", &[("", "line1\nline2")]), 0);
        b.push(&xml("2026-12-01T10:00:00Z", 2, 2, "P", &[]), 0);
        let path = std::env::temp_dir().join(format!("evtxpress-{}.csv", std::process::id()));
        export(&path, &[Arc::new(b.finish())], &[(0, 0)]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(text.ends_with(",Error,1,\"'=evil()\",\"Test\",\"PC1\",\"\",\"line1\nline2\"\r\n"));
        assert_eq!(text.lines().count(), 3);
    }
}
