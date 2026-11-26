# Google Workspace

The Google Workspace source reads the directory (users, aliases, domains, groups and calendar resources) through the Admin SDK and copies each user's mail with its Gmail labels, through the Gmail API by default or over IMAP if you choose. It signs in with a service account that has domain-wide delegation, so no user password is needed. It also copies each user's Gmail filters, forwarding, vacation reply and send-as addresses. It also copies each user's own calendars with their events, and their contacts. Drive files are not copied.

## Service account

1. In the Google Cloud console, create a project (or pick one) and enable the **Admin SDK API**, the **Gmail API**, the **Google Calendar API** and the **People API**, and the **Groups Settings API** if you grant the optional scope below. Without the Gmail API no user's mail (on the default route), filters, forwarding, vacation reply or send-as addresses are migrated. Without the Google Calendar API or the People API no calendars or contacts are migrated.
2. Create a service account in that project and add a JSON key to it. Keep the downloaded file safe: it signs in as any user of the domain.
3. In the Google Admin console, open **Security, Access and data control, API controls, Domain-wide delegation**, choose **Add new**, enter the service account's client id and grant these scopes:

{{google.scopes}}

With the IMAP route (below) also grant {{google.imap_scopes}}. The default Gmail API route does not need it: that scope opens every mailbox over IMAP with full access, while the Gmail API route reads with the read-only scope above.

Optionally also grant {{google.optional_scopes}}. `apps.groups.settings` reads each group's settings: who may post to it, whether it is a collaborative inbox and whether it keeps a message archive. The scope also allows changing those settings; vandelay only reads them. Without it every group becomes a list of its members that accepts mail from any sender, a collaborative inbox included, and each group is reported. `contacts.other.readonly` reads each user's Other contacts, the addresses Gmail saved from mail the user exchanged; they are copied into a second address book named Other contacts. Without it they are not migrated and each user is reported.

Delegation can take some minutes to apply. Until then the access check fails with a hint about domain-wide delegation.

## Settings

- {{field:source.service_account}}: a reference to the JSON key file (`file:PATH` or `env:NAME`), never the key itself. `ask` is refused: the key spans several lines and cannot be typed at a prompt.
- {{field:source.admin}}: the address of a **super administrator**. The directory is read on that person's behalf, and an administrator whose role covers only some organisational units would see only part of it, so any other administrator is refused.
- {{field:source.route}}: `api` (the default) reads mail through the Gmail API; `imap` reads it over IMAP. The two routes build different folder trees (IMAP keeps Sent Mail, Drafts, Spam and Trash under a `[Gmail]` folder, the Gmail API puts them at the top level), so the route is fixed once the migration has started: to change it, start a new project. The new project does not remove the folders the first route already copied to the target, so the same mail would appear under both layouts: point it at accounts that are still empty, or empty them first.

## Migration behaviour and limits

- Suspended and archived users are migrated as disabled accounts. Users without a Gmail mailbox are reported as losses.
- A group with a collaborative inbox becomes a group with a mailbox; any other group becomes a list of its members. Posting restrictions and group archives are not migrated and are reported. Without the optional Groups Settings scope these are not read, and each group is reported instead.
- Google gives calendar resources addresses under `resource.calendar.google.com`. Each one is proposed an address in the primary domain, made from its name (for example `board-room@example.com`). Change it with an account override before provisioning when the name gives an unwanted address.
- Gmail limits IMAP downloads to about 2,500 MB per user per day, and vandelay keeps to the same daily budget on the Gmail API route. Large mailboxes therefore take several days, and the run pauses and resumes them on its own. The Gmail API also limits each user to about 100 full messages a minute, so a mailbox of 100,000 messages takes about 17 hours on that route.
- Google Chat messages are not migrated. The Gmail API route counts them as skipped and reports them once per account; the run log gives their number.

## Gmail settings

- Filters become mail rules. A label becomes the folder of the same name, and skipping the inbox moves the message to the folder the import archives unlabelled mail into. A filter whose label is not in the archive (for example a label kept out by the folder filter) migrates without that action, and the loss names the label.
- Forwarding becomes a forwarding rule placed before the filters. Stalwart forwards each message through at most one rule, so when the forwarding setting and a forwarding filter match the same message only the first forwards it; this is reported once per account.
- Forwarding and forwarding filters are migrated as each user set them, without Gmail's spam exception and whatever the domain's forwarding policy says. If the domain blocks automatic forwarding, turn off forwarding in the data choices.
- A vacation reply limited to contacts or to the organisation is migrated turned off with its text and dates, because Stalwart replies to every sender. Turn it on by hand where a reply to everyone is fine.
- Send-as addresses that are not verified in Gmail and mail delegates are reported, not migrated.

## Calendars and contacts

- Each user's primary calendar and the secondary calendars the user owns are copied with their events, recurring series, changed and cancelled occurrences, reminders and colours. Calendars shared with or subscribed by the user (a colleague's calendar, holidays) are not copied from that user; a shared calendar comes from its owner's account if the owner is migrated. The run warns with their names; they are not reported as losses.
- Birthday events are not copied, since the birthday stays on the contact; they are counted in a warning. Working location entries are not copied either; they are reported once per account. The run log gives their number.
- Event attachments are Drive links; they are copied as links, not as files, and open only for people Drive lets in.
- Contacts are copied into an address book named Contacts, with their labels as keywords and their photos. A photo Google cannot serve is left out and counted in a warning.
- When calendars and contacts are both turned off in the data choices, nothing is read from Calendar or People.
