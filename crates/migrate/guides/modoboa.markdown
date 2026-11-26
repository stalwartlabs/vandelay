# Modoboa source

Vandelay reads a Modoboa server in three ways: the mail over IMAP and ManageSieve through a Dovecot master user; the domains, mailboxes, aliases and forwards from the Modoboa database, which it queries with the `psql` or `mysql` client on the server; and the DKIM keys, Radicale calendars and address books and the Maildirs of disabled mailboxes from files on the server.

1. Choose the master user: an active Modoboa account flagged as master user (`core_user.master_user`), which Modoboa's Dovecot lets sign in to every mailbox. Dovecot matches it by its email address, not its username, and so does vandelay: any other name is refused.
2. Set {{field:source.imap}} to the IMAPS address of the server (port 993), {{field:source.master.name}} to that account's email address and {{field:source.master.password}} to a reference to its password. To carry Sieve filters and automatic replies, also set {{field:source.sieve}}.
3. Set {{field:source.host.kind}} to reach the server as root, on this machine or over SSH. Calendars, address books and the Maildirs of disabled mailboxes are read only when vandelay runs on the Modoboa host (local host access); over SSH each account that has them gets a loss instead. If you sign in as a user other than root, give that user read access to the DKIM key files that `admin_domain` names (for example `/var/lib/dkim/<domain>.pem`, through a read-only ACL such as `setfacl -m u:<user>:r <file>`). Keys are carried only in a server-scope project; discovery checks in every project that each key can be read. If vandelay cannot read a domain's key, it does not carry it and the report names a loss for that domain; in a server-scope project Stalwart then generates a new key, so publish its DNS record before mail is switched, while an account-scope project leaves DKIM to you.
4. Set {{field:source.sql.engine}} and {{field:source.sql.database}}. The default is PostgreSQL with the database `modoboa`. A read-only role is enough: vandelay only runs `SELECT`. For PostgreSQL give a connection string such as `dbname=modoboa user=vdread host=127.0.0.1`, with the role's password in root's `~/.pgpass`; a password in the string is refused. For MariaDB give the database name; the client signs in with `/root/.my.cnf`.

## Data vandelay reads

Vandelay runs `SELECT` queries only, on `admin_domain`, `admin_domainalias`, `core_user`, `admin_mailbox`, `admin_alias`, `modoboa_admin_aliasrecipient`, `admin_senderaddress`, `django_migrations`, `postfix_autoreply_armessage` and, for mailbox sizes, `admin_quota`. It reads the DKIM key files that `admin_domain` names, `/etc/radicale/config` and the Radicale collections, and the Maildirs under the Dovecot `mail_location`. It writes nothing on the source.

- an active domain is migrated with its alias domains and catch-all address;
- a mailbox keeps its password hash and display name, and its quota is applied on Stalwart;
- a mailbox that is disabled, or in a disabled domain, is created on Stalwart as disabled. Dovecot refuses it even to the master user, so its mail is copied from its Maildir when vandelay runs on the host;
- an alias with one mailbox as its recipient becomes an alias of that account, an alias with several recipients becomes a mailing list, and a mailbox forward becomes a redirect rule;
- on Modoboa 2.4 and later, automatic replies live in the Sieve scripts and are copied with them;
- the DKIM key of each domain is carried when `provisioning.dkim` is set to import.

## Data not migrated

Pre-flight lists each of these as a loss:

- automatic replies of Modoboa 2.3 or older, which are kept outside Sieve;
- the mail of a send-only mailbox: Dovecot refuses it IMAP even to the master user. Its Sieve scripts are copied, and pre-flight tests the next account;
- domain quotas and daily sending limits, and sender permissions;
- relay domains, and the aliases, forwards and catch-all of a disabled domain;
- calendars shared by a whole domain (`collection-root/<domain>/`);
- the Sieve scripts of a disabled mailbox, which Dovecot refuses even to the master user, with local host access too;
- calendars and contacts, and the Maildir of a disabled mailbox, when host access is over SSH;
- a catch-all address on an alias domain;
- a mailbox listed twice, of which Dovecot signs in only one;
- a domain, alias domain or mailbox that the migration refuses for how it is stored (a final dot, upper-case letters outside ASCII or, on PostgreSQL, any upper case), or that points at no domain it reads. The loss names the table, row and value.
