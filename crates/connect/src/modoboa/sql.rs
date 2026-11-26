/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::iredmail::sql::queries;

queries! {
    DOMAINS = "admin_domain" order "id" {
        int "id", text "name", int "CASE WHEN enabled THEN 1 ELSE 0 END", text "type", int "quota",
        int "COALESCE(message_limit, -1)", int "CASE WHEN enable_dkim THEN 1 ELSE 0 END",
        text "dkim_key_selector", text "dkim_private_key_path",
    }
    DOMAIN_ALIASES = "admin_domainalias" order "id" {
        int "id", text "name", int "target_id", int "CASE WHEN enabled THEN 1 ELSE 0 END",
    }
    USERS = "core_user" order "id" {
        int "id", text "email", text "password", text "first_name", text "last_name",
        int "CASE WHEN is_active THEN 1 ELSE 0 END", int "CASE WHEN master_user THEN 1 ELSE 0 END",
    }
    MAILBOXES = "admin_mailbox" order "id" {
        int "id", text "address", int "domain_id", int "user_id", int "quota",
        int "CASE WHEN is_send_only THEN 1 ELSE 0 END", int "COALESCE(message_limit, -1)",
    }
    ALIASES = "admin_alias" order "id" {
        int "id", text "address", int "CASE WHEN enabled THEN 1 ELSE 0 END",
        int "CASE WHEN internal THEN 1 ELSE 0 END",
        int "CASE WHEN expire_at IS NULL THEN 0 WHEN expire_at > now() THEN 1 ELSE 2 END",
    }
    SENDERS = "admin_senderaddress" order "mailbox_id, id" {
        int "mailbox_id", text "address",
    }
    RECIPIENTS = "modoboa_admin_aliasrecipient" order "alias_id, id" {
        int "alias_id", text "address",
    }
    MIGRATIONS = "django_migrations" order "id" {
        text "app", text "name",
    }
    REPLIES = "postfix_autoreply_armessage" order "mbox_id, id" {
        int "mbox_id", int "CASE WHEN enabled THEN 1 ELSE 0 END",
    }
    QUOTAS = "admin_quota" order "username" {
        text "username", int "bytes",
    }
}
