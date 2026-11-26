# Mail merge for users

Tell each user what changed when their account moves to Stalwart. `vandelay migrate export-users --format csv` writes the per-user file to `reports/` and prints its path: one row per account, group and list, with the columns {{users.columns}}. The `temporary_password` column is written only with `--include-temp-passwords`; keep that file private and delete it once the messages are sent. For the message, use the rows whose `kind` is `user`.

The template below holds what the per-user file does not: the client settings and the note for users coming from a hosted service. Replace each `«column»` with your mail-merge tool's field for that column, and fill in the server names before sending.

## Message template

```
Subject: Your mailbox has moved

Hello «display_name»,

Your mailbox «address» moved to our new mail server on «switched_at».
Your mail and folders were copied, and new mail now arrives there.

Sign in with the address «address».
[password = temporary] Your temporary password is «temporary_password».
  You will be asked to choose a new one when you first sign in.
[password = carry] Your password has not changed.
[password = external] Sign in with your usual company password.
[password = settled] Sign in with the password you already use on the
  new server.

If your mail app does not set itself up from your address, use:

  Incoming mail (IMAP): <server name>, port 993, SSL/TLS
  Outgoing mail (SMTP): <server name>, port 465, SSL/TLS
  User name: «address»
```

Keep only the password line that matches the row's `password` column, and drop the bracketed labels. `settled` means vandelay wrote no new password: the user signs in with the password already set in Stalwart, and groups and resources have no sign-in, so they get no message. `none` means the account is not created on Stalwart yet; leave it out of this mailing and send its message after its switch.

## Client settings

- The server name is the public host name users reach Stalwart by, usually the host of {{field:target.url}}. Check that its certificate covers that name.
- The ports above are Stalwart's default listeners, both with implicit TLS. Stalwart has no STARTTLS listener for submission (587) or IMAP (143) unless you add one; change the template if your listeners differ.
- Thunderbird and Outlook set themselves up from the address once the domain's `autoconfig` and `autodiscover` names point at Stalwart and its certificate covers them. Apple Mail on macOS and iOS uses neither and is always set up by hand with the settings above.

## Users coming from a hosted service

If the old mailboxes were on a hosted service (such as Microsoft 365 or Google Workspace), add this paragraph to the message:

```
Mail apps and phones that you set up with your old provider's own
account type keep connecting to that provider and will not show new
mail. Remove that account from each device and add your mailbox again
with the settings above.
```

Users of a mail app that was set up with plain IMAP and the old server's name only need the new server name and, for temporary passwords, the new password.
