# Mailu source

Vandelay reads a Mailu installation in three ways: the domains, users, aliases, automatic replies, forwards and DKIM keys from an export file you make in the admin container; the mail and Sieve filters from Mailu's internal Dovecot over IMAP and ManageSieve, signing in as each user without a password, which Mailu's internal network allows; and, when you give it the Radicale URL and host access, the calendars and address books from Mailu's `webdav` container. It needs no Mailu password and writes nothing on the source.

1. Export the configuration in the admin container, for example `docker compose exec -T admin flask mailu config-export -j -s -f > mailu.json`, and set {{field:source.export}} to that file. All three options are needed: `-j` writes JSON, `-s` includes the password hashes and DKIM keys, and `-f` writes every field, so vandelay can tell a disabled account or a restriction from a default. The file holds secrets: keep it readable only by you, and export it again when accounts change before the final run.
2. Set {{field:source.imap}} to the internal `imap` container, not to the public front; vandelay does not fill it in from detection, which only sees the front: `imap://<imap container address>:143`, reached on the `mailu_default` network or from the Docker host. Only the internal Dovecot accepts a login without a password; the front refuses it and counts every attempt against `AUTH_RATELIMIT_IP` and `AUTH_RATELIMIT_USER`, which can lock real users out. To carry Sieve filters, also set {{field:source.sieve}} to `sieve://<imap container address>:4190`. The internal service has no TLS, so set {{field:source.cleartext}} to allow.
3. If Mailu does not use the default `dkim` selector, set {{field:source.dkim_selector}} to its `DKIM_SELECTOR`.
4. For calendars and address books, set {{field:source.radicale}} to `http://<IP address>:5232/` of the `webdav` container. Radicale sits on its own Docker network, `mailu_radicale`, not on `mailu_default`, so give the container's IP address on that network (`docker inspect` lists it) and make sure this machine can reach it. A host name such as `webdav` is refused, and then every account fails, mail included. Then set {{field:source.host.kind}} to reach the Docker host as a user that may run `docker`: over SSH, or on this machine with {{field:source.host.root}} set to `/`. Before any request vandelay lists `/data/collection-root` in the `webdav` container, because Radicale creates a home for any user it is asked about; a user without a home there gets no calendars and no loss. Host access and the Radicale URL must point at the same Docker host. Vandelay stops if the listed container does not have the URL's address, but two Mailu stacks on two hosts can have the same subnets, so a matching address is no proof that it is the same container.

## Data vandelay reads

- every domain, with its alternative domains as alias domains;
- every user, with its display name and quota. Disabled users and users with IMAP turned off are read too, and the disabled ones are created on Stalwart as disabled. Mailu 1.9 and later store `bcrypt-sha256` hashes, which Stalwart cannot use, so those users get temporary passwords (pre-flight lists them); an older hash that Mailu has not rehashed yet is carried;
- an alias with one recipient becomes an alias of that account, an alias with several recipients becomes a mailing list, and `%@domain` with wildcard on becomes the catch-all address;
- the automatic reply of each user, with its start and end dates, and its forward as a redirect rule that keeps a copy when Mailu does;
- the DKIM key of each domain, carried when `provisioning.dkim` is set to import;
- mail and Sieve scripts over IMAP and ManageSieve, and calendars and address books over Radicale.

## Data not migrated

Pre-flight lists each of these as a loss:

- relayed domains, fetchmail jobs and domain managers;
- app passwords (tokens): clients need new ones on Stalwart;
- global administrator rights and the permission to send as any address;
- an IMAP or POP3 restriction on a user: the protocol is open to the account on Stalwart;
- any wildcard alias other than the catch-all, and an alias, forward or address that is not valid;
- a duplicate user in the export (the first one is kept);
- a DKIM key that does not parse;
- calendars and address books when {{field:source.radicale}} or host access is missing, when the `webdav` container has no `/data/collection-root`, or when a home directory differs from the address only in case.
