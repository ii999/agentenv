//! Constraints checked independently of the credential provider.
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use toml::{Table, Value};
use url::Url;

use super::CredentialUsage;
use crate::error::Violation;

#[derive(Clone, Debug, Default)]
pub struct CredentialPolicy {
    /// An absolute bound on issuing this credential, including refreshed values.
    pub expires_at: Option<OffsetDateTime>,
    /// Each invocation of the command obtains a fresh JSON lease.
    pub lease: bool,
    pub fill: Option<FillPolicy>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct FillPolicy {
    pub origins: Vec<String>,
    pub bundle_ids: Vec<String>,
    pub executables: Vec<String>,
}

pub(super) fn windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    !path.contains('\0')
        && (path.starts_with(r"\\")
            || (bytes.len() > 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')))
}

impl FillPolicy {
    pub fn allows_page(&self, page_url: &str) -> bool {
        web_origin(page_url, false).is_some_and(|origin| self.origins.contains(&origin))
    }

    pub fn allows_app(&self, bundle_id: &str) -> bool {
        self.bundle_ids.iter().any(|allowed| allowed == bundle_id)
    }
}

pub(super) fn web_origin(value: &str, bare: bool) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || (bare && (url.path() != "/" || url.query().is_some() || url.fragment().is_some()))
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

impl CredentialPolicy {
    pub(super) fn decode(
        table: &Table,
        usages: &[CredentialUsage],
        path: &str,
        errors: &mut Vec<Violation>,
    ) -> Self {
        let mut issue = |field: &str, message: &str| {
            errors.push(Violation {
                path: format!("{path}.{field}"),
                message: message.to_owned(),
            })
        };
        let expires_at = table.get("expires_at").and_then(|value| {
            let parsed = match value {
                Value::Datetime(date) => OffsetDateTime::parse(&date.to_string(), &Rfc3339).ok(),
                Value::String(text) => OffsetDateTime::parse(text, &Rfc3339).ok(),
                _ => None,
            };
            if parsed.is_none() {
                issue(
                    "expires_at",
                    "expected a timestamp with a UTC offset, such as 2030-01-02T15:04:05Z",
                );
            }
            parsed
        });
        let lease = match table.get("output") {
            None => false,
            Some(Value::String(kind)) if kind == "json" => true,
            _ => {
                issue(
                    "output",
                    "use 'json' for a command returning a value and expires_at",
                );
                false
            }
        };
        let fill = table.get("fill").map(|value| {
            let mut policy = FillPolicy::default();
            if !usages.iter().any(|u| matches!(u, CredentialUsage::Fill | CredentialUsage::Environment)) {
                issue("fill", "a fill policy requires fill or environment usage");
            }
            let Some(options) = value.as_table() else {
                issue("fill", "expected a table of allowed origins, bundle_ids or executables");
                return policy;
            };
            for (key, values) in options {
                let field = format!("fill.{key}");
                if !matches!(key.as_str(), "origins" | "bundle_ids" | "executables") {
                    issue(&field, "expected origins, bundle_ids or executables");
                    continue;
                }
                let Some(values) = values.as_array().filter(|values| !values.is_empty()) else {
                    issue(&field, "expected a nonempty array of strings");
                    continue;
                };
                for value in values {
                    let Some(text) = value.as_str().filter(|t| !t.is_empty() && t.trim() == *t) else {
                        issue(&field, "expected nonempty, unpadded strings");
                        continue;
                    };
                    if key == "origins" {
                        if let Some(origin) = web_origin(text, true) {
                            policy.origins.push(origin);
                        } else {
                            issue(&field, "expected an HTTP(S) origin without credentials, path, query or fragment");
                        }
                    } else if key == "executables" {
                        if windows_path(text) { policy.executables.push(text.to_owned()); }
                        else { issue(&field, "expected an absolute Windows executable path"); }
                    } else if text.chars().any(|c| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '-')) {
                        issue(&field, "expected an exact application bundle identifier");
                    } else {
                        policy.bundle_ids.push(text.to_owned());
                    }
                }
            }
            if options.is_empty() {
                issue("fill", "specify at least one origin, bundle identifier or executable");
            }
            policy
        });
        Self {
            expires_at,
            lease,
            fill,
        }
    }
}
