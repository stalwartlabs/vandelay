# Split delivery

In proxy mode, accounts move to Stalwart one at a time, while the domain's mail already arrives at Stalwart. Each account is created on Stalwart only during its switch, so Stalwart must relay mail for addresses it does not have yet to the old server. This is split delivery. Pre-flight does not check it, so set it up yourself; the proxy cutover documentation at https://stalw.art/docs/migration/proxy-cutover/#split-delivery describes it in more detail.

Configure it on Stalwart before the first switch. With `stalwart-cli`:

1. Every domain being migrated is a `Domain` on Stalwart. Allow relaying for each one, so that an unknown recipient of the domain is accepted instead of refused:

   ```sh
   stalwart-cli query Domain --where name=example.org --fields id
   stalwart-cli update Domain <id> --field allowRelaying=true
   ```

2. Add a relay route to the old server (the internal host and port where it accepts SMTP from Stalwart). The link is internal, so the route uses STARTTLS when offered and accepts the old server's certificate without verifying it:

   ```sh
   stalwart-cli create MtaRoute/Relay --field name=source \
       --field host=mail-old.internal.example.org \
       --field port=25 --field protocol=smtp \
       --field implicitTls=false --field allowInvalidCerts=true
   ```

3. Route recipients of the local domains that have no account on Stalwart through that route. Save the current value first, keeping only its `route` field so that it can be written back later:

   ```sh
   stalwart-cli get MtaOutboundStrategy --fields route --json \
       | jq '{route}' > route-before.json
   ```

   Then write `route.json`:

   ```
   {
     "route": {
       "match": {
         "0": { "if": "is_local_address(rcpt)", "then": "'local'" },
         "1": { "if": "is_local_domain(rcpt_domain)", "then": "'source'" }
       },
       "else": "'mx'"
     }
   }
   ```

   and apply it with `stalwart-cli update MtaOutboundStrategy --file route.json`.

The same settings are in the web admin: the domain's relaying toggle under Management, and the route and strategy under Settings, MTA, Outbound.

## Things to check

- **No catch-all during the migration.** A catch-all address on Stalwart receives the mail of every unknown recipient, which then never reaches the old server. Add the catch-all after the last switch.
- **The route name must match.** An unknown route name falls back to MX delivery, which for a migrated domain points back at Stalwart and loops.
- **The old server must keep the accounts not yet switched**, and must deliver their mail locally rather than to the domain's MX.
- **The old server must accept mail from Stalwart**: allow its address as a relay client, or exempt it from SPF and DMARC checks for the migrated domains.

Once an account is switched, its address is local on Stalwart and its mail stays there; vandelay cannot undo a switch. The Stalwart account exists from the first step of the switch, so mail for its address is delivered locally on Stalwart from then on, also when the switch fails and the account is skipped, until you delete that account by hand.

In proxy mode, Stalwart also has to trust the PROXY protocol header the proxy sends, through `proxyTrustedNetworks`, as the `proxy` guide describes.

After the migration, restore the saved value with `stalwart-cli update MtaOutboundStrategy --file route-before.json`, delete the `source` route and turn relaying off for the domains.
