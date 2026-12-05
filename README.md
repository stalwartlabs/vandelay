<h1 align="center">Vandelay</h1>

<h3 align="center">
  The JMAP importer-exporter
  <br/>
  <sub>Migrate whole mail servers or single accounts to Stalwart, with zero downtime or in one shot, from Dovecot, Zimbra, Exchange, Microsoft 365, Google Workspace, any IMAP server and more.</sub>
</h3>

<br>

<p align="center">
  <a href="https://github.com/stalwartlabs/vandelay/actions/workflows/release.yml"><img src="https://img.shields.io/github/actions/workflow/status/stalwartlabs/vandelay/release.yml?style=flat-square" alt="build"></a>
  &nbsp;
  <a href="https://github.com/stalwartlabs/vandelay/releases/latest"><img src="https://img.shields.io/github/v/release/stalwartlabs/vandelay?style=flat-square" alt="release"></a>
  &nbsp;
  <a href="https://www.npmjs.com/package/@stalwartlabs/vandelay"><img src="https://img.shields.io/npm/v/@stalwartlabs/vandelay?style=flat-square&logo=npm" alt="npm"></a>
  &nbsp;
  <a href="https://github.com/stalwartlabs/vandelay/releases"><img src="https://img.shields.io/github/downloads/stalwartlabs/vandelay/total?style=flat-square" alt="downloads"></a>
  &nbsp;
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-blue?style=flat-square" alt="platforms">
  &nbsp;
  <a href="https://www.gnu.org/licenses/agpl-3.0"><img src="https://img.shields.io/badge/License-AGPL_v3-blue.svg?label=license&style=flat-square" alt="License: AGPL v3"></a>
</p>

<br>
<table>
<tr>
<td>

- Jerry: Well, what does **he** do?
- George: He's an importer.
- Jerry: Just imports, no exports?
- George: He's an **importer/exporter**, okay?

</td>
<td>
<img src="assets/importer-exporter.jpg" alt="He's an importer-exporter.">
</td>
</tr>
</table>

&nbsp;

## About

