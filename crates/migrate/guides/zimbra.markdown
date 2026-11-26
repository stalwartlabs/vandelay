# Zimbra source

Vandelay reads a Zimbra server as an administrator: the accounts, aliases, lists, domains and mail settings from the admin SOAP service, the mail over IMAP by signing in as the administrator on behalf of each user (and, for accounts that are not active or have IMAP turned off, over the mailbox service with the administrator's sign-in instead), the calendars and contacts over CalDAV and CardDAV through a delegated sign-in for each user, the Briefcase files over the mailbox service, and, through host access, the password hashes and DKIM keys. It writes nothing on the source apart from the sign-in record Zimbra keeps on an account for each delegated sign-in (`zimbraAuthTokens`).

1. Set {{field:source.url}} to `https://<zimbra host>:7071/`, the admin SOAP service. Mail requests go to the mailbox service, by default the same host without the port (`https://<zimbra host>/`, port 443), because Zimbra refuses mail requests on port 7071. Set {{field:source.mail}} only when the mailbox service is reached elsewhere.
2. Set {{field:source.imap}} to `imaps://<zimbra host>` (port 993), the IMAP service of the mailbox server.
3. Set {{field:source.admin}} to the full address of a global administrator, for example `admin@example.org`; a bare name such as `admin` in a hand-written plan works for the connector, but the source step asks for the full address the next time it is edited. Set {{field:source.master.password}} (the `password` key under `[source]` in `plan.toml`) to a reference to its password. Vandelay only reads through the admin account: the admin SOAP requests are read-only, and the IMAP sessions sign in as the administrator on behalf of each user.
4. Set {{field:source.host.kind}} to reach the Zimbra server over SSH as the `zimbra` user (for example `zimbra@mail.example.org`), or on this machine. Vandelay runs `zmprov -l` read-only queries there to read the password hashes and the DKIM keys, which the admin SOAP service does not return. Without host access, accounts get temporary passwords and the DKIM keys are not carried.
5. With a pinned admin certificate, mail SOAP goes to https://<admin host>/ (port 443) and must present the same certificate; otherwise set source.mail and use a verifiable certificate. The pin covers every port of the admin host, IMAP on 993 included, so on a single-host Zimbra the admin, mailbox and IMAP services must all present the pinned certificate; a mailbox service or an IMAP service on another host is not covered by the pin and needs a verifiable certificate.

## Data vandelay reads

- every account with a mailbox, its aliases and, through host access, its password hash;
- domains, alias domains and catch-all addresses for a local domain;
- distribution lists with their members;
- the DKIM keys, through host access, carried when `provisioning.dkim` is set to import;
- mail over IMAP; for an account that is not active, or that has IMAP turned off by the administrator or by the user, mail is read over the mailbox service (folder list, message search and each message's original form) with the administrator's sign-in, which leaves the account's last sign-in unchanged;
- calendars and contacts over CalDAV and CardDAV, when they are selected; a calendar or address book that another account shared and this account mounted is copied only with its owner's account, never under the account that mounted it;
- Briefcase files over the mailbox service with the administrator's sign-in: every Briefcase folder becomes a folder and every document its current version, and a Briefcase folder that another account shared and this account mounted is not read; a document changed on the source after it was first copied is not copied again, older versions are not carried, and a file larger than 256 MiB is not copied (the run reports it as failed each time);
- the mail filters (`zimbraMailSieveScript`), forwarding, including forwarding an administrator set for the user, and the out-of-office reply.

## Data not migrated

Pre-flight lists each of these as a loss:

- personas (identities) and signatures: the loss is listed for every account, since vandelay cannot tell which accounts have any; recreate those that exist on Stalwart;
- the outgoing mail filters, the separate out-of-office reply for external senders, the setting that suppresses it, and the out-of-office reply interval;
- filter rules that Stalwart cannot express, one by one; the rest of the script is carried;
- an alias, list member, domain or catch-all that is not valid, and a domain that forwards all of its mail elsewhere;
- password hashes and DKIM keys without host access, and the hash of an account that the account list names more than once.

If Zimbra grants a delegated sign-in a shorter lifetime than asked (`zimbraAuthTokenLifetime`), the run log warns, and calendars and contacts reached after it ran out fail for that run and are read again on the next.

## Account status and IMAP access during the migration

Leave each account's status (`zimbraAccountStatus`) and IMAP access (`zimbraImapEnabled`, `zimbraPrefImapEnabled`) as they are until its migration is complete. They decide whether its mail is read over IMAP or over the mailbox service, and mail read the two ways cannot share an account's archive. If a change moves the account's mail from one way to the other after it was first copied, the account fails with an error that says so. Put the setting back and run again, or, before the switch, choose Re-run from scratch to copy the account's mail again the new way; from the switch on, only putting the setting back helps.
