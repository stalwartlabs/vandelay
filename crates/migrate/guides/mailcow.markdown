# mailcow source

Vandelay reads a mailcow server in up to four ways: the domains, mailboxes, aliases, resources and DKIM keys from the mailcow API; the mail over IMAP and ManageSieve through mailcow's Dovecot master user; the password hashes, and the DKIM keys the API hides, from mailcow's own containers through host access; and the calendars and address books from SOGo over DAV. Only the API and the master user are required.

1. Create an API key for vandelay. In the mailcow admin interface, open the API settings, enable the read-only API and add the address of the machine that runs vandelay to its allow list; mailcow refuses a key from any other address. The read-only key is enough, because vandelay only sends read requests. Set {{field:source.url}} to the web address of the mailcow server, such as `https://mail.example.org` (vandelay adds `/api/v1` for the API), and {{field:source.api_key}} to a reference to the key.
2. Set up the master user, which lets vandelay sign in to every mailbox without the users' passwords. In `mailcow.conf`, set `DOVECOT_MASTER_USER` and `DOVECOT_MASTER_PASS`, then run `docker compose up -d` so Dovecot picks them up. mailcow appends `@mailcow.local` to the name, so a `DOVECOT_MASTER_USER` of `vandelay` signs in as `vandelay@mailcow.local`. Set {{field:source.master.name}} to that full name and {{field:source.master.password}} to a reference to its password. Vandelay reaches IMAP on port 993 of the server's host name unless {{field:source.imap}} names another address; to carry Sieve filters, also set {{field:source.sieve}}.
3. To carry the users' passwords, set {{field:source.host.kind}} to reach the mailcow host, on this machine or over SSH. Vandelay then runs `docker ps` and `docker exec` there to read the password hashes from the `mysql-mailcow` container. It also reads a domain's DKIM key from the `redis-mailcow` container when the API hides private keys (`SHOW_DKIM_PRIV_KEYS` off in mailcow's configuration). The account vandelay signs in as must be allowed to run `docker`, which on most hosts means root or the `docker` group; both can control every container, so use that account for the migration only. Without host access, each account gets a temporary password, and a DKIM key the API hides is not carried: the report names a loss for that domain.
4. To carry calendars and address books, pick an existing mailbox to read them, for instance `postmaster@example.org`, and make it a SOGo superuser. In `data/conf/sogo/sogo.conf`, set `SOGoSuperUsernames = ("postmaster@example.org");` and restart SOGo with `docker compose restart sogo-mailcow`. Then add it to the plan with a reference to that mailbox's own password. The Source: access form has no field for it: on the host, add the section to `plan.toml` in the project directory and run `vandelay migrate plan reload`; in the web UI, open **Plan**, download plan.toml, add the section with `password = "ask"` and upload it again. Do this before the first copy:

   ```toml
   [source.sogo]
   user = "postmaster@example.org"
   password = "env:SOGO_PASSWORD"
   ```

   Vandelay reaches SOGo at {{field:source.url}}. The superuser can read and change every mailbox's calendars and contacts, so remove the line and restart SOGo when the migration is done. Pre-flight signs in once as the superuser and stops if SOGo refuses it. Without `[source.sogo]`, each account records a loss for its calendars and contacts, and pre-flight names that loss for its sample accounts. When the plan migrates neither calendars nor contacts, vandelay never contacts SOGo and records no SOGo loss.

## Data vandelay reads

Vandelay reads the API endpoints for domains, alias domains, mailboxes, aliases, resources, mailbox groups, BCC maps, recipient maps and DKIM keys, with `GET` requests only. It writes nothing on the source.

- an active domain is migrated with its alias domains and catch-all address;
- a mailbox keeps its display name and quota, and its password hash when host access is set;
- an alias with one mailbox as its target becomes an alias of that account, and an alias with several targets becomes a mailing list;
- a resource becomes a Stalwart resource, and a mailbox group becomes a group with its members;
- the DKIM key of each domain is carried when `provisioning.dkim` is set to import.

## Data not migrated

Pre-flight lists each of these as a loss:

- mailbox forwarding: recreate it as a redirect rule on Stalwart. The loss names the targets and whether the source kept a local copy;
- the mail and Sieve scripts of an inactive mailbox, because mailcow refuses every login to it, the master user included. Enable it, or set it to login disallowed, and run again to copy them;
- the mail and Sieve scripts of a mailbox whose address holds a character mailcow's Dovecot refuses in a login name;
- BCC maps and recipient maps;
- sender permissions of mailboxes and mailbox groups, and the IMAP and SOGo folder sharing that mailbox groups grant;
- the aliases, mailing lists, groups, resources and catch-all of an inactive domain (its mailboxes are migrated disabled), backup MX relay domains, and inactive alias domains, aliases, resources and groups;
- a catch-all with more than one target, because Stalwart takes one;
- a DKIM key the API hides when no host access is set, and a key that mailcow's Redis no longer holds: set the key up again in mailcow's DKIM settings and discover again;
- calendars and contacts when the plan names no SOGo superuser, or when the mailbox is inactive;
- domains, mailboxes and aliases with an invalid name, in a domain that is not migrated, or with an address already taken by an object listed before them. The loss names the object and its value.
