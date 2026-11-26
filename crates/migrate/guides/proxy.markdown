# Migration proxy

In proxy mode, users keep a single server name for IMAP, POP3, ManageSieve, SMTP submission and HTTP during the whole migration. The Stalwart migration proxy sits in front of both servers and sends each login to the old server or to Stalwart; vandelay switches each account from one to the other by writing the proxy's login mappings, holding new logins and closing open sessions while the last changes are copied. The proxy cutover guide at https://stalw.art/docs/migration/proxy-cutover/ covers the whole procedure: proxy mode, split delivery and the Stalwart trust settings.

## Before you start

1. Deploy the proxy (see the proxy documentation at https://stalw.art/docs/cluster/proxy/) with two destinations: one that reaches the old server, which is also the default destination for every login without a mapping, and one that reaches Stalwart. Point the public server name at the proxy.
2. Inbound SMTP carries no login, so the proxy passes it to one fixed destination: make that Stalwart, with split delivery set up (see the `split-delivery` guide).
3. Enable the proxy's admin API and create an admin token. The API always uses TLS. On another machine, reach it through an SSH tunnel to `127.0.0.1`.
4. Use a mapping store that can be written: a mapping store that is read-only refuses proxy mode at pre-flight.
5. Make Stalwart trust the PROXY protocol header the proxy sends, so it records each client's real address and does not ban the proxy's address. List the proxy's address in `proxyTrustedNetworks`, then restart Stalwart (a settings reload is not enough):

   ```sh
   stalwart-cli update SystemSettings \
       --field 'proxyTrustedNetworks={"203.0.113.10/32":true}'
   ```

## Fields

- {{field:proxy.admin_url}}: the admin API, for example `https://127.0.0.1:9443`.
- {{field:proxy.token}}: a reference to the admin token, never the token itself.
- {{field:proxy.old_destination}} and {{field:proxy.new_destination}}: the destination names of the old server and of Stalwart. Vandelay proposes them from the proxy's destination list; confirm them.
- {{field:proxy.source_internal}}: the old server's own IMAP address, not the proxy's. Pre-flight connects to it to check that the old server answers directly and not through the proxy. It is read from the proxy's destination for the old server when left empty.

Because the admin URL is usually a loopback address, it does not match the proxy's certificate: pin the certificate's SHA-256 fingerprint in {{field:proxy.tls.sha256}}; verification is never turned off.

Certificate pins match a host name, not a port: a pin in {{field:source.tls.sha256}} covers every connection vandelay makes to the source's host name, on any port. Each pin applies only to its own server, so a source pin never covers the admin API; pin the admin API in {{field:proxy.tls.sha256}}. A pin in {{field:proxy.tls.sha256}} or {{field:target.tls.sha256}} for the source's host name makes the plan refuse cleartext connections to the source.

This matters when the proxy runs on the old server and its admin URL uses the source's host name. Pinning the admin API in {{field:proxy.tls.sha256}} then makes TLS mandatory for the source too: with an `imap://` or `sieve://` URL, {{field:source.cleartext}} must keep its default, so every IMAP and ManageSieve connection to the source uses implicit TLS or STARTTLS. Vandelay still checks the source's certificate against {{field:source.tls.sha256}}, or verifies it normally when that is empty; when the host presents the proxy's certificate on every port, pin the same fingerprint there. To keep the two apart, reach the admin API through a loopback address or a different host name.

## During the migration

Each account's login forms (its address, a bare user name where the source accepts one, and its aliases) are mapped to Stalwart at its switch. Mappings change one login at a time; nothing else in the proxy configuration is touched. Vandelay cannot undo a switch: once the logins are mapped they stay on Stalwart, and there is no way back to the source through vandelay.

A switch that fails waits for you: a plain `run` answers the failed step with a retry, as `retry-step` does (one answer per run; the usual automatic retries follow), and never goes past a failure, which takes `continue-anyway`. A paused account is not retried until you resume it. A switch that fails before its logins are mapped can also be given up with `skip --accounts` naming the account. Skip keeps the Stalwart account, its mail and its memberships, and the logins stay on the source; mail addressed to the account keeps arriving on Stalwart until you delete that account by hand. Skip with `--all`, a filter or an unticked selection leaves a failed switch alone.
