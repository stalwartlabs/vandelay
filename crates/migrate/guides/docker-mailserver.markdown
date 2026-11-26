# docker-mailserver source

Vandelay reads a docker-mailserver installation in two ways: the mail over IMAP and ManageSieve through a Dovecot master user, and the accounts, password hashes, aliases, quotas and DKIM keys from the config volume on the Docker host. Only the FILE account provisioner is supported; for LDAP, list the accounts in a CSV file and use the generic IMAP source.

1. Create a master user in the container and restart it so Dovecot picks it up:

   ```sh
   docker exec -it mailserver setup dovecot-master add vandelay
   docker restart mailserver
   ```

2. To carry Sieve filters, enable ManageSieve with `ENABLE_MANAGESIEVE=1` in `mailserver.env` and publish port 4190, then set {{field:source.sieve}}. Without it the filters are not migrated.
3. Set {{field:source.imap}} to the IMAP or IMAPS address of the container, {{field:source.master.name}} to `vandelay` and {{field:source.master.password}} to a reference to its password. The separator `*` is the default of {{field:source.master.form}}.
4. Set {{field:source.host.kind}} to reach the Docker host (on this machine or over SSH) and {{field:source.config}} to the host directory mounted at `/tmp/docker-mailserver` in the container. In the docker-mailserver compose example this is `docker-data/dms/config` next to `compose.yaml`; `docker inspect mailserver` shows it under `Mounts`. The container path itself is not the right value: on the host, `/tmp` is a different directory.

## Files vandelay reads

From the config directory vandelay reads `postfix-accounts.cf` (accounts and hashes), `dovecot-quotas.cf`, `dovecot-masters.cf` (to check the master user exists), `postfix-virtual.cf` (aliases, lists, forwards and catch-alls) and the DKIM keys of OpenDKIM (`opendkim/`) or Rspamd (`rspamd/`, with its selector map and key files). To report what is not migrated it also lists the directory and reads `postfix-regexp.cf`, `postfix-aliases.cf`, `postfix-send-access.cf`, `postfix-receive-access.cf` and `rspamd/custom-commands.conf`.

docker-mailserver writes these files from inside the container, as root, and keeps the DKIM keys readable by their owner only. The local user or the SSH user of {{field:source.host.kind}} must be able to read the whole config directory, which usually means root.

Vandelay writes nothing on the source. Dovecot itself may create the default folders (Drafts, Junk, Trash and Sent) of an account at the first master login, as docker-mailserver configures it to.

The directory, its parents and these files must not be writable by other users, because they decide which accounts and password hashes are created on Stalwart. A directory or file that is group or world writable is refused; remove the write bit (`chmod go-w`) or copy the volume to a directory only its owner can write. A directory that sits in a shared directory such as `/tmp` must be owned by root.

## Data not migrated

Pre-flight lists each of these as a loss:

- per-user Sieve files (`<address>.dovecot.sieve`) and the global `before.dovecot.sieve` and `after.dovecot.sieve`; docker-mailserver installs a per-user file as the user's active script, which ManageSieve may not list, so check the user's filter on Stalwart;
- regular expression aliases (`postfix-regexp.cf`), local aliases (`postfix-aliases.cf`) and send or receive restrictions;
- fetchmail and getmail polling, relay host settings and the Dovecot and Postfix override files;
- a DKIM key that the volume does not hold, or a domain that both OpenDKIM and Rspamd sign; Stalwart then generates a new key whose DNS records must be published. Rspamd keys are read only from files in the config volume named by `rspamd/override.d/dkim_signing.conf`: keys in Redis or Vault, a `path_map`, UCL macros such as `.include`, and `dkim_signing` options set in `rspamd/custom-commands.conf` are reported instead of read. A subdomain that Rspamd signs with its parent's key (`use_esld`, on by default) gets its own new key; a subdomain that has its own key file is carried with that key, although Rspamd signed its mail with the parent's, so check that its DKIM record is published before the switch. Selectors must be DNS labels of letters, digits and inner hyphens; a selector with an underscore is reported and its key is not carried.

An account whose `postfix-accounts.cf` line carries `nologin=y` at discovery is created disabled on Stalwart. docker-mailserver's Dovecot refuses such an account even to the master user, so while it is disabled a run copies none of its mail and records a loss; what an earlier run copied stays. To copy its mail, remove `nologin=y`, restart the container and run again. For a mailbox disabled after discovery pre-flight also warns: run discovery again.

Quotas in `dovecot-quotas.cf` are applied on Stalwart. docker-mailserver enforces them only with `ENABLE_QUOTAS=1`; if quotas are off on the source, remove them on Stalwart after the migration.
