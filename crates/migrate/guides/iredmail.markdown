# iRedMail source

Vandelay reads an iRedMail server in two ways: the mail over IMAP and ManageSieve through a Dovecot master user, and the domains, accounts, password hashes, quotas, aliases and forwardings from the `vmail` database, which it queries with the `mysql` or `psql` client on the server. The MariaDB and PostgreSQL backends are supported; for an OpenLDAP backend, list the accounts in a CSV file and use the generic IMAP source.

1. Create a master user. iRedMail's Dovecot already reads master users from `/etc/dovecot/dovecot-master-users` with the separator `*`. After installation the file holds at most the `sogo_sieve_master` master user that iRedMail adds for SOGo; leave that line in place. Generate a hash, append a line to the file and reload Dovecot:

   ```sh
   doveadm pw -s SSHA512
   echo 'vandelay@not-exist.com:<the hash printed above>' \
       >> /etc/dovecot/dovecot-master-users
   systemctl reload dovecot
   ```

2. To carry Sieve filters, set {{field:source.sieve}}. iRedMail binds ManageSieve to `127.0.0.1:4190`, so either run vandelay on the mail server or change the `address` setting of the `inet_listener sieve` block in `/etc/dovecot/dovecot.conf`, reload Dovecot and allow port 4190 from the vandelay host in the firewall. Without it the filters are not migrated.
3. Set {{field:source.imap}} to the IMAPS address of the server (port 993), {{field:source.master.name}} to `vandelay@not-exist.com` and {{field:source.master.password}} to a reference to its password. The separator `*` is the default of {{field:source.master.form}}.
4. Set {{field:source.host.kind}} to reach the mail server as root, on this machine or over SSH, and {{field:source.sql.engine}} to its database server.
5. Set {{field:source.sql.database}}:
   - MariaDB: `vmail`. The client signs in with `/root/.my.cnf`, which the iRedMail installer writes.
   - PostgreSQL: a connection string for the read-only `vmail` role, such as `dbname=vmail user=vmail host=127.0.0.1`. Only the keys `dbname`, `user`, `host`, `port`, `sslmode` and `connect_timeout` are accepted, without quotes; a password is refused, so it never lands in the plan or on the command line. root has no PostgreSQL role, so copy that role's password line from the `postgres` user's `.pgpass` (`/var/lib/postgresql/.pgpass` on Debian and Ubuntu, `/var/lib/pgsql/.pgpass` on Red Hat and its clones) to root's: `grep ':vmail:' /var/lib/postgresql/.pgpass > /root/.pgpass` and `chmod 600 /root/.pgpass`.
6. To carry SOGo calendars and address books, pick an existing mailbox to read them, for instance `postmaster@example.org`, and make it a SOGo superuser. In `/etc/sogo/sogo.conf`, replace the commented `//SOGoSuperUsernames = ();` line with `SOGoSuperUsernames = ("postmaster@example.org");` and restart SOGo with `systemctl restart sogo`. Then add it to the plan, with the web address of the server (vandelay appends `/SOGo`) and a reference to that mailbox's own password. The Source: access form has no field for it: on the host, add the section to `plan.toml` in the project directory and run `vandelay migrate plan reload`; in the web UI, open **Plan**, download plan.toml, add the section with `password = "ask"` and upload it again:

   ```
   [source.sogo]
   url = "https://mail.example.org"
   user = "postmaster@example.org"
   password = "env:SOGO_PASSWORD"
   ```

   The superuser reads every mailbox over CalDAV and CardDAV, in every domain, and gets full rights on all of them, so put the line back and restart SOGo when the migration is done. The address must be https, with the same host name as {{field:source.imap}} when the certificate is pinned, because the pin applies to that host only. Pre-flight signs in once as the superuser and stops if SOGo refuses it. During the migration each job signs in at most once: after a refusal, the rest of that job's accounts record a loss without trying again. Check the password and the `SOGoSuperUsernames` line, then run again. The SOGo address is part of the source's identity: add `[source.sogo]` before the first work is admitted, because adding, removing or changing it afterwards is refused like any other change of source. Without `[source.sogo]`, each account records a loss for its calendars and address books, and pre-flight names that loss for its sample accounts. When the plan migrates neither calendars nor contacts, vandelay never contacts SOGo and records no SOGo loss, whether or not `[source.sogo]` is present.

## Data vandelay reads

Vandelay runs `SELECT` queries only, on the tables `domain`, `alias_domain`, `mailbox`, `forwardings`, `maillists`, `alias`, `moderators`, `share_folder`, `anyone_shares`, `sender_bcc_user`, `sender_bcc_domain`, `recipient_bcc_user`, `recipient_bcc_domain`, `sender_relayhost` and, for mailbox sizes, `used_quota`. These queries write nothing on the source.

