# Security Policy

## Reporting Vulnerabilities

Please report security vulnerabilities via a private GitHub security advisory
or to the project maintainers directly. Do not open public issues for
unpatched vulnerabilities.

## Threat Model

PalmSync is a **cloudless LAN P2P** system. The primary threats are:

- Eavesdropping on workspace state (documents, URLs, screenshots, clipboard) on the local network
- Unauthorized nodes joining the session
- A malicious or malformed snapshot making the receiving machine run code
  (launching a program, opening a script with its interpreter, shell
  metacharacters in a URL or file name, path traversal on write)
- DoS via connection or message flooding, or dead links holding resources

## Security Measures (implemented)

| Layer | Measure |
|---|---|
| Authentication | **SPAKE2** password-authenticated key exchange (`shared::crypto`, handshake protocol 2): init (joiner's SPAKE2 message) → challenge (host's message + host key confirmation) → proof (joiner key confirmation) → result. Nothing on the wire allows offline password guessing; an active attacker gets one guess per connection (and connections are rate limited). **Mutual**: the joiner checks the host's confirmation before sending anything, so a look-alike host answering discovery is detected. Older (protocol 0/1) peers get an "update PalmSync" error |
| Transport | End-to-end AES-256-GCM of all post-handshake messages with **per-connection, per-direction** keys (HKDF-SHA256 from the SPAKE2 secret). Nonces are message counters: a replayed, reordered, dropped-then-injected or reflected message is rejected and the connection closed |
| Integrity | AES-GCM authenticated encryption tag (tamper ⇒ decrypt failure ⇒ connection closed) |
| Handshake limits | Every handshake step has a 10 s timeout and a 4 KB size limit; WebSocket messages are capped at 32 MB before authentication too |
| Input validation | Every snapshot is validated on both master and slave (`shared::validation`): path traversal, control characters, size limits (text 2 MB, binary 8 MB, screenshot 2 MB base64), strict base64, app-name charset, allowed app kinds, node-id charset. Project / document / folder / program paths must be local drive paths or `%VAR%\…` — **network, WebDAV and device paths are rejected** (merely checking `\\host\share` would send the user's NTLM credentials). URLs must be http(s) with a host, no `user:pw@`, no quotes/spaces/bidi characters |
| Restore: programs | A program path received from the other machine is **never executed**. It is only a hint, honoured only in portable form inside install folders (`%ProgramFiles%`, `%LOCALAPPDATA%`…, never the user's documents and never PalmSync's received-files folder); the receiver looks the app up itself (App Paths registry, known install folders, PATH), requires a matching executable name and a local drive path, refuses files carrying a Mark-of-the-Web, allows only a few known tools inside `%WINDIR%`, and never starts shells, script hosts, interpreters (incl. perl, php, ruby, deno, AutoHotkey…), installers or system tools (`brain::apps::may_launch`). A received **file** is handed to the "same app" only if PalmSync knows that app or this machine registered it for the file type; files that run code go only to a known editor |
| Restore: files | Files that run code when opened (`.exe .bat .cmd .ps1 .vbs .js .hta .py .lnk .msi .reg .docm .xlsm .iqy .appinstaller .diagcfg …`) are saved but, as text, only opened **in a text editor**; as binaries they are only shown in Explorer. The default program of any type is skipped if it is a shell/interpreter. Received files are written only under `Documents\PalmSync\Gelen Dosyalar`; names are sanitized the way Windows creates them (trailing dots/spaces, reserved device names, `:` streams, bidi/zero-width characters, length, depth). They get a Mark-of-the-Web (`Zone.Identifier`, ZoneId=3) so Office uses Protected View and SmartScreen applies — **if the mark cannot be written, the file is not opened** (only shown). A local copy is opened in place only if it is on a local drive and has the snapshot's file name |
| Restore: other handlers | When the file type has no default program, other programs registered for the extension are tried ("Open with" list). Each candidate's command must resolve to a program allowed by the same rules (no shells, `rundll32`, script hosts, installers, network paths); the file is opened with `ShellExecuteExW` + class, never by building a command line |
| Restore: no shell | URLs, files and folders are opened with `ShellExecuteW` and programs with `CreateProcess` — never through `cmd /C start`, so `&`, `|`, `^` in received data cannot become commands |
| Capture | PowerShell helpers get window titles/names through environment variables, never inside script text (a web page title cannot inject code). No screenshot is taken of password managers, credential/UAC prompts or private/incognito browser windows |
| Liveness | Slaves ping every 10 s and drop a link silent for 30 s; the master closes slaves silent for 45 s |
| DoS protection | Per-IP connection rate limit (10/min), per-node message rate limit (100/10s), 32 MB max payload, bounded handshake (see above) |
| Discovery | The UDP responder answers only private / link-local / CGNAT sources and reveals only the computer name, node id, port and version. Replies on the joining side are capped and sanitized; a host found by discovery is saved or followed only after it proves the password |
| Updates | The installer must carry a valid Authenticode signature (WinVerifyTrust) by the pinned PalmSync certificate, verified on the same locked file handle that is then launched; the published SHA-256 is checked too. Elevated fix-up scripts are locked and re-verified before the UAC prompt |
| Firewall | One inbound rule for `palmsync-daemon.exe` only, limited to `remoteip=localsubnet` |
| Clipboard | 10 MB size cap, private-key/API-key pattern detection with audit warning |
| Audit logging | `audit.log` records auth attempts, grab/drop syncs, and security events (rate limits, decrypt failures, invalid snapshots) |

## Privacy notes

- A GRAB sends a JPEG of the window in front. It contains whatever that
  window shows (other tab names, notifications inside the app…). It travels
  encrypted and only to the machines in your session.
- Nothing is uploaded anywhere; there is no server.

## Known Limitations / Roadmap

- [ ] Transport is WS + message-level E2EE, not WSS/TLS — metadata (message sizes, timing) is visible on the wire. Intentionally deferred: AES-256-GCM already provides confidentiality + integrity on the LAN, and WSS would add per-deployment cert distribution/pinning. Revisit for untrusted-network use.
- [ ] Binaries are signed with a self-signed certificate; SmartScreen reputation needs a commercial code-signing certificate.
- [x] Session keys are fresh for every connection (SPAKE2); the hosting password can be renewed from the Home window.
- [ ] The loopback UDP port the camera and the tray app use to send GRAB/DROP is not authenticated: another program **on the same computer** (including another signed-in user) can trigger a capture or restore.
- [ ] The tray app keeps the session password in `%LOCALAPPDATA%\PalmSync\config.json` for the daemon (readable by the same Windows user); saved passwords are additionally DPAPI-protected.

## Development Practices

```bash
cargo clippy --workspace --all-targets -- -D warnings   # 0 warnings policy
cargo audit                                             # dependency vulnerability scan
cargo test --workspace                                  # includes crypto tamper and restore-policy tests
```

- Logs never contain clipboard contents, file contents or passwords.
- The daemon runs as a normal user process started by the tray app; it needs
  no administrator rights.
