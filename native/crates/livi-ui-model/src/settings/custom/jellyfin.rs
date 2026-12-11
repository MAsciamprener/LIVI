// SPDX-FileCopyrightText: 2026 MAsciamprener
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! The Jellyfin account. The server address and the user name are plain
//! config; the password is typed into a text page like they are, but its
//! entry goes to the core as a sign-in and is never stored.

use livi_core_proto::message::{Action, Secret};
use serde_json::Value;

use crate::i18n::Strings;
use crate::settings::custom::info;
use crate::settings::view::{Change, Row, RowKind};

/// The text node whose entry signs in instead of being written to the config.
pub const PASSWORD: &str = "jellyfinPassword";

pub fn sign_in(password: &str) -> Option<Change> {
    (!password.is_empty()).then(|| {
        Change::Act(Action::JellyfinSignIn {
            password: Secret(password.to_owned()),
        })
    })
}

pub fn account(state: &Value, t: &Strings) -> Vec<Row> {
    let j = &state["jellyfin"];
    let busy = j["busy"].as_bool() == Some(true);
    let signed_in = j["signedIn"].as_bool() == Some(true);
    let text = |key: &str| j[key].as_str().unwrap_or_default().to_owned();
    let status = if busy {
        t.t("settings.jellyfinBusy", "Talking to the server…")
    } else if signed_in {
        format!("{} \u{b7} {}", text("user"), text("server"))
    } else {
        t.t("settings.jellyfinSignedOut", "Not signed in")
    };
    let mut rows = vec![info(
        t.t("settings.jellyfinAccount", "Account"),
        Some("sourceJellyfin"),
        status,
    )];
    if let Some(error) = j["error"].as_str().filter(|e| !e.is_empty()) {
        rows.push(Row {
            alert: true,
            ..info(t.t("settings.jellyfinError", "Problem"), None, error.into())
        });
    }
    if signed_in && !busy {
        rows.push(Row {
            kind: RowKind::Button,
            label: t.t("settings.jellyfinSignOutHint", "Forget this account"),
            button: t.t("settings.jellyfinSignOut", "Sign Out"),
            outlined: true,
            enabled: true,
            action: Some(Action::JellyfinSignOut),
            ..Row::default()
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strings() -> Strings {
        Strings::default()
    }

    #[test]
    fn a_password_entry_becomes_a_sign_in_and_nothing_else() {
        let Some(Change::Act(Action::JellyfinSignIn { password })) = sign_in("pw 1") else {
            panic!("a sign-in");
        };
        assert_eq!(password.0, "pw 1");
        assert_eq!(sign_in(""), None);
    }

    #[test]
    fn the_account_shows_who_is_signed_in_and_offers_a_sign_out() {
        let state = json!({ "jellyfin": {
            "signedIn": true, "server": "https://jf.example", "user": "Mattia", "busy": false
        }});
        let rows = account(&state, &strings());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].value, "Mattia \u{b7} https://jf.example");
        assert_eq!(rows[1].action, Some(Action::JellyfinSignOut));
    }

    #[test]
    fn an_error_shows_and_no_sign_out_while_signed_out() {
        let state = json!({ "jellyfin": {
            "signedIn": false, "busy": false, "error": "wrong user name or password"
        }});
        let rows = account(&state, &strings());
        assert_eq!(rows.len(), 2);
        assert!(rows[1].alert);
        assert_eq!(rows[1].value, "wrong user name or password");
        assert!(rows.iter().all(|r| r.action.is_none()));
    }
}
