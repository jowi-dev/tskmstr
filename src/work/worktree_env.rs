//! Per-worktree environment variables written into a new worktree
//! (GitHub issue #288), configured as a `[work.worktree_env]` table.
//!
//! Every worktree tm creates on one machine shares whatever the repo's
//! devshell sets up, including the name of its test database. Two
//! worktrees that run tests against the same database share its table
//! locks, so one worktree's `TRUNCATE` can deadlock another worktree's
//! insert. A `[work.worktree_env]` entry gives each worktree its own value:
//!
//! ```toml
//! [work.worktree_env]
//! AXIOM_TEST_DATABASE_NAME = "axiom_test_{worktree_hash}"
//! ```
//!
//! When tm provisions a worktree, it renders each template and appends one
//! `export KEY='value'` line per entry to a file in the worktree,
//! [`DEFAULT_FILE`] unless `[work] worktree_env_file` names another. The
//! repo's devshell is expected to source that file, so every command run in
//! the worktree sees the values. tm writes the file only when it creates
//! the worktree; worktrees made by other tools do not get it.
//!
//! A template is used as written, except for these placeholders:
//!
//! - `{worktree_hash}`: the first [`HASH_LEN`] hex digits of the SHA-256
//!   of the worktree's absolute path, with symlinks resolved. A shell
//!   computes the same value with
//!   `printf %s "$(git rev-parse --show-toplevel)" | sha256sum | cut -c1-8`,
//!   so a test setup can derive the name itself when the file is missing.
//! - `{worktree_name}`: the worktree directory's name, e.g. `gh-288`.
//!
//! Config load rejects any other `{...}` placeholder, so a misspelled one
//! fails loudly instead of ending up in the value.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

/// The file tm writes the variables into when `[work] worktree_env_file`
/// is unset. tm already links the main checkout's `.env.local` into each
/// worktree; this file sits next to it for values that must differ per
/// worktree.
pub const DEFAULT_FILE: &str = ".env.local.override";

/// How many hex digits of the path hash `{worktree_hash}` expands to.
pub const HASH_LEN: usize = 8;

/// The placeholders a template may use.
const PLACEHOLDERS: [&str; 2] = ["worktree_hash", "worktree_name"];

/// Validated `[work.worktree_env]` and `[work] worktree_env_file` settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEnv {
    /// The file, relative to the worktree root, that the variables are
    /// appended to.
    pub file: String,
    /// Variable name to template. Empty means tm writes nothing.
    pub vars: BTreeMap<String, String>,
}

impl Default for WorktreeEnv {
    fn default() -> Self {
        WorktreeEnv {
            file: DEFAULT_FILE.to_string(),
            vars: BTreeMap::new(),
        }
    }
}

/// Why one `[work.worktree_env]` entry is invalid. Returned by [`validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidEntry {
    /// The key is not a shell variable name, so an `export` line cannot
    /// set it.
    BadKey,
    /// The template names a placeholder tm does not know.
    UnknownPlaceholder(String),
    /// The template has a `{` with no closing `}`. Holds the template from
    /// that `{` to its end.
    UnclosedBrace(String),
}

impl std::fmt::Display for InvalidEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvalidEntry::BadKey => write!(
                f,
                "the key must be a shell variable name (letters, digits and `_`, not starting with a digit)"
            ),
            InvalidEntry::UnknownPlaceholder(name) => write!(
                f,
                "unknown placeholder `{{{name}}}`; the known placeholders are {{worktree_hash}} and {{worktree_name}}"
            ),
            InvalidEntry::UnclosedBrace(rest) => {
                write!(f, "`{rest}` has a `{{` with no closing `}}`")
            }
        }
    }
}

/// Checks one configured entry. Config load calls this for every entry, so
/// [`render`] can assume each template is valid.
pub fn validate(key: &str, template: &str) -> Result<(), InvalidEntry> {
    let mut chars = key.chars();
    let starts_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if !starts_ok || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(InvalidEntry::BadKey);
    }
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            return Err(InvalidEntry::UnclosedBrace(rest[open..].to_string()));
        };
        let name = &after[..close];
        if !PLACEHOLDERS.contains(&name) {
            return Err(InvalidEntry::UnknownPlaceholder(name.to_string()));
        }
        rest = &after[close + 1..];
    }
    Ok(())
}