Vandelay migrates mail systems to [Stalwart](https://stalw.art). It discovers the accounts of the source server, creates them on Stalwart with their domains, aliases, groups, lists, passwords and DKIM keys, copies their mail, folders, Sieve scripts, calendars, contacts and files, keeps the copy current until the cutover, switches users over and verifies the result. The source is only ever read.

Two cutover strategies are available:

- **Zero downtime:** accounts switch one at a time behind the [Stalwart proxy](https://stalw.art/docs/cluster/proxy/), while the old server keeps serving the rest. Users keep their server name and notice one brief reconnection.
- **One shot:** every account is copied while users keep working on the old server, then each domain moves at once with an MX change, followed by a final pass.

Every migration can be driven from a web interface, a terminal interface or the command line, and all three work on the same project.

![Vandelay web interface: the Run dashboard of a whole-server migration after the first copy](assets/screenshot.png)

The full documentation is at **[stalw.art/docs/migration](https://stalw.art/docs/migration/)**.

## Supported sources

| Source | Documentation |
|---|---|
| Dovecot and Postfix | [Guide](https://stalw.art/docs/migration/sources/dovecot) |
| docker-mailserver | [Guide](https://stalw.art/docs/migration/sources/docker-mailserver) |
| iRedMail | [Guide](https://stalw.art/docs/migration/sources/iredmail) |
| mailcow | [Guide](https://stalw.art/docs/migration/sources/mailcow) |
| Mailu | [Guide](https://stalw.art/docs/migration/sources/mailu) |
| Mail-in-a-Box | [Guide](https://stalw.art/docs/migration/sources/mail-in-a-box) |
| Modoboa | [Guide](https://stalw.art/docs/migration/sources/modoboa) |
| Zimbra | [Guide](https://stalw.art/docs/migration/sources/zimbra) |
| Exchange Server | [Guide](https://stalw.art/docs/migration/sources/exchange) |
| Microsoft 365 | [Guide](https://stalw.art/docs/migration/sources/microsoft-365) |
| Google Workspace | [Guide](https://stalw.art/docs/migration/sources/google-workspace) |
| Any other IMAP server | [Guide](https://stalw.art/docs/migration/sources/imap) |
| Stalwart 0.15 and 0.16 | [Guide](https://stalw.art/docs/migration/sources/stalwart/) |

The target is Stalwart 1.2 or later.

## Install

```sh
# macOS / Linux
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/stalwartlabs/vandelay/releases/latest/download/vandelay-installer.sh | sh

# Homebrew
brew install stalwartlabs/tap/vandelay

# Windows
powershell -ExecutionPolicy Bypass -c "irm https://github.com/stalwartlabs/vandelay/releases/latest/download/vandelay-installer.ps1 | iex"

# npm
npm install -g @stalwartlabs/vandelay

# Container
docker run --rm -it --user "$(id -u):$(id -g)" -v "$PWD:/data" ghcr.io/stalwartlabs/vandelay --help

# From source
cargo install --path crates/vandelay
```

A signed `.msi` is also published with each release. The web interface is not included in the Windows build. See [Installation](https://stalw.art/docs/migration/installation) for host requirements.

## Quick start

### Web interface

```sh
vandelay serve --root /srv/migrations
```

Open the sign-in link it prints, create a project and follow the steps. The interface listens on `127.0.0.1:8090`. It is an administrator tool, not a public interface: never expose it to the internet, and reach it from another machine through an SSH tunnel (`ssh -L 8090:127.0.0.1:8090 <host>`) or a trusted management network.

### Terminal interface

```sh
vandelay tui --root /srv/migrations
```

Press `n` to create a project, then follow the steps. `?` shows the keys.

### Command line

```sh
vandelay migrate init --project acme --scope server
cd acme
vandelay migrate target --url=https://mail.example.org --user=admin --password=ask
vandelay migrate source --system=dovecot \
  --imap-url=imaps://mail-old.example.org --sieve-url=sieve://mail-old.example.org \
  --master-user=vandelay --master-password=env:VANDELAY_MASTER \
  --host-access=ssh --ssh=root@mail-old.example.org
vandelay migrate discover
vandelay migrate select --all
vandelay migrate options --cutover=domain
vandelay migrate preflight
vandelay migrate run
```

Secrets in a plan are always references (`env:NAME`, `file:PATH` or `ask`), never the secret itself. `vandelay migrate guide <name>` prints the setup guide of each source, and the web and terminal interfaces show the equivalent CLI command for every form step. See [Server migration](https://stalw.art/docs/migration/server) for the full procedure.

## Command reference

| Command | Purpose |
|---|---|
| `vandelay serve` | Web interface (not in the Windows build) |
| `vandelay tui` | Terminal interface |
| `vandelay migrate <command>` | Whole-server or single-account migration into Stalwart ([reference](https://stalw.art/docs/migration/reference/cli)) |
| `vandelay import <source>` | Read one account into a local archive, from JMAP, IMAP, CalDAV, CardDAV, WebDAV, ManageSieve, Maildir, Google Takeout, Exchange (EWS) or Microsoft Graph |
| `vandelay export` | Write an archive into one account on a JMAP server |
| `vandelay inspect` | Show the contents of an archive, read-only |

The per-account `import`, `export` and `inspect` commands work with any JMAP server and serve sources without a connector and account backups. See [Import and export](https://stalw.art/docs/migration/import-export/).

`vandelay <command> --help` lists the options of every command.

## Testing

The test suite (unit, mock and live Docker tests, with their fixtures) lives in a separate repository, `vandelay-tests`, which must be checked out next to this one (`../vandelay-tests`). This repository builds and lints on its own:

```sh
cargo build
cargo clippy --all-targets
```

## License

This project is dual-licensed under the **GNU Affero General Public License v3.0** (AGPL-3.0; as published by the Free Software Foundation) OR the **Stalwart Enterprise License 3.0 (SELv3)**:

- The [GNU Affero General Public License v3.0](./LICENSES/AGPL-3.0-only.txt) is a free software license that ensures your freedom to use, modify, and distribute the software, with the condition that any modified versions of the software must also be distributed under the same license. 
- The [Stalwart Enterprise License 3.0 (SELv3)](https://stalw.art/legal/license) is a proprietary license designed for commercial use. It offers additional features and greater flexibility for businesses that do not wish to comply with the AGPL-3.0 license requirements. 

Each file in this project contains a license notice at the top, indicating the applicable license(s). The license notice follows the [REUSE guidelines](https://reuse.software/) to ensure clarity and consistency. The full text of each license is available in the [LICENSES](./LICENSES/) directory.

## Copyright

Copyright (C) 2020, Stalwart Labs LLC
