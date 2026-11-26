# Dovecot master user

Vandelay reads every mailbox through a Dovecot master user, so it needs no user passwords. Create one on the source server before the access check.

1. Add the master user to the master password file, readable by Dovecot only. `doveadm pw` prints the hash to put after the name, and `>>` keeps any master users the file already holds:

   ```sh
   echo "vandelay:$(doveadm pw -s SHA512-CRYPT)" \
       >> /etc/dovecot/master-users
   chown root:dovecot /etc/dovecot/master-users
   chmod 640 /etc/dovecot/master-users
   ```

2. Add the settings below to the Dovecot configuration, then reload Dovecot (`doveadm reload`).
3. Check a login: `doveadm auth test 'user@example.org*vandelay'`.
4. Set {{field:source.master.name}} to `vandelay` and {{field:source.master.password}} to a reference to its password. The separator `*` is the default of {{field:source.master.form}}.

## Settings for Dovecot 2.4

{{dovecot.master.2.4}}

With the ACL plugin enabled, also add the following; Dovecot 2.4 sets `acl_user` to the master user by default, so without it Dovecot checks the master user's rights and the master user sees no folders:

{{dovecot.acl.2.4}}

## Settings for Dovecot 2.3

{{dovecot.master.2.3}}

With the ACL plugin enabled, also add the following; without it, Dovecot 2.3 checks the master user's rights and the master user sees no folders:

{{dovecot.acl.2.3}}

## Empty folder list in the access check

The login succeeded but the master user sees an empty mailbox. With the ACL plugin enabled, Dovecot is checking the rights of the master user instead of the user's own, and the master user has none on the user's folders. Set `acl_user` as shown above so that Dovecot uses the user's rights.

## Files vandelay reads

With server file access set up, vandelay also reads the user database (by default {{dovecot.passwd_file}}) to list the accounts and carry their password hashes, and the Postfix configuration in {{dovecot.postfix_dir}} for aliases, lists and domains. Nothing on the source is written.

## Accounts on another server

An entry in the user database whose login Dovecot refers or proxies to another server (`nologin` with `host`, `proxy`, or `proxy_maybe` to another server) keeps its mailbox on that server, so vandelay does not migrate it from this one. It is left out of the inventory and gets a loss of its own that names the host and the file and line of the entry; pre-flight shows it as a warning and the report lists it.

A `proxy_maybe` entry counts as local, and is migrated as usual, only when all of these match:

- its `host` is the host name of {{field:source.imap}}, or an IP address that name resolves to (a trailing dot is ignored, and an IPv4-mapped IPv6 address such as `::ffff:192.0.2.10` matches its IPv4 address);
- its `port` is absent or equal to the port of {{field:source.imap}};
- its `destuser` is absent or equal to the entry's own user name.

Any other name for the same server, such as an alias or another of its addresses, counts as another server, so the account appears as a loss rather than being skipped silently. If the IMAP host name does not resolve, the loss says so; fix DNS and run discovery again.

To migrate these accounts, create a second project whose source is the server that holds their mailboxes (several projects can share one Stalwart target), or, when that server has no readable user database, use the generic IMAP source with an accounts CSV ({{field:source.accounts}}) on a project of its own. In a `proxy_maybe` cluster, a project per backend takes exactly the accounts local to that backend.