/// The first [`HASH_LEN`] hex digits of the SHA-256 of `path`'s bytes.
pub fn worktree_hash(path: &Path) -> String {
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..HASH_LEN].to_string()
}

/// Expands the placeholders in a template that [`validate`] accepted.
pub fn render(template: &str, hash: &str, name: &str) -> String {
    template
        .replace("{worktree_hash}", hash)
        .replace("{worktree_name}", name)
}

/// `value` in single quotes, with each `'` written as `'\''`, so a POSIX
/// shell reads it back unchanged.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Appends one `export KEY='value'` line per configured variable to
/// `env.file` inside `wt_path`, keeping anything the file already holds.
/// Returns the line to print, or `None` when no variables are configured.
/// Fails without writing when `env.file` is a symlink, such as the
/// `.env.local` link tm makes to the main checkout, or when git tracks it.
pub fn write(wt_path: &Path, env: &WorktreeEnv) -> io::Result<Option<String>> {
    if env.vars.is_empty() {
        return Ok(None);
    }
    // Hash the path with symlinks resolved, the form
    // `git rev-parse --show-toplevel` prints, so a test setup that hashes
    // that output gets the same value.
    let resolved = wt_path.canonicalize()?;
    let hash = worktree_hash(&resolved);
    let name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let path = wt_path.join(&env.file);
    // `provision_worktree` makes `.env.local` a symlink to the main
    // checkout's copy. Appending through a symlink would write this
    // worktree's values into a file other worktrees also read.
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(io::Error::other(format!(
            "{} is a symlink, so other checkouts would read these values too; set `[work] worktree_env_file` to a file of its own",
            env.file
        )));
    }
    // `info/exclude` does not hide a tracked file, so appending to one
    // would leave the worktree dirty and `tm work run` would refuse it.
    // `ls-files --error-unmatch` exits 0 only for a tracked path.
    let tracked = std::process::Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .args(["ls-files", "--error-unmatch", "--", &env.file])
        .output()?
        .status
        .success();
    if tracked {
        return Err(io::Error::other(format!(
            "git tracks {}, so writing to it would leave the worktree dirty; set `[work] worktree_env_file` to an untracked file",
            env.file
        )));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    for (key, template) in &env.vars {
        let value = render(template, &hash, &name);
        writeln!(file, "export {key}={}", shell_quote(&value))?;
    }
    exclude_unless_ignored(wt_path, &env.file)?;
    let keys: Vec<&str> = env.vars.keys().map(String::as_str).collect();
    Ok(Some(format!("Wrote {} to {}", keys.join(", "), env.file)))
}

