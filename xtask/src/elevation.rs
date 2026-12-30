//! Whether this process may do what an administrator may.

use syspilot_proto::win::{current_process_token, token_is_elevated};

/// Fails unless this process is elevated, saying that `why`.
pub fn require_elevation(why: &str) -> Result<(), String> {
    let elevated = current_process_token()
        .and_then(|token| token_is_elevated(&token))
        .map_err(|error| format!("(environment): cannot tell whether this is elevated: {error}"))?;
    verdict(elevated, why)
}

fn verdict(elevated: bool, why: &str) -> Result<(), String> {
    if elevated {
        Ok(())
    } else {
        Err(format!(
            "(environment): expected an elevated terminal ({why}) | received: a standard user"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standard_user_is_told_why() {
        assert_eq!(verdict(true, "x"), Ok(()));
        assert_eq!(
            verdict(false, "the test installs a service").unwrap_err(),
            "(environment): expected an elevated terminal (the test installs a service) | received: a standard user"
        );
    }

    #[test]
    fn this_process_can_be_asked() {
        // Either answer is right; it must not be a failure to ask.
        if let Err(message) = require_elevation("a test") {
            assert!(message.ends_with("received: a standard user"), "{message}");
        }
    }
}
