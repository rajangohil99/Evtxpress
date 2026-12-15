# LogView

A native Windows viewer for event logs. It opens `.evtx` files and live logs, and it is built
for large logs and quick filtering.

## Build

```powershell
cargo build --release
```

The program is `target\release\logview.exe`. It is one file and needs no installer, so you can
copy it to another PC or a share. Start it alone, or with a file or log name and a filter:

```powershell
logview.exe C:\temp\System.evtx
logview.exe Application "level:error after:1d"
```

You can also drop an `.evtx` file on the window, or use **Open file** and **Open log**. The
Security log needs administrator rights. LogView offers to restart as administrator and keeps
your filter.

## Servers

Click **This computer** to connect to a server, then pick a log and how far back to read. The
server filters by time, so only those events cross the network.

- **Sign-in:** LogView uses your Windows sign-in, so there is no password to type. If your admin
  account is a different one, start LogView as that account:
  `runas /netonly /user:DOMAIN\admin logview.exe`
- **Use another account** asks for a user and password instead. A server outside a domain needs
  this, with `SERVER\user`. The password is not written to disk.
- **Speed:** the newest events show at once and the rest arrive while you work. Four readers share
  the log. Expect 6,000 to 13,000 events per second on a local network.
- **Rights:** the account must be in the server's Event Log Readers group, or an administrator.
- **Firewall:** the server must allow its "Remote Event Log Management" rules (TCP 135 and the
  dynamic RPC ports).

## Search and filter

**Search** looks for text in the message, event data, provider, computer and user. The `.*`
button turns it into a regular expression. Case does not matter.

**Filter** takes these terms. Spaces mean AND, commas mean OR, and a leading `-` excludes.

| Term | Matches |
|---|---|
| `id:4624,4625` `id:4600-4700` | event IDs and ranges |
| `level:error,warning` | critical, error, warning, info, verbose, success, failure, audit |
| `provider:veeam` | part of the provider name |
| `channel:system` `computer:srv1` | part of the log or computer name |
| `user:bob` | the User column, and account names in the event data |
| `provider:="Service Control Manager"` | the whole name, not a part |
| `after:2h` | the last 2 hours (`s`, `m`, `h`, `d`, `w`) |
| `before:2026-12-01` `after:"2026-12-01 14:30"` | local date and time, bounds included |
| `timeout` `"access is denied"` | text, as in Search |

Example: `id:4624,4625 level:failure user:bob -id:4634 after:2h`

- Repeating a field means AND, so write `id:1,2` and not `id:1 id:2`.
- Put text that contains a colon in quotes: `"C:\temp"`. Write `""` for a quote inside quotes.
- Right-click a cell to include or exclude its value. **Time range** fills in `after:` and
  `before:`.
- If a term is wrong, an error appears and the last valid filter stays active.

**Filter ▼** lists ready-made filters, such as failed sign-ins, lockouts, service crashes and
unexpected reboots. If a filter belongs to another log, LogView opens that log on the same
computer. An open file stays open. To keep your own filter, type it, open the list, name it and
click **Save**. Saved filters are in `%APPDATA%\LogView\filters.txt`. The ready-made ones are in
`src/filters.rs`.

Keys: Ctrl+F search, Ctrl+O open, F5 reload, arrows, Page Up/Down, Home and End.

## Live view

Open a log, then click **Live view**. The table empties and shows only events that arrive
from then on, checked every 3 seconds. Search, filters and export work as usual. **Stop** keeps
the events on screen, and **Reload** brings back the whole log.

## Export

**Export CSV** writes the rows that match, in the order shown. Text that a spreadsheet could
run as a formula gets a leading apostrophe.

## Good to know

- The table and Search build messages from the provider's template and the raw values. Windows
  translates some codes, so the table may say `status 0` where the detail pane says
  `STATUS_SUCCESS`. Search and CSV use the table's version.
- If this computer lacks the provider that wrote an event, LogView asks the connected server.
  If that fails too, you see the event data instead.
- Rows stay in memory in compact form. The XML is read when you select an event.
- A live log is a snapshot unless Live view is on. Press F5 to read it again.
- Without a graphics card, as on most servers and VMs, LogView drops striped rows and animations
  to stay usable. Running it on your own PC and connecting to the server is smoother.
- To show user names, Windows looks up account IDs. On a domain computer it may ask a domain
  controller.

## Tests

```powershell
cargo test
$env:LOGVIEW_LOG = 'C:\temp\System.evtx'; cargo test --release -- --ignored --nocapture
```

The second command measures load time, memory and search time on a log of your choice. For a
server, also set the variables named above `measure` in `src/load.rs`.

## Code

| File | Job |
|---|---|
| `src/main.rs` | window, background jobs, sorting |
| `src/load.rs` | reads files and live logs, loads one event's details |
| `src/event.rs` | compact rows, XML to row, message templates |
| `src/query.rs` | filter language |
| `src/filters.rs` | ready-made and saved filters |
| `src/winevt.rs` | Windows Event Log API, all the unsafe code |
| `src/csv.rs` | export |