/// Adds `/<file>` to the repository's `info/exclude` when git does not
/// already ignore `file` in the worktree at `wt_path`.
///
/// The file is new and untracked, so without this `git status` would show
/// it and `tm work run` would refuse to start in a dirty worktree. Git
/// reads `info/exclude` from the repository's common directory, so the
/// entry covers every worktree of the repo; it only hides a file tm
/// writes. Outside a git repository this does nothing.
fn exclude_unless_ignored(wt_path: &Path, file: &str) -> io::Result<()> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(wt_path)
            .args(args)
            .output()
    };
    // `check-ignore` exits 0 for an ignored path, 1 for one that is not
    // ignored, and 128 outside a repository.
    if git(&["check-ignore", "-q", "--", file])?.status.code() != Some(1) {
        return Ok(());
    }
    let output = git(&["rev-parse", "--git-common-dir"])?;
    if !output.status.success() {
        return Ok(());
    }
    let common = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let info = wt_path.join(common).join("info");
    std::fs::create_dir_all(&info)?;
    let mut exclude = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(info.join("exclude"))?;
    // A leading newline keeps the entry on its own line if the existing
    // file does not end with one; git skips the blank line.
    writeln!(exclude, "\n/{file}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn env(vars: &[(&str, &str)]) -> WorktreeEnv {
        WorktreeEnv {
            file: DEFAULT_FILE.to_string(),
            vars: vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn validate_accepts_known_placeholders_and_plain_text() {
        assert_eq!(validate("DB", "app_test_{worktree_hash}"), Ok(()));
        assert_eq!(validate("_X1", "{worktree_name}-{worktree_hash}"), Ok(()));
        assert_eq!(validate("PLAIN", "no placeholders"), Ok(()));
    }

    #[test]
    fn validate_rejects_keys_a_shell_cannot_export() {
        for key in ["", "1DB", "MY-DB", "A=B", "A B"] {
            assert_eq!(validate(key, "x"), Err(InvalidEntry::BadKey), "{key:?}");
        }
    }

    #[test]
    fn validate_rejects_unknown_or_unclosed_placeholders() {
        assert_eq!(
            validate("DB", "x_{ticket}"),
            Err(InvalidEntry::UnknownPlaceholder("ticket".to_string()))
        );
        assert_eq!(
            validate("DB", "x_{worktree_hash"),
            Err(InvalidEntry::UnclosedBrace("{worktree_hash".to_string()))
        );
        assert_eq!(
            InvalidEntry::UnclosedBrace("{worktree_hash".to_string()).to_string(),
            "`{worktree_hash` has a `{` with no closing `}`"
        );
    }

    #[test]
    fn worktree_hash_matches_sha256sum_of_the_path() {
        // printf %s /home/u/wt/gh-1 | sha256sum | cut -c1-8
        assert_eq!(worktree_hash(Path::new("/home/u/wt/gh-1")), "71542448");
        assert_eq!(worktree_hash(Path::new("/a")).len(), HASH_LEN);
    }

    #[test]
    fn render_expands_every_placeholder() {
        assert_eq!(
            render(
                "db_{worktree_hash}_{worktree_name}_{worktree_hash}",
                "abc",
                "gh-1"
            ),
            "db_abc_gh-1_abc"
        );
    }

    #[test]
    fn write_without_vars_writes_nothing() {
        let dir = tempdir().unwrap();
        assert_eq!(write(dir.path(), &env(&[])).unwrap(), None);
        assert!(!dir.path().join(DEFAULT_FILE).exists());
    }

    #[test]
    fn write_appends_export_lines_using_the_resolved_path() {
        let dir = tempdir().unwrap();
        let wt = dir.path().join("gh-7");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(wt.join(DEFAULT_FILE), "export KEEP=1\n").unwrap();

        let message = write(
            &wt,
            &env(&[("DB", "t_{worktree_hash}"), ("N", "{worktree_name}")]),
        )
        .unwrap()
        .unwrap();

        let hash = worktree_hash(&wt.canonicalize().unwrap());
        assert_eq!(
            std::fs::read_to_string(wt.join(DEFAULT_FILE)).unwrap(),
            format!("export KEEP=1\nexport DB='t_{hash}'\nexport N='gh-7'\n")
        );
        assert_eq!(message, format!("Wrote DB, N to {DEFAULT_FILE}"));
    }

    #[test]
    fn write_quotes_values_so_a_shell_reads_them_back_unchanged() {
        let dir = tempdir().unwrap();
        write(dir.path(), &env(&[("V", "it's $HOME")])).unwrap();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(". ./{DEFAULT_FILE} && printf %s \"$V\""))
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "it's $HOME");
    }

    #[test]
    fn write_refuses_a_file_that_is_a_symlink() {
        // provision_worktree links `.env.local` to the main checkout's copy.
        // Appending through that link would put this worktree's values in
        // the file every worktree shares.
        let dir = tempdir().unwrap();
        let shared = dir.path().join("main.env.local");
        std::fs::write(&shared, "export A=1\n").unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        std::os::unix::fs::symlink(&shared, wt.join(".env.local")).unwrap();
        let mut e = env(&[("V", "x")]);
        e.file = ".env.local".to_string();

        let err = write(&wt, &e).unwrap_err();

        assert!(err.to_string().contains("symlink"), "{err}");
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "export A=1\n");
    }

    #[test]
    fn write_refuses_a_file_git_tracks() {
        // `info/exclude` cannot hide a tracked file, so appending to one
        // leaves the worktree dirty and `tm work run` refuses to start.
        let dir = tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join(DEFAULT_FILE), "# template\n").unwrap();
        git(&["add", DEFAULT_FILE]);
        git(&["commit", "-qm", "track the env file"]);

        let err = write(dir.path(), &env(&[("V", "x")])).unwrap_err();

        assert!(err.to_string().contains("tracked"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(DEFAULT_FILE)).unwrap(),
            "# template\n"
        );
    }

    #[test]
    fn write_honours_a_configured_file_in_a_subdirectory() {
        let dir = tempdir().unwrap();
        let mut e = env(&[("V", "x")]);
        e.file = "config/.env.wt".to_string();
        write(dir.path(), &e).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config/.env.wt")).unwrap(),
            "export V='x'\n"
        );
    }
}
