<div align="center">

# ⚡ Evtxpress

### 39,446 Windows events on screen in 0.26 seconds. PowerShell needs 14.

**A fast, free, open source Windows Event Viewer alternative, written in Rust.**<br>
Open `.evtx` files, live logs and remote servers. Search all of it as you type.

**[⬇️ Download for Windows](https://github.com/rajangohil99/Evtxpress/releases/latest)**

![License: 0BSD](https://img.shields.io/badge/license-0BSD-brightgreen)
![Platform: Windows](https://img.shields.io/badge/platform-Windows-0078D6)
![Written in Rust](https://img.shields.io/badge/written%20in-Rust-orange)

![Evtxpress, a fast Windows event log viewer, showing errors, warnings and an unexpected reboot (event ID 41)](docs/evtxpress.png)

</div>

It is 2 AM. A server rebooted on its own, your phone is buzzing, and Event Viewer is still
loading.

Open Evtxpress instead. Type `level:critical,error after:2h` and read what happened.

## 🏎️ The numbers

Time to read the whole System log, 39,446 events, on the same PC:

```text
Get-WinEvent                  ████████████████████████████████████████  13.8 s
Evtxpress, all message texts  ██                                         0.66 s
Evtxpress, all rows           █                                          0.26 s
Evtxpress, first rows                                                    0.008 s
```

| Log | Events | First rows | All rows | With all message texts | `Get-WinEvent` |
|---|---|---|---|---|---|
| System, this PC | 39,446 | 8 ms | **0.26 s** | 0.66 s | 13.8 s |
| Application, this PC | 41,137 | 7 ms | **0.30 s** | 1.1 s | 13.9 s |
| `.evtx` file | 38,665 | 17 ms | **0.05 s** | 0.44 s | |
| Application, remote server | 62,528 | 60 ms | **0.4 to 0.5 s** | 1.2 to 1.8 s | |

The first version of this tool read that remote log through the normal Windows API. It took
13.2 seconds.

Searching 40,000 loaded events takes about 10 ms, so results keep up with your typing.

<sub>Measured on Windows 11 with a 32-core Threadripper 3970X, without administrator rights on this
PC, and with them on a server in the local network.
Expect smaller gains with fewer cores or a slower link. `Get-WinEvent` writes out every message,
so compare it with the "all message texts" column: 13 to 21 times faster. The Event Viewer window
itself was not timed. [Measure your own logs](#tests).</sub>

## 🔥 What you get

- **Remote event logs at near-local speed.** Connect with your Windows sign-in. You install
  nothing on the server. The fastest path needs an administrator account.
- **A filter you can type.** `id:4625 user:bob after:2h` does the job of an XPath query.
- **24 ready-made filters** for failed sign-ins, account lockouts, unexpected reboots, service
  crashes, disk errors, RDP sessions, PowerShell scripts and more. Save your own next to them.
- **Live view.** Watch new events arrive while you reproduce the problem.
- **The message in every row.** You can skim a log without clicking each event.
- **Colors by level,** so the red rows find you.
- **One `.exe`.** No installer, no .NET, no account, no telemetry. Copy it to a USB stick and go.
- **Damaged files.** Evtxpress reads the intact parts and tells you how many it skipped.

## 🚀 Get started

1. Download the zip from the [latest release](https://github.com/rajangohil99/Evtxpress/releases/latest) and unzip it.
2. Start `evtxpress.exe`.

Windows SmartScreen may warn you, because the program is not signed. The release page lists the
zip's SHA-256 hash, so you can check your download.

### Build it yourself

You need [Rust](https://rustup.rs) and a linker. The author builds with the
`stable-x86_64-pc-windows-gnu` toolchain and MinGW-w64. The default MSVC toolchain with Visual
Studio Build Tools is untested.

```powershell
git clone https://github.com/rajangohil99/evtxpress
cd evtxpress
cargo build --release
.\target\release\evtxpress.exe
```

### Start it

Start it alone, or with a file or log name and a filter:

```powershell
evtxpress.exe C:\temp\System.evtx
evtxpress.exe Application "level:error after:1d"
```

You can also drop an `.evtx` file on the window, or use **Open file** and **Open log**. The
Security log needs administrator rights. Evtxpress offers to restart as administrator and keeps
your filter.

## 🔎 Find it fast: common Windows event IDs

| You are looking for | Log | Type this |
|---|---|---|
| Failed logins | Security | `id:4625,4768,4771,4776 level:failure` |
| Account lockouts | Security | `id:4740` |
| Password changes and resets | Security | `id:4723,4724` |
| Someone cleared the Security log | Security | `id:1102` |
| Unexpected reboots and blue screens | System | `id:41,1001,6008` |
| Service crashes | System | `id:7031,7034` |
| New services installed | System | `id:7045` |
| Program crashes and hangs | Application | `id:1000,1002` |

The **Filter ▼** menu has more exact versions of these, one click each.

## 🧠 Why it is fast

1. **It skips the slow API.** Windows hands out events in small batches. With administrator
   rights, Evtxpress reads the log file itself, over the network too.
2. **It uses your CPU cores.** Several threads read and decode the log at the same time.
3. **Rows come first.** You see the events at once, and the message texts fill in behind them.
4. **It stays honest.** Windows may be writing to the file during the read. Evtxpress checks the
   checksums of each block and gets whatever is missing from the Windows API.

Evtxpress opens logs read-only. It cannot change or clear them.

## 🖥️ Read event logs from a remote server

Click **This computer** to connect to a server, then pick a log and how far back to read.

- **Sign-in:** Evtxpress uses your Windows sign-in, so there is no password to type. If your admin
  account is a different one, start Evtxpress as that account:
  `runas /netonly /user:DOMAIN\admin evtxpress.exe`
- **Use another account** asks for a user and password instead. A server outside a domain needs
  this, with `SERVER\user`. The password is not written to disk.
- **Speed:** with an administrator account, Evtxpress reads the log's file through the server's
  `ADMIN$` share (TCP 445). A 20 MB log takes about 0.4 s on a local network. Windows 11 and
  Server 2022 or later compress the transfer. Without access to the share, Evtxpress uses the event
  log service, which sends 6,000 to 13,000 events per second. That also happens for logs that were
  moved out of the Windows folder.
- **Rights:** the account must be in the server's Event Log Readers group, or an administrator.
- **Firewall:** the server must allow its "Remote Event Log Management" rules (TCP 135 and the
  dynamic RPC ports).
- Evtxpress closes its connection to `ADMIN$` when you close the window or connect elsewhere. If it
  crashes, the connection stays until you sign out or run `net use \\SERVER\ADMIN$ /delete`.
- **Security tools may notice.** Reading the Security log over `ADMIN$` can look like an intruder,
  and it can add sign-in and share-access events. Tell your security team first.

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
unexpected reboots. If a filter belongs to another log, Evtxpress opens that log on the same
computer. An open file stays open. To keep your own filter, type it, open the list, name it and
click **Save**. Saved filters are in `%APPDATA%\Evtxpress\filters.txt`. The ready-made ones are in
`src/filters.rs`.

Keys: Ctrl+F search, Ctrl+O open, F5 reload, arrows, Page Up/Down, Home and End.

## Live view

Open a log, then click **Live view**. The table empties and shows only events that arrive
from then on, checked every 3 seconds. Search, filters and export work as usual. **Stop** keeps
the events on screen, and **Reload** brings back the whole log.

## Export to CSV

**Export CSV** writes the rows that match, in the order shown. Text that a spreadsheet could
run as a formula gets a leading apostrophe.

## Good to know

- The table and Search build messages from the provider's template and the raw values. Windows
  translates some codes, so the table may say `status 0` where the detail pane says
  `STATUS_SUCCESS`. Search and CSV use the table's version.
- If this computer lacks the provider that wrote an event, Evtxpress asks the connected server.
  If that fails too, you see the event data instead.
- Message texts arrive a moment after the rows. Export waits for them.
- Logs of this computer load fastest if Evtxpress runs as administrator, because it can then read
  their files.
- Rows stay in memory in compact form. The XML is read when you select an event.
- A live log is a snapshot unless Live view is on. Press F5 to read it again.
- Without a graphics card, as on most servers and VMs, Evtxpress drops striped rows and animations
  to stay usable. Running it on your own PC and connecting to the server is smoother.
- To show user names, Windows looks up account IDs. On a domain computer it may ask a domain
  controller.
- The log format allows blocks without a checksum. Evtxpress trusts those as they are.

## Tests

```powershell
cargo test
$env:EVTXPRESS_LOG = 'C:\temp\System.evtx'; cargo test --release -- --ignored --nocapture
```

The second command measures load time, memory and search time on a log of your choice. For a
server, also set the variables named above `measure` in `src/load.rs`. `EVTXPRESS_API=1` leaves the
`ADMIN$` share out.

## Code

| File | Job |
|---|---|
| `src/main.rs` | window, background jobs, sorting |
| `src/load.rs` | reads files and live logs, loads one event's details |
| `src/raw.rs` | reads a live log from its file, the fast way |
| `src/event.rs` | compact rows, XML to row, message templates |
| `src/query.rs` | filter language |
| `src/filters.rs` | ready-made and saved filters |
| `src/winevt.rs` | Windows Event Log API and `ADMIN$` connection, all the unsafe code |
| `src/csv.rs` | export |

## ⭐ Did it save you time?

Star the repo, so the next admin with a slow log finds it. Bug reports are welcome in Issues.
Remove names and addresses from any log you attach.

## License

[0BSD](LICENSE): use, change, sell or share it for anything, with no conditions. The libraries it
is built with keep their own licenses.
