# Accounts CSV

The accounts CSV lists the accounts to migrate when the source system cannot list them itself. Set its path in {{field:source.accounts}}.

The first line is a header naming the columns; their order is free and only `address` is required. The columns are {{csv.columns}}.

| Column | Meaning |
|---|---|
| `address` | the account's email address on the source, also its login unless `login` is set |
| `target` | the address of the account on Stalwart, when it changes |
| `kind` | `user` (default), `shared`, `group`, `room` or `equipment` |
| `login` | the login name on the source, when it differs from the address |
| `password` | a reference to the account's password: `env:NAME` or `file:PATH`, or `ask` to prompt for it. Clear-text passwords are refused. Leave it empty when a master user is configured |
| `aliases` | further addresses of the account, separated by `;`, `,` or spaces (at most {{csv.max_aliases}}) |
| `display_name` | the name shown for the account |
| `quota` | the mailbox quota in bytes |

Example:

```
address,login,password,aliases
alice@example.org,alice,env:ALICE_PASSWORD,a.smith@example.org
bob@example.org,,file:secrets/bob.txt,
```

The file may hold up to {{csv.max_rows}} rows. A relative `file:` path is resolved against the directory of the CSV. Because the CSV holds only references, it can be kept with the project.
