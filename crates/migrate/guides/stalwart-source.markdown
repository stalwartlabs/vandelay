# Migrating from Stalwart

To move accounts from one Stalwart server to another, copy each account with the JMAP importer and exporter instead of a migration project; Stalwart is not among a project's source systems.

1. On the new server, create the domain first, then the account with the same address: the exporter writes into an existing account and creates neither. It copies the account's data, not its settings: set the password, the aliases, the quota, the full name and the group and mailing list memberships on the new server yourself. Add the aliases before the export, because an identity whose address is not one of the account's addresses on the new server is not created.
2. Import the account from the old server into a local archive. Sign in as an administrator and name the account as the old server knows it: Stalwart 0.16 and later name every account by its address, while a 0.15 source with bare login names uses the bare name.

   ```sh
   vandelay import jmap --url https://old.example.org --auth-basic admin \
       --account-name user@example.org \
       --objects mailbox,email,identity,sievescript \
       --objects addressbook,contactcard \
       --objects calendar,calendarevent,participantidentity \
       user.sqlite
   ```

   This copies mail, identities, Sieve scripts, contacts, calendars and the calendar participant identities (the addresses the account organizes and attends events as): every type the importer reads except files. On a Stalwart release after 0.16, add `--objects filenode` to copy the account's files as well; on 0.15 and 0.16, copy them as in step 3.

3. Only for a Stalwart 0.15 or 0.16 source: these releases implement an earlier draft of JMAP file storage, so a JMAP import of files fails there with exit code 5. Read the account's files over WebDAV into the same archive instead. The path holds the account name, percent-encoded when it is an address:

   ```sh
   vandelay import webdav \
       --url https://old.example.org/dav/file/user%40example.org/ \
       --auth-basic admin user.sqlite
   ```

4. Export the archive into the account on the new server:

   ```sh
   vandelay export --url https://new.example.org --auth-basic admin \
       --account-name user@example.org user.sqlite
   ```

A server with a self-signed certificate is trusted by its fingerprint: add `--tls-pin <SHA-256>` to the command for that server (read the fingerprint on the server with `openssl x509 -in cert.pem -noout -fingerprint -sha256`). `--allow-invalid-certs` also connects, but turns off every certificate check.

The import and export commands are convergent: run them again to continue an interrupted copy, or to bring over what arrived since the last run. The password is read from `$VANDELAY_PASSWORD` or asked for when it is not given with `--auth-password`. The JMAP importer documentation at https://stalw.art/docs/migration/import-export/import/jmap/ lists the data types and the options of the import.
