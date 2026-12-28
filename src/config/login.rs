//! A saved login is data about one destination. Credentials remain separate.
use serde::Deserialize;
use toml::{Table, Value};

use super::{policy::web_origin, CredentialRef};
use crate::error::Violation;

#[derive(Debug, Clone)]
pub struct Login {
    pub password: String,
    pub password_field: String,
    pub username: Option<Username>,
    pub destination: Destination,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Username {
    pub field: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum Destination {
    Browser {
        url: String,
        frames: Vec<String>,
    },
    Mac {
        bundle_id: String,
        window_title: Option<String>,
    },
    Windows {
        executable: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    #[serde(rename = "kind")]
    _kind: String,
    #[serde(rename = "description")]
    _description: String,
    url: Option<String>,
    bundle_id: Option<String>,
    executable: Option<String>,
    window_title: Option<String>,
    username: Option<String>,
    password: String,
    #[serde(default)]
    frame_selectors: Vec<String>,
    fields: Fields,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    username: Option<String>,
    password: String,
}

fn valid(text: &str) -> bool {
    !text.trim().is_empty() && !text.starts_with(super::REFERENCE_PREFIX) && !text.contains('\0')
}

pub(super) fn decode(
    table: &Table,
    path: &str,
    credentials: Option<&Table>,
) -> Result<Login, Violation> {
    let error = |field: &str, message: &str| Violation {
        path: format!("{path}.{field}"),
        message: message.to_owned(),
    };
    let spec: Spec = Value::Table(table.clone()).try_into().map_err(|_| error("kind",
        "a login needs one destination, a password reference and a fields table with matching field names. Check for missing or unknown properties"))?;
    let password = CredentialRef::parse(&spec.password)
        .map_err(|_| error("password", "expected credential://NAME"))?;
    if password.target_override.is_some() {
        return Err(error(
            "password",
            "a login password cannot use an environment alias",
        ));
    }
    if let Some(usages) = credentials
        .and_then(|c| c.get(&password.name))
        .and_then(|c| c.get("usages"))
        .and_then(Value::as_array)
    {
        if !usages
            .iter()
            .any(|u| matches!(u.as_str(), Some("fill" | "environment")))
        {
            return Err(error(
                "password",
                "a login needs a credential permitted for fill",
            ));
        }
    }
    if !valid(&spec.fields.password) {
        return Err(error("fields.password", "specify a password field"));
    }
    let username = match (spec.fields.username, spec.username) {
        (Some(field), Some(text))
            if valid(&field)
                && valid(&text)
                && field != spec.fields.password
                && !text.contains(['\n', '\r']) =>
        {
            Some(Username { field, text })
        }
        (None, None) => None,
        _ => {
            return Err(error(
                "username",
                "supply a single-line username and a distinct fields.username, or omit both",
            ))
        }
    };
    let destination = match (spec.url, spec.bundle_id, spec.executable) {
        (Some(url), None, None) if spec.window_title.is_none() && web_origin(&url, false).is_some()
            && spec.frame_selectors.iter().all(|s| valid(s)) => Destination::Browser {url, frames: spec.frame_selectors},
        (None, Some(bundle_id), None) if valid(&bundle_id) && spec.frame_selectors.is_empty() && spec.window_title.as_deref().is_none_or(valid) =>
            Destination::Mac {bundle_id, window_title: spec.window_title},
        (None, None, Some(executable)) if super::policy::windows_path(&executable) && spec.window_title.is_none() && spec.frame_selectors.is_empty() =>
            Destination::Windows {executable},
        _ => return Err(error("kind", "select exactly one HTTP(S) url, macOS bundle_id or absolute Windows executable path with its applicable options")),
    };
    Ok(Login {
        password: password.name,
        password_field: spec.fields.password,
        username,
        destination,
    })
}