With `[source.sogo]`, vandelay reads each active mailbox's `Calendar/` and `Contacts/` folders over DAV as the superuser, by its full address. It sends only read requests, but SOGo creates the personal calendar, the personal address book and a profile row in its `sogo` database (`sogo_folder_info`, `sogo_user_profile`) the first time any user opens a mailbox that has never used SOGo. For an active mailbox that SOGo does not resolve, it creates the same rows for its `anonymous` user instead. These rows stay on the source. If that matters, back up the `sogo` database first. Folders a mailbox subscribed to, or that another user shared with it, belong to their owner and are not migrated under the subscriber; each is a loss. A disabled mailbox is not read: SOGo does not resolve it, and it records a loss.

Each query's output is capped at 64 MiB. That holds about 100,000 mailboxes; a larger server fails discovery with an error instead of being read in part.

It follows the same rules as iRedMail's Postfix and Dovecot queries:

- an active domain is migrated with its alias domains and catch-all address;
- a mailbox keeps its password hash and display name, and its quota (set in MB in iRedMail) is applied on Stalwart;
- a mailbox that is disabled, or that sits in a disabled domain, is created on Stalwart as disabled;
- a per-account alias address becomes an alias of that account, and a mail alias account with several members becomes a mailing list.

A mailbox disabled at discovery is created disabled on Stalwart. Dovecot refuses a disabled mailbox even to the master user, so while it is disabled a run copies none of its mail and records a loss; what an earlier run copied stays. To copy its mail, enable the mailbox in iRedAdmin and run again. For a mailbox disabled after discovery pre-flight also warns: run discovery again.

## Data not migrated

Pre-flight lists each of these as a loss:

- forwarding of a mailbox to other addresses; recreate it as a redirect rule on Stalwart. The loss says whether the source also kept a local copy;
- mlmmj mailing lists, with their subscribers and archives;
- automatic BCC (`sender_bcc_*`, `recipient_bcc_*`) and per-sender relay hosts;
- backup MX (relay-only) domains, and the aliases, forwardings and catch-all of a disabled domain;
- a domain whose `transport` sends its mail elsewhere (anything other than `dovecot`, such as `smtp:[10.0.0.5]:25`), with its mailboxes, aliases, forwardings and catch-all: it is not created as a local domain, so set up that routing on Stalwart;
- a mailbox with its own `transport`: it is migrated, but Stalwart delivers its mail locally;
- the mail of a mailbox whose IMAP access is turned off, and the Sieve filters of a mailbox whose Sieve access is turned off. Over TLS the columns are `enableimapsecured` and `enablesievesecured`; over a cleartext connection, `enableimap` and `enablesieve`. Turn them on for the migration to carry them;
- the allowed networks of a mailbox (`allow_nets`), and turned-off sending (`enablesmtpsecured`, which iRedMail checks for SMTP AUTH over TLS) or delivery (`enabledeliver`);
- the sender restrictions of a mail alias (`accesspolicy` other than public) and moderators, which iRedAPD enforces: Stalwart accepts mail for those addresses from anyone;
- shared IMAP folders (`share_folder`, `anyone_shares`);
- a domain, alias domain, mailbox, forwarding address or catch-all that the migration refuses for how it is stored: one with a final dot, with upper-case letters outside ASCII or, on PostgreSQL, with any upper case. Some of these may still work on the source; MariaDB, for instance, may match letters outside ASCII regardless of case. The same applies to a mailbox or forwarding address whose domain is neither the one in the row's `domain` column nor an alias domain of it: iRedMail may still deliver to it, but it is refused so that no row takes over another domain's address. The loss names the table, row and value; correct the row on the source or create the address on Stalwart if it is wanted;
- an alias domain (`alias_domain`) whose alias is itself a domain in `vmail.domain`: it is never migrated as an alias of another domain, and the loss names the table, row and value. That domain is handled only as its own `vmail.domain` row says: an active domain is migrated as a domain of its own, while a disabled, backup MX or relay domain gets a loss of its own and is not migrated as an active domain.

These are not migrated and not reported:

- the global Sieve filter that runs before every user's filters (`/var/vmail/sieve/dovecot.sieve`);
- DKIM keys; with `provisioning.dkim` on import, Stalwart generates new keys whose DNS records must be published before mail is sent from Stalwart;
- other per-account settings of iRedAdmin, such as the remaining per-service flags, domain administrators and account expiry.
