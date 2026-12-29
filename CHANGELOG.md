# Change Log

All notable changes to this project will be documented in this file. This project adheres to [Semantic Versioning](http://semver.org/).

## [2.0.5] - Unreleased

### Changed
- Maildir: messages are archived in the order of their file names, which for most servers is the order of delivery, instead of the order in which the file system lists them. The numbers and rows of `vandelay inspect <archive> email` are now the same on every machine; existing archives keep the numbers they have

### Fixed
- Migrate: when Stalwart refuses an account, group, list, resource or domain, the error of the provisioning step now quotes the first refusal instead of only counting them, and every refusal is written to the audit log (`vandelay migrate audit`), where it stays after a later run succeeds (fixes #77)

## [2.0.4] - 2026-12-27

### Fixed
- Export: an archive with very many different messages under one match key (typically messages without a `Message-ID` that also share sender, subject, date and recipients) kept a CPU core busy for hours before the first email was sent, because every message was compared with all earlier ones under that key; they are now looked up through an index (fixes #75)
- Maildir: messages that Dovecot stores compressed (`mail_compress`, formerly the `zlib` plugin; gzip, bzip2, zstd and lz4) were archived as the compressed bytes, without headers or a match key, and exported as unreadable emails; they are now decompressed, and one that cannot be is reported as failed. Import an affected Maildir into a new archive, as messages already archived are not read again (fixes #76)
- CalDAV and Google Takeout: events whose time zone has a name only the source knows (for example `TZID:Custom` with its own `VTIMEZONE`) lost their time zone, so clients showed them in the viewer's local time and a series ending at a UTC time could lose its last date; the zone is now replaced by the IANA zone with the same rules. When none matches, the event is kept as before and a warning per calendar names the zone and the number of events. Events already on the target are not changed: delete them there, import the source into a new archive and export it again

## [2.0.3] - 2026-12-18

### Changed
- Migrate: an account's IMAP copy opens at most `advanced.threads` fetch connections (still 4 at most), so `advanced.threads = 1` copies over one connection

### Fixed
- IMAP: importing a large folder could grow memory to the size of the folder and get the process OOM-killed (`migrate run` and `import imap`), because fetched messages queued without limit while the archive writer caught up; the queue now holds a couple of messages per fetch connection
- Microsoft Graph: calendars shared with a mailbox (a colleague's, a room's or an equipment mailbox's calendar that Exchange keeps a synced copy of) were copied as the mailbox's own calendars, duplicating events of the default calendar and failing on the target with `An event with UID ... already exists`; they are now left out and named in a warning, as for Google, and come from their owner's mailbox when it is migrated (fixes #72)
- Export: archived copies that share a Message-ID but differ in content (the same message delivered twice with different `Received` headers, or a sent message and its mailing list copy) were exported as one message, so only one of them reached the target and the run reported no failure; each distinct copy is now created, and a re-export of a target written by an earlier version creates the copies it is missing (fixes #73)
- Web UI: saving a form where one field hides another that was also filled in was refused with `... does not apply with the current choices` (for example an IMAP user address together with the master password field, the only password field shown before a user is set); the hidden input is now dropped with a warning and the rest is saved, as in the TUI (fixes #74)

## [2.0.2] - 2026-12-10

### Fixed
- Zimbra: reading account settings failed on Zimbra releases older than 8.7.8 (`GetAccountRequest`: requested attribute is not on account), so the account copy failed and nothing reached the target; attributes the source does not know are now left out (fixes #71)
- Microsoft 365 and Google Workspace: the archive step read every category (OneDrive files, calendars, contacts) even when the migration plan turned it off; the plan's data selection now narrows what is read from Microsoft Graph and Google

## [2.0.1] - 2026-12-03

### Fixed
- Microsoft Graph: calendar events from external organizers (for example Google Calendar invitations) were archived with the Exchange GlobalObjectId as `uid`, so later updates and cancellations from the organizer created duplicates; the original iCalendar UID carried inside the GlobalObjectId is now used (fixes #69)

## [2.0.0] - 2026-11-28

### Added
- `vandelay migrate`: migrates a whole mail server, or a single account, into Stalwart: discovery, pre-flight checks, provisioning, copy, delta passes, cutover through the migration proxy or by DNS, verification, report and finish. Sources: IMAP servers, Docker Mailserver, iRedMail, mailcow, Mailu, Modoboa, Mail-in-a-Box, Zimbra, Exchange Server, Microsoft 365 and Google Workspace, each with a setup guide (`vandelay migrate guide`).
- `vandelay tui` (interactive console) and `vandelay serve` (web UI) for running migrations.
- Migration reports (JSON, HTML), user export (CSV, JSON, LDIF) and encrypted temporary password export.
- Master-user sign-in for IMAP and ManageSieve (`--auth-as`); app-only sign-in for Exchange Graph and EWS.
- TLS certificate pinning by SHA-256 fingerprint; untrusted certificates are reported with their fingerprint.

### Changed
- Archives written by vandelay 1.x are not compatible with 2.0 and are refused: import into a new archive.

## [1.1.0] - 2026-11-16

### Changed
- Code cleanup and refactoring.

### Fixed
- Export: emails whose stored match key differed from the target's own parse (for example two `Message-ID` headers) were imported again on every run; an unmatched email is now checked with `Email/parse` against the target before import

## [1.0.16] - 2026-11-11

### Fixed
- MS Exchange EWS: 
    - Exchange 2019 servers (version 15.2) were addressed with the schema version `Exchange2019`, which does not exist, so every call was refused once and sent again as `Exchange2016`; they are now addressed as `Exchange2016`, and once a server has refused a schema version, the client no longer goes back above the one it accepted (fixes #64)
    - MS Exchange EWS and Graph: Outlook categories were stored as message keywords with only their case lowered, so `Project review` or `Congés` gave keywords JMAP does not allow; they now go through the same reduction as IMAP `--mime-keywords` (`Catégorie Rouge` becomes `cat_gorie_rouge`) and are deduplicated. A read-receipt request no longer adds the unregistered `$notified` keyword (fixes #65)
    - all-day events, the exceptions of all-day series, and contact birthdays and anniversaries landed one day early east of UTC, because EWS sends them as UTC instants and only the date part was kept; the date is now taken in the event's time zone (UTC for contacts), rounded to the nearest midnight. Items already in an archive are only corrected when they change in the source mailbox, so re-import into a fresh archive (fixes #59)
    - Outlook's "no date" (year 4500 or later) was imported as a real date; such contact anniversaries are dropped and such calendar items are skipped. Archives imported with an earlier version keep the ones already stored, so re-import into a fresh archive (fixes #66)
    - hidden system folders (`PR_ATTR_HIDDEN`, such as `Recipient Cache`, `GAL Contacts` or `Yammer Root`) were imported as address books and mailboxes; they are now skipped together with their subfolders (fixes #61)
    - a mail folder under a calendar or contacts folder was filed at the top level on the first run, but on later runs took the local id of that calendar or address book as its parent, giving an unrelated parent or a FOREIGN KEY error that stopped the import; a mail folder is now filed under its nearest mail ancestor on every run (fixes #63)
    - an organizer, attendee, recipient or distribution list member picked from an address book carries that contact's ItemId, which replaced the ItemId of the event, message or list, causing `UNIQUE constraint failed` errors; FindItem dropped `Task` and `PostItem` entries and gave their ItemId to the item listed before them; and one item that failed to parse or store aborted the rest of its folder. Only the item's own ItemId is used now, every listed item is kept, and a failing item is logged and counted while the folder goes on (fixes #60)
    - event attachments were never imported because `item:Attachments` was not requested; the mailbox owner's own response (`MyResponseType`) and the event's sensitivity were not requested either, so accepted meetings came out as `needs-action` and private events lost their `privacy`. All three are now imported (fixes #67)
    - a folder without a `FolderClass` (such as Outlook's `(This computer only)` contacts folders) was always imported as a mailbox, and contacts, appointments, tasks, notes and journal entries found in mail folders (typically Deleted Items) were stored as emails; a class-less folder now takes its kind from the classes of a few of its items, and mail folders skip `IPM.Contact`, `IPM.DistList`, `IPM.Appointment`, `IPM.Task`, `IPM.StickyNote` and `IPM.Activity` items, with a count per class in the log (fixes #62)
- MS Exchange Graph:
    - all-day events, the occurrences and exceptions of all-day series, and contact birthdays landed one day early east of UTC when Graph returned them as UTC instants rather than at midnight, and every occurrence of such a series could be imported as deleted; a value that is not at midnight is now taken in the event's time zone (UTC for birthdays), rounded to the nearest midnight. Outlook's "no date" (year 4500 or later) is no longer imported as a birthday, a recurrence end or an event (#59, #66)

### Changed
- Release builds: the `x86_64` and `aarch64` musl binaries are built with `cargo-zigbuild` like the other musl targets, so a release no longer depends on installing `musl-tools` from the Ubuntu package mirrors; dependency installation is retried

## [1.0.15] - 2026-11-08

### Added
- IMAP: `--mime-keywords` imports the phrases of the `Keywords:` header as JMAP keywords, which is how Exchange exposes categories over IMAP (#55)

### Fixed
- Maildir: folder names stored in modified UTF-7 (`.&AOk-t&AOk-`, `.R&-D`) are decoded (`été`, `R&D`); folder selection and role guessing use the decoded name
- MS Exchange EWS: with Basic or delegated OAuth authentication, `--mailbox` naming another mailbox (one the signed-in user has FullAccess to) still imported the signed-in user's own mailbox; folders are now addressed in the mailbox given by `--mailbox`

## [1.0.14] - 2026-11-01

### Added
- A `Dockerfile` that builds a static image running as `nobody`, with the archive directory mounted at `/data` (#20)

### Changed
- README: the export section explains how an administrator exports into another user's account with `--account-name` (#34)

### Fixed
- JMAP, CalDAV, CardDAV, WebDAV, MS Exchange: HTTP requests had no timeout, so a connection that died mid-request hung the run forever; connecting, and each read or write, now times out after 5 minutes and the request goes through the normal retry path (fixes #53)
- Google Takeout: Portuguese (Brazil) system labels (`Caixa de entrada`, `Enviado`, `Com estrela`, `Categoria: ...` and the rest) were imported as plain folders instead of mapping to mailbox roles, keywords or being dropped like their English counterparts (fixes #50)
- Google Takeout: messages labeled neither `Opened` nor `Unread` were imported as unread; only `Unread` now marks a message unread (fixes #51)
- Google Takeout: contacts without a `UID` were stored once per contact group file; they are now keyed by their content, so each is stored once. Archives imported with an earlier version keep the old copies, so re-import into a fresh archive (fixes #52)

## [1.0.13] - 2026-10-25

### Added
- WebDAV, CalDAV, CardDAV: `--replace-source` removes other recorded sources of the same kind, and the items imported from them, before importing, so a moved share leaves a single tree in the archive.

### Changed
- JMAP: `FileNode` now follows `draft-ietf-jmap-filenode-18`: nodes are typed by `@type` (`File`, `Directory`, `SymLink`), the media type is read from and written to `mediaType`, and each node carries only the properties its type defines. Servers that implement a draft older than -15 (`nodeType`, `type`) are no longer supported.
- JMAP: the `executable` flag of a file is now imported and exported (existing archives gain the column on open).
- CalDAV, CardDAV, Google Takeout: an iCalendar or vCard parse failure now says what was wrong and quotes the offending line, instead of only "parse failed".

### Fixed
- MS Exchange EWS: `--auth-bearer` without an inline value required `--ews-client-id` even when the token was set in `VANDELAY_TOKEN`
- MS Exchange Graph: the device code flow did not request `Files.Read`, so the default run skipped OneDrive with a warning
- CalDAV, CardDAV: items with bare CR line breaks, as sent by Kerio Connect, failed with "icalendar parse failed" (fixes #48)
- JMAP: `--account-name` from an administrator session resolved the account from `accountIdForPrincipal`, which RFC 9670 defines as the requester's own account; the data account is now taken from the Principal's `accounts` map

## [1.0.12] - 2026-10-11

### Added

### Changed
- Export: emails are now uploaded in parallel and sent in `Email/import` batches sized by the server's `maxObjectsInSet`, instead of one at a time (fixes #41)

### Fixed
- IMAP: non-selectable (`\Noselect`, `\NonExistent`) parent folders were dropped and their children imported at the top level (fixes #47)
- JMAP: import held every blob of a 200-object page in memory, so large messages could exhaust memory (fixes #46)

## [1.0.11] - 2026-09-28

### Added

### Changed
- Replaced `base64` with `encodify`.

### Fixed
- IMAP: import failed after authenticating to Dovecot when a capability contained `:`, such as `IMAPSIEVE=sieve://...` (fixes #43)

## [1.0.10] - 2026-08-27

### Added
- MS Exchange Graph: 
    - OneDrive files import.
    - Graph contact photos, categories and IM addresses.
    - Graph event file attachments.

### Changed

### Fixed
- MS Exchange Graph: 
    - Import the default Contacts folder, recover series exceptions (fixes #39)
    - Graph deleted recurrence occurrences were not excluded.
    - `bySetPosition` was emitted on every Graph recurrence rule.
    - Graph read, flagged and category state was dropped.
    - A contact folder reachable by two paths aborted the run.
    - IM addresses were dropped on export for lacking a `uri`.
    - A redirect warning logged a OneDrive download credential.

## [1.0.9] - 2026-08-22

### Added

### Changed

### Fixed
- IMAP mailbox names were decoded as Latin-1 instead of UTF-8, so non-ASCII folders failed to SELECT (#32 #37).
- CalDAV discovery aborted when the given URL answered PROPFIND with 501 instead of trying the next discovery step (#35).
- An unparsable `receivedAt` dropped the whole email, and a `FileNode` without `nodeType` was skipped (#36).
- Maildir import took `received_at` from the file mtime, which does not survive a copy or restore (#38).
- An EWS recurrence `EndDate` carrying a UTC offset produced a malformed `until` and an unbounded series (#33).
- Export took the default calendar or address book away from a target account that already had one, and an archive could hold more than one default per type.
- Exchange participant addresses were replaced by a synthetic URN whenever `RoutingType` was not SMTP, and a Graph X500 reference was emitted as a malformed `mailto:` (#33).

## [1.0.8] - 2026-08-15

### Added
- A warning when the session advertises `apiUrl`, `uploadUrl` or `downloadUrl` on a different origin than the one connected to, naming both origins (#29).
- The per-type report is printed when a run aborts.

### Changed

### Fixed
- A transient `serverUnavailable` from `Email/import` permanently dropped that message from the migration instead of retrying it.
- The Exchange Graph importer stored a whole converted event as a `recurrenceOverrides` value (#31).
- Exporting a ContactCard carrying a photo blob failed against Stalwart, and a CalendarEvent enclosure sent as a `blobId` was silently dropped by the server; the bytes of both are now inlined as a base64 `data:` URI (#30).
- A connection failure against the session-advertised `apiUrl` was reported as a per-type partial failure (exit 5, "consistent and resumable") instead of aborting (#29).
- Session `apiUrl`, `uploadUrl` and `downloadUrl` given as relative references were used unresolved (#29).

## [1.0.7] - 2026-07-26

### Added

### Changed

### Fixed
- Improve verbosity (#4 #19).
- WebDAV import materialised the account root collection as a directory named after the account displayname (#18).
- Report user friendly error message when `urn:ietf:params:jmap:principals` is not supported and no accountId is provided (#21).
- Report which email failed to import when the blob is too large (#22).
- IMAP import failed with "LIST mailbox name missing" when a mailbox name is a purely numeric unquoted atom (#26).

## [1.0.6] - 2026-07-12

### Added

### Changed

### Fixed
- Self heal on `blobNotFound` errors when exporting data (#13).
- Mapping existing special mailbox fails after `alreadyExists` response (#17).

## [1.0.5] - 2026-06-27

### Added

### Changed

### Fixed
- Strict `RFC822.SIZE` == `BODY[]` length check discards good mail.

## [1.0.4] - 2026-06-21

### Added

### Changed

### Fixed
- Include correct JMAP capabilities in `using`.
- Failures are double-counted.

## [1.0.3] - 2026-06-15

### Added

### Changed

### Fixed
- Mailbox roles must be unique per archive (#8).
- Google takeout: Decode MIME-encoded values in `X-Gmail-Labels` (#7).

## [1.0.2] - 2026-06-11

### Added

### Changed

### Fixed
- IMAP: Import fails with `BAD` on servers that advertise `LIST-EXTENDED` without `SPECIAL-USE`.
- MS Exchange EWS: add support for version negotiation and other fixes (#6).

## [1.0.1] - 2026-06-04

### Added

### Changed

### Fixed
- MS Exchange Graph: duplicate ids and incorrect JSCalendar mapping issues.

## [1.0.0] - 2026-05-29

### Added
- Initial release.

### Changed

### Fixed
