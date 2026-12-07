//! Environment variables tm sets on every agent process it launches
//! (GitHub issue #274), configured as a `[work.agent_env]` table.
//!
//! Agent launches inherit tm's own environment. When tm runs inside a nix
//! devshell, that environment carries the devshell's private `TMPDIR`
//! (`/var/folders/…/T/nix-shell.XXXXXX/`). Tools that put a shared socket
//! under the temp directory, such as thatch's embed daemon, then start one
//! copy per devshell instead of sharing one. Setting
//! `TMPDIR = "@system-tmp"` here gives every lane the same temp directory.
//!
//! A value is used as written, except for the [`SYSTEM_TMP`] sentinel,
//! which resolves at launch time to the user's system temp directory (see
//! [`system_temp_dir`]). Config load rejects any other value that starts
//! with `@`, so a misspelled sentinel fails loudly instead of becoming a
//! literal path. It also rejects keys that tm sets itself (the `TSKMSTR_`
//! prefix), because the agent hooks rely on those values.
//!
//! The configured entries go in front of the variables a launch sets for
//! its own bookkeeping, and [`with_agent_env`] drops an entry whose key the
//! launch also sets, so tm's own value always wins. For example, the
//! build-slot wrapper's `PATH` (see [`crate::work::build_slots`]) replaces a
//! configured `PATH`.

use std::collections::BTreeMap;
use std::process::Command;

/// The sentinel value that resolves to [`system_temp_dir`].
pub const SYSTEM_TMP: &str = "@system-tmp";

/// The key prefix tm reserves for its own run-tracking variables (see
/// [`crate::agent::TSKMSTR_RUN_ID`]).
pub const RESERVED_PREFIX: &str = "TSKMSTR_";

/// Why one `[work.agent_env]` entry is invalid. Returned by [`validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidEntry {
    /// The key is empty or contains `=` or a NUL byte, so no process
    /// environment can hold it.
    BadKey,
    /// The key starts with [`RESERVED_PREFIX`].
    ReservedKey,
    /// The value starts with `@` but is not a known sentinel.
    UnknownSentinel,
}

impl std::fmt::Display for InvalidEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvalidEntry::BadKey => {
                write!(f, "the key must be non-empty and contain no `=`")
            }
            InvalidEntry::ReservedKey => {
                write!(f, "tm sets `{RESERVED_PREFIX}*` variables itself")
            }
            InvalidEntry::UnknownSentinel => {
                write!(f, "the only `@` value tm knows is `{SYSTEM_TMP}`")
            }
        }
    }
}

/// Checks one configured entry. Config load calls this for every entry, so
/// launch-time code can assume each entry is valid.
pub fn validate(key: &str, value: &str) -> Result<(), InvalidEntry> {
    if key.is_empty() || key.contains('=') || key.contains('\0') {
        return Err(InvalidEntry::BadKey);
    }
    if key.starts_with(RESERVED_PREFIX) {
        return Err(InvalidEntry::ReservedKey);
    }
    if value.starts_with('@') && value != SYSTEM_TMP {
        return Err(InvalidEntry::UnknownSentinel);
    }
    Ok(())
}

/// Resolves the configured entries into `KEY=VALUE` pairs, in key order.
/// `system_tmp` supplies the value for the [`SYSTEM_TMP`] sentinel. It is
/// called at most once, and only when an entry uses the sentinel.
pub fn resolve_with(
    configured: &BTreeMap<String, String>,
    system_tmp: &dyn Fn() -> String,
) -> Vec<(String, String)> {
    let mut tmp: Option<String> = None;
    configured
        .iter()
        .map(|(key, value)| {
            let value = if value == SYSTEM_TMP {
                tmp.get_or_insert_with(system_tmp).clone()
            } else {
                value.clone()
            };
            (key.clone(), value)
        })
        .collect()
}

/// [`resolve_with`] using the real [`system_temp_dir`].
pub fn resolve(configured: &BTreeMap<String, String>) -> Vec<(String, String)> {
    resolve_with(configured, &system_temp_dir)
}

