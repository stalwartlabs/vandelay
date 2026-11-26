# Exchange Server source

Vandelay reads an on-premises Exchange server through Exchange Web Services, signed in as one service account that impersonates each mailbox, and reads the users, groups, resources and forwarding from Active Directory. It writes nothing on the source, though reading a mailbox that was never opened may make Exchange initialise it.

1. Set {{field:source.ews}} to `https://<exchange host>/EWS/Exchange.asmx`.
2. Vandelay signs in to EWS with Basic authentication over HTTPS, which the EWS virtual directory has off by default. Turn it on for the migration with `Set-WebServicesVirtualDirectory -Identity "<server>\EWS (Default Web Site)" -BasicAuthentication $true` on each Exchange server that answers the EWS URL, and turn it off again with `-BasicAuthentication $false` once the migration is done.
3. Create a service account for the migration and give it the ApplicationImpersonation role, scoped to the mailboxes you migrate. For example, put those users in a group and run `New-ManagementScope -Name vandelay-users -RecipientRestrictionFilter "MemberOfGroup -eq 'CN=Migrate,OU=Groups,DC=example,DC=org'"`, then `New-ManagementRoleAssignment -Name vandelay-impersonation -Role ApplicationImpersonation -User vandelay -CustomRecipientWriteScope vandelay-users`. Without a scope the account could open every mailbox of the organisation. Exchange refuses to let vandelay read a mailbox outside the scope. Remove the role assignment once the migration is done. Vandelay only reads through it. Set {{field:source.user}} to its sign-in name, as `DOMAIN\user` or `user@domain`, and {{field:source.master.password}} to a reference to its password.
4. To read the organisation from Active Directory, set {{field:source.ldap.url}} to `ldaps://<domain controller>` (or `ldap://` for StartTLS) and {{field:source.ldap.base}} to the distinguished name to search under, for example `DC=example,DC=org`. The service account signs in there with the same password and needs only read access, which every domain user has. Pin the domain controller's certificate with {{field:source.ldap.tls.sha256}} when it is not signed by a trusted authority. The domain controller and the base are fixed once migration work has started; another domain of the forest needs its own project.
5. Without Active Directory, list the mailboxes in an accounts CSV instead and set {{field:source.accounts}}. Vandelay then migrates only the aliases and quotas in the list; forwarding, group members, disabled accounts and the recipients that inbox rules name inside the organisation are not read.
6. Pin the Exchange certificate with {{field:source.tls.sha256}} when it is the server's self-signed one. The pin covers every port of the host in {{field:source.ews}}, so every HTTPS service vandelay reaches on that host name must present the pinned certificate; Active Directory is checked against its own pin in {{field:source.ldap.tls.sha256}}.

## Data vandelay reads

- every mailbox user with its aliases and quota, and the disabled ones, from Active Directory;
- distribution groups and mail-enabled security groups with their members, mail contacts, and room and equipment mailboxes;
- shared mailboxes, which become Stalwart groups;
- mail, calendars and contacts of every mailbox over EWS;
- inbox rules, automatic replies and the forwarding set in Active Directory.

## Data not migrated

Pre-flight lists each of these as a loss:

- FullAccess and Send As permissions, so a shared mailbox's group has no members on the target until you add them;
- folder permissions and delegates (Send on Behalf);
- Outlook signatures, junk mail lists and room booking policies;
- client-only Outlook rules, and inbox rules when the server refuses to return them (Exchange 2007 and 2010 before SP1);
- the archive folder role: Archive migrates as a plain folder with its mail (merged by name into the target's own Archive folder when it has one), and a role an earlier run gave it is cleared;
- archive mailboxes and public folders: copy them with `vandelay import exchange-ews --mailbox-kind archive` (or `public-folders`) and `vandelay export`;
- tasks, notes and journal entries;
- dynamic distribution groups, recipients of a type vandelay cannot tell, and directory entries without a valid email address;
- forwarding that Active Directory cannot resolve to an email address.
