//! Ready-made filters, and the ones that the user saved.

use std::io;
use std::path::PathBuf;

pub struct BuiltIn {
    pub name: &'static str,
    /// The log that holds these events. Empty means any log.
    pub log: &'static str,
    pub query: &'static str,
}

const fn filter(log: &'static str, name: &'static str, query: &'static str) -> BuiltIn {
    BuiltIn { name, log, query }
}

const RDP: &str = "Microsoft-Windows-TerminalServices-LocalSessionManager/Operational";
const POWERSHELL: &str = "Microsoft-Windows-PowerShell/Operational";

/// In menu order. Filters for the same log are next to each other.
#[rustfmt::skip]
pub const BUILT_IN: &[BuiltIn] = &[
    filter("", "Errors", "level:critical,error,failure"),
    filter("", "Errors and warnings", "level:critical,error,failure,warning"),
    filter("", "Last hour", "after:1h"),

    filter("Security", "Failed sign-ins", "id:4625,4768,4771,4776 level:failure"),
    filter("Security", "Account lockouts", "id:4740"),
    filter("Security", "Sign-ins with other credentials", "id:4648"),
    filter("Security", "Password changes and resets", "id:4723,4724"),
    filter("Security", "Accounts created, changed or deleted",
        "id:4720,4722,4725,4726,4738,4767,4781"),
    filter("Security", "Group membership changes", "id:4728,4729,4732,4733,4756,4757"),
    filter("Security", "Scheduled task changes", "id:4698-4702"),
    filter("Security", "Audit policy changed or log cleared", "id:1102,4719"),

    filter("System", "Service crashes and failures",
        "provider:=\"Service Control Manager\" id:7000,7001,7009,7011,7022-7024,7031,7032,7034,7038"),
    filter("System", "New services installed", "provider:=\"Service Control Manager\" id:7045"),
    filter("System", "Unexpected reboots and blue screens",
        "provider:kernel-power,eventlog,bugcheck,systemerrorreporting id:41,1001,6008"),
    filter("System", "All restarts and shutdowns",
        "provider:kernel-general,kernel-power,eventlog,user32 id:12,13,41,1074,1076,6005,6006,6008"),
    filter("System", "Disk and file system problems",
        "provider:disk,ntfs,volmgr,volsnap,storahci,stornvme,storport,iastor level:critical,error,warning"),
    filter("System", "Windows Update results", "provider:windowsupdateclient id:19,20,43"),
    filter("System", "Group Policy problems", "provider:grouppolicy level:critical,error,warning"),
    filter("System", "Domain and time sync problems",
        "provider:netlogon,time-service,security-kerberos level:critical,error,warning"),
    filter("System", "Log cleared", "provider:eventlog id:104"),

    filter("Application", "Program crashes and hangs",
        "provider:=\"Application Error\",=\"Application Hang\",=\".NET Runtime\" id:1000,1002,1026"),
    filter("Application", "Software installed or removed",
        "provider:=MsiInstaller id:1033,1034,11707,11708,11724,11725"),

    filter(RDP, "Remote Desktop sessions", "id:21,23-25,39,40"),
    filter(POWERSHELL, "PowerShell scripts that ran", "id:4104"),
];

/// Name and query.
pub type Saved = Vec<(String, String)>;

fn path() -> io::Result<PathBuf> {
    let folder = std::env::var_os("APPDATA").ok_or(io::Error::other("APPDATA is not set"))?;
    Ok(PathBuf::from(folder).join("Evtxpress").join("filters.txt"))
}

pub fn read() -> io::Result<Saved> {
    match std::fs::read_to_string(path()?) {
        Ok(text) => Ok(parse(&text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Stores `query` as `name`, or deletes `name`. Returns what is saved now.
pub fn change(name: &str, query: Option<&str>) -> io::Result<Saved> {
    // Another window may have saved something since this one started.
    let mut saved = read()?;
    edit(&mut saved, name, query);
    let path = path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    // Replacing the file in one step keeps the old filters if writing fails.
    let new = path.with_extension("new");
    std::fs::write(&new, format(&saved))?;
    std::fs::rename(new, path)?;
    Ok(saved)
}

fn edit(saved: &mut Saved, name: &str, query: Option<&str>) {
    let clean = |text: &str| text.replace(['\t', '\r', '\n'], " ").trim().to_owned();
    let name = clean(name);
    saved.retain(|(n, _)| *n != name);
    if let Some(query) = query {
        saved.push((name, clean(query)));
        saved.sort_by_key(|(n, _)| n.to_lowercase());
    }
}

fn parse(text: &str) -> Saved {
    let lines = text.lines().filter_map(|line| line.split_once('\t'));
    lines.map(|(name, query)| (name.to_owned(), query.to_owned())).collect()
}

fn format(saved: &Saved) -> String {
    saved.iter().map(|(name, query)| format!("{name}\t{query}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_filters_are_valid() {
        for f in BUILT_IN {
            assert!(crate::query::Query::parse(f.query).is_ok(), "{}", f.name);
        }
    }

    #[test]
    fn saved_filters_survive_a_round_trip() {
        let mut saved = Vec::new();
        edit(&mut saved, "b", Some("id:1"));
        edit(&mut saved, " A\tx ", Some("\"two words\""));
        edit(&mut saved, "b", Some("id:2"));
        let want = [("A x", "\"two words\""), ("b", "id:2")];
        assert_eq!(saved, want.map(|(n, q)| (n.to_owned(), q.to_owned())));
        assert_eq!(parse(&format(&saved)), saved);
        edit(&mut saved, "b", None);
        assert_eq!(saved.len(), 1);
    }
}
