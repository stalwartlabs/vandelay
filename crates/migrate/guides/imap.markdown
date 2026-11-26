# Any IMAP server

The IMAP source copies mail, and Sieve scripts when the server offers ManageSieve, from any server that speaks IMAP. It cannot list the accounts itself: they come from an accounts CSV (see the `csv` guide), or, for a single account, from that account's own sign-in.

## Connection

- {{field:source.imap}}: `imaps://host` for implicit TLS (port 993), `imap://host` for STARTTLS (port 143).
- {{field:source.sieve}}: `sieves://host` or `sieve://host` (STARTTLS, port 4190). Leave it empty when the server has no ManageSieve.
- {{field:source.cleartext}}: keep the default, which never sends a password without TLS, unless the server offers no TLS at all.

## Signing in to each account

Choose one of these:

- **A master user.** When the server supports one (Dovecot, Cyrus, Zimbra and others), set {{field:source.master.name}} and {{field:source.master.password}}. Vandelay then signs in as `user*master`; change the separator, or switch to a SASL authorization id, with {{field:source.master.form}}. The CSV needs no passwords.
- **Each user's password.** Put a `password` column in the accounts CSV, holding a reference to each password, never the password itself (see the `csv` guide). Where the server requires app passwords, the reference points at the app password.
- **One account with its own password.** To import a single account without a CSV, set {{field:source.user.address}} and {{field:source.user.password}} (a reference, never the password itself), and {{field:source.user.login}} when the login name differs from the address. This needs scope account and cannot be combined with an accounts CSV or a master user.

The access check signs in to one account and lists its folders. A login that succeeds but shows no folders usually means the master user cannot see the user's mailbox: on Dovecot, see the `dovecot-master` guide.
