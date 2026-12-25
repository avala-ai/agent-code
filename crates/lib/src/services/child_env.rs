//! Environment of the processes started on behalf of the model, a project
//! or a plugin (`security.env_allowlist`).

use std::ffi::OsStr;

/// Whether a child started under `allowlist` inherits the variable `name`.
/// An empty list means no restriction.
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
}
