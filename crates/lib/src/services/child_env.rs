//! Environment of the processes started on behalf of the model, a project
//! or a plugin (`security.env_allowlist`).

use std::ffi::OsStr;

/// Whether a child started under `allowlist` inherits the variable `name`.
/// An empty list means no restriction. Windows variable names are not
/// case-sensitive, so there the list is not either.
pub(crate) fn inherits(allowlist: &[String], name: &OsStr) -> bool {
    allowlist.is_empty()
        || allowlist.iter().any(|allowed| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(allowed)
            } else {
                name == OsStr::new(allowed)
            }
        })
}

/// Keep the variables of this process that `allowlist` does not name out of
/// `cmd`. Call it before setting the variables the command itself needs, so
/// that those are always passed.
///
/// The variables are removed one by one instead of with `env_clear`: the
/// sandbox strategies build a new command from the old one, and
/// `Command::get_envs` reports removals but not a clear.
pub fn restrict(cmd: &mut std::process::Command, allowlist: &[String]) {
    for (name, _) in std::env::vars_os() {
        if !inherits(allowlist, &name) {
            cmd.env_remove(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn an_empty_list_inherits_everything() {
        assert!(inherits(&[], OsStr::new("ANYTHING")));
    }

    #[test]
    fn a_list_is_exact() {
        let list = ["PATH".to_string()];
        assert!(inherits(&list, OsStr::new("PATH")));
        assert!(!inherits(&list, OsStr::new("PATH_EXTRA")));
        assert!(!inherits(&list, OsStr::new("HOME")));
        assert_eq!(inherits(&list, OsStr::new("Path")), cfg!(windows));
    }

    #[test]
    fn restrict_removes_only_unlisted_variables() {
        let _guard = crate::test_support::EnvGuard::set_many(&[
            ("AGENT_CODE_TEST_LISTED", Path::new("a")),
            ("AGENT_CODE_TEST_UNLISTED", Path::new("b")),
        ]);
        let mut cmd = std::process::Command::new("unused");
        restrict(&mut cmd, &["AGENT_CODE_TEST_LISTED".to_string()]);

        let removed: Vec<&OsStr> = cmd
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name)
            .collect();
        assert!(removed.contains(&OsStr::new("AGENT_CODE_TEST_UNLISTED")));
        assert!(!removed.contains(&OsStr::new("AGENT_CODE_TEST_LISTED")));
    }

    /// The names are listed in a different case than they are set in.
    #[cfg(windows)]
    #[test]
    fn a_windows_child_receives_only_listed_variables() {
        let _guard = crate::test_support::EnvGuard::set_many(&[
            ("AGENT_CODE_TEST_LISTED", Path::new("kept")),
            ("AGENT_CODE_TEST_UNLISTED", Path::new("withheld")),
        ]);
        let mut cmd = std::process::Command::new("cmd");
        restrict(
            &mut cmd,
            &["systemroot", "agent_code_test_listed"].map(String::from),
        );
        cmd.env("AGENT_CODE_TEST_EXPLICIT", "passed");

        let out = cmd.args(["/D", "/C", "set"]).output().unwrap();
        let vars = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{vars}");
        assert!(vars.contains("AGENT_CODE_TEST_LISTED=kept"), "{vars}");
        assert!(vars.contains("AGENT_CODE_TEST_EXPLICIT=passed"), "{vars}");
        assert!(!vars.contains("AGENT_CODE_TEST_UNLISTED"), "{vars}");
    }
}