/// The user's system temp directory, independent of the caller's `TMPDIR`.
///
/// On macOS this is the per-user directory `getconf DARWIN_USER_TEMP_DIR`
/// prints (`/var/folders/…/T/`), the `TMPDIR` a login shell gets.
/// Elsewhere, or when `getconf` fails, it is `/tmp`.
pub fn system_temp_dir() -> String {
    if cfg!(target_os = "macos")
        && let Ok(output) = Command::new("getconf")
            .arg("DARWIN_USER_TEMP_DIR")
            .output()
        && output.status.success()
    {
        let dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !dir.is_empty() {
            return dir;
        }
    }
    "/tmp".to_string()
}

/// The environment for one agent launch: the `agent_env` entries first,
/// minus any key `own` also sets, then `own` (the variables the launch sets
/// for tm's own bookkeeping) unchanged.
pub fn with_agent_env(
    agent_env: &[(String, String)],
    own: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let own: Vec<(String, String)> = own.into_iter().collect();
    let mut env: Vec<(String, String)> = agent_env
        .iter()
        .filter(|(key, _)| !own.iter().any(|(own_key, _)| own_key == key))
        .cloned()
        .collect();
    env.extend(own);
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_string(), value.to_string())
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn validate_accepts_plain_values_and_the_system_tmp_sentinel() {
        assert_eq!(validate("TMPDIR", "/var/tmp/"), Ok(()));
        assert_eq!(validate("TMPDIR", SYSTEM_TMP), Ok(()));
        assert_eq!(validate("EMPTY", ""), Ok(()));
    }

    #[test]
    fn validate_rejects_keys_no_environment_can_hold() {
        for key in ["", "A=B", "NUL\0"] {
            assert_eq!(validate(key, "x"), Err(InvalidEntry::BadKey), "{key:?}");
        }
    }

    #[test]
    fn validate_rejects_tms_own_run_tracking_variables() {
        assert_eq!(
            validate("TSKMSTR_RUN_ID", "1"),
            Err(InvalidEntry::ReservedKey)
        );
    }

    #[test]
    fn validate_rejects_an_unknown_sentinel() {
        assert_eq!(
            validate("TMPDIR", "@system-temp"),
            Err(InvalidEntry::UnknownSentinel)
        );
    }

    #[test]
    fn resolve_with_substitutes_the_sentinel_and_keeps_other_values() {
        let resolved = resolve_with(
            &map(&[("TMPDIR", SYSTEM_TMP), ("FOO", "bar")]),
            &|| "/var/folders/xy/T/".to_string(),
        );
        assert_eq!(
            resolved,
            vec![pair("FOO", "bar"), pair("TMPDIR", "/var/folders/xy/T/")]
        );
    }

    #[test]
    fn resolve_with_never_asks_for_the_temp_dir_when_no_entry_uses_it() {
        let resolved = resolve_with(&map(&[("FOO", "bar")]), &|| {
            panic!("the sentinel is not used")
        });
        assert_eq!(resolved, vec![pair("FOO", "bar")]);
    }

    #[test]
    fn resolve_of_an_empty_table_is_empty() {
        assert!(resolve(&BTreeMap::new()).is_empty());
    }

    #[test]
    fn system_temp_dir_is_an_absolute_path() {
        assert!(system_temp_dir().starts_with('/'));
    }

    #[test]
    fn with_agent_env_puts_configured_entries_first_and_lets_tm_win_a_clash() {
        let env = with_agent_env(
            &[pair("TMPDIR", "/t/"), pair("PATH", "/configured")],
            vec![pair("TSKMSTR_SESSION_RUN_ID", "7"), pair("PATH", "/shim")],
        );
        assert_eq!(
            env,
            vec![
                pair("TMPDIR", "/t/"),
                pair("TSKMSTR_SESSION_RUN_ID", "7"),
                pair("PATH", "/shim"),
            ]
        );
    }

    #[test]
    fn with_agent_env_of_nothing_returns_the_launch_env_unchanged() {
        let own = vec![pair("TSKMSTR_SESSION_RUN_ID", "7")];
        assert_eq!(with_agent_env(&[], own.clone()), own);
    }
}
