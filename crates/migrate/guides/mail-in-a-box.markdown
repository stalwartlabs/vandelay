# Mail-in-a-Box source

Vandelay reads a Mail-in-a-Box box in four ways: the users, aliases and domains from the admin API, signed in as an administrator; the mail and Sieve filters over IMAP and ManageSieve through a Dovecot master user; the password hashes, the DKIM key and the list of Nextcloud accounts from the storage root, through host access; and, when you ask for it, the Nextcloud calendars, address books and files over DAV. It writes nothing on the source.

1. Set {{field:source.url}} to `https://<box hostname>/`, the hostname the box was set up with (`PRIMARY_HOSTNAME`), not an IP address or another name. Set {{field:source.imap}} to `imaps://<box hostname>` (port 993). ManageSieve defaults to the same host on port 4190; set {{field:source.sieve}} only when it differs.
2. Mail-in-a-Box has no master user of its own. Add one for the migration in a separate Dovecot file, for example `/etc/dovecot/conf.d/99-vandelay.conf` with `auth_master_user_separator = *` and a `passdb` with `master = yes` that reads a `passwd-file` readable only by root and the `dovecot` group, then run `doveadm reload`. Set {{field:source.master.name}} to the master login and {{field:source.master.password}} to a reference to its password. To read Nextcloud, which signs users in through IMAP from the box itself, the same password must also open each user's own login from `127.0.0.1` only: add a second `passdb` with `driver = static`, `args = password=<master password> allow_nets=127.0.0.1/32,::1/128`. Remove both files and reload Dovecot when the migration is done.
3. Set {{field:source.host.kind}} to reach the box over SSH, or on this machine with {{field:source.host.root}} set to `/`, as root or as `www-data` with read access to the DKIM key (`mail/dkim/mail.private` under the storage root). Nextcloud keeps `owncloud/owncloud.db` in WAL mode, and reading it needs write access to its `-shm` file, so a read-only user other than `www-data` or root fails. Set {{field:source.storage_root}} if the box does not use `/home/user-data`. Without host access, accounts get temporary passwords, the DKIM key is not carried and Nextcloud is not read. Over SSH, vandelay keeps one connection to the box open while it works and runs its reads through it, so the box's stock firewall limit on new SSH connections (`ufw limit 22/tcp`) is not reached with {{field:cutover.parallel_accounts}} at its default of 4; that connection closes about 60 seconds after the last read, also after vandelay exits.
4. Set {{field:source.admin}} to the address of an administrator and {{field:source.admin_password}} to a reference to its password. Vandelay only reads the admin API. It signs in with the password alone, so use an administrator without two-factor authentication.
5. To carry Nextcloud calendars, address books and files, set {{field:source.nextcloud.url}} to `https://<box hostname>/cloud/remote.php/dav/`. It must be an https URL on the same host and port as {{field:source.url}}, and it needs host access. Pre-flight signs in to Nextcloud once and stops if the password is refused, because repeated refused sign-ins trip the box's fail2ban jails (`miab-owncloud`, then `recidive`) and lock this machine out.
6. If the box still has its stock self-signed certificate, pin it: set {{field:source.tls.sha256}} to the SHA-256 fingerprint of that certificate (on the box, `openssl x509 -in /home/user-data/ssl/ssl_certificate.pem -noout -fingerprint -sha256`, with your storage root in place of `/home/user-data`). The same certificate serves the admin API, IMAP, ManageSieve and Nextcloud. The pin covers every port of the host in {{field:source.url}}, so each of these must present the pinned certificate, and an IMAP or ManageSieve address with another host name is not covered by it. If the box gets another certificate later, for example one its control panel provisions from Let's Encrypt, the pin no longer matches and vandelay stops until you update or remove it; a verifiable certificate needs no pin.

## Data vandelay reads

- every active user, with its quota and, through host access, its password hash;
- every domain that has users or aliases;
- an alias with one recipient becomes an alias of that account, an alias with several recipients becomes a mailing list, and a domain alias becomes an alias domain;
- the DKIM key of the box (selector `mail`), carried when `provisioning.dkim` is set to import;
- mail and Sieve scripts over IMAP and ManageSieve, and Nextcloud calendars, address books and files over DAV.

## Data not migrated

Pre-flight lists each of these as a loss:

- archived users (status inactive), whose mail has no account to sign in to, and users with any other status;
- a quota that is not understood (the user is migrated without one);
- permitted senders on an alias: the restriction is not migrated;
- an alias, alias address or forwarding target that is not valid;
- a domain alias for a domain that has its own mailboxes or aliases;
- the automatic aliases (postmaster, abuse and the like): create them on the target;
- the DKIM key without host access;
- Nextcloud calendars, address books and files without host access, when the Nextcloud accounts cannot be listed, when a Nextcloud account name differs from the address only in case, or when Nextcloud refuses the sign-in.
