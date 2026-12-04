//! Context: which kind of machine is this? (`environment` in the policy file:
//! prod, staging or dev). On a production host, commands that change the
//! machine must be confirmed by typing the host's name, so that a command
//! typed in the wrong terminal window is stopped.
//!
//! Which commands are "changing"? The journaled ones (svc, pkg, fw and user
//! actions that modify something), `edit`, `undo`, and anything the
//! destructive-command guard flags. Read-only commands and `--dry` previews
//! are never gated.
//!
//! Scripts cannot type, so on a production host a non-interactive shell
//! refuses to change anything unless NYX_CONFIRM_HOST is set to this host's
//! name: the script has to say which host it believes it is changing.

use crate::policy;
use crate::shell::Shell;
use crate::sysutil::{self, ask};

pub fn environment() -> &'static str {
    policy::get().environment.as_str()
}

pub fn is_prod() -> bool {
    environment() == "prod"
}

/// What the prompt shows for this environment (empty if none is set).
pub fn prompt_tag() -> &'static str {
    match environment() {
        "prod" => " \x1b[1;97;41m PROD \x1b[0m",
        "staging" => " \x1b[1;33m[staging]\x1b[0m",
        "dev" => " \x1b[1;32m[dev]\x1b[0m",
        _ => "",
    }
}

/// Does `answer` (typed or from the environment) name this host?
pub fn names_this_host(answer: &str, host: &str) -> bool {
    let a = answer.trim().to_lowercase();
    !a.is_empty() && a == host.trim().to_lowercase()
}

/// Asks the user to confirm a change on a production host.
/// `Ok(())` when the environment is not production or the host was named.
pub fn prod_gate(sh: &Shell, what: &str) -> Result<(), i32> {
    if !is_prod() {
        return Ok(());
    }
    let host = sysutil::hostname();
    if sh.interactive {
        let red = sysutil::isatty(2);
        let banner = format!("!! this is a PRODUCTION host ({})", host);
        if red {
            eprintln!("\x1b[1;31m{}\x1b[0m", banner);
        } else {
            eprintln!("{}", banner);
        }
        eprintln!("   about to run: {}", what);
        let a = ask(&format!("   Type the hostname ({}) to continue: ", host));
        if names_this_host(&a, &host) {
            return Ok(());
        }
        eprintln!("   cancelled: that is not this host's name.");
        return Err(1);
    }
    match std::env::var("NYX_CONFIRM_HOST") {
        Ok(v) if names_this_host(&v, &host) => Ok(()),
        _ => {
            eprintln!(
                "nyxsh: refusing to change the production host '{}' without confirmation.",
                host
            );
            eprintln!(
                "       to allow this script to run here, set NYX_CONFIRM_HOST={}",
                host
            );
            Err(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_names_are_compared_loosely_but_not_emptily() {
        assert!(names_this_host("Web1", "web1"));
        assert!(names_this_host("  web1\n", "web1"));
        assert!(!names_this_host("web2", "web1"));
        assert!(!names_this_host("", "web1"));
        assert!(!names_this_host("yes", "web1"));
    }

    #[test]
    fn the_tag_follows_the_environment() {
        // whatever policy this machine has, the tag must match it
        let known = matches!(environment(), "prod" | "staging" | "dev");
        assert_eq!(!prompt_tag().is_empty(), known);
        assert_eq!(is_prod(), environment() == "prod");
    }

    #[test]
    fn non_prod_never_gates() {
        if !is_prod() {
            let sh = Shell::new();
            assert!(prod_gate(&sh, "anything").is_ok());
        }
    }
}
