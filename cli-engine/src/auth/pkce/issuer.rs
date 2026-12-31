//! The `iss` parameter of an authorization response (RFC 9207).
//!
//! A client that is sent a response it did not expect from the server it asked can
//! be tricked into redeeming a code at the wrong place (a mix-up attack). The
//! server names itself in the response's `iss` parameter so the client can tell.
//! The `id_token` nonce does not stand in for this: it is checked only after the
//! code has already been sent to the token endpoint.

use crate::{Result, error::CliCoreError};

/// What an authorization response's `iss` parameter must be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IssuerCheck {
    expected: String,
    /// Whether a response without `iss` is rejected. RFC 9207 section 2.4 requires
    /// that once the server has said it sends the parameter; a server that has not
    /// said so may omit it, but one that sends it is still held to `expected`.
    required: bool,
}

impl IssuerCheck {
    /// A check for a server known to send `iss`: a response without it is rejected.
    pub(super) fn required(expected: impl Into<String>) -> Self {
        Self {
            expected: expected.into(),
            required: true,
        }
    }

    /// A check for a server that has not said it sends `iss`: absence is accepted,
    /// but a value that is present must still match.
    pub(super) fn if_present(expected: impl Into<String>) -> Self {
        Self {
            expected: expected.into(),
            required: false,
        }
    }

    /// Checks the values the response carried for `iss`, in the order they appeared.
    ///
    /// The comparison is exact (RFC 3986 section 6.2.1 simple string comparison): no
    /// normalization, so a trailing slash is a different issuer. More than one `iss`
    /// is rejected, as RFC 9207 section 2.4 requires.
    ///
    /// # Errors
    ///
    /// Returns an error when `iss` is missing but required, repeated, or not the
    /// expected issuer. The message never echoes the received value, which came from
    /// the network and is shown on the user's terminal.
    pub(super) fn verify(&self, received: &[String]) -> Result<()> {
        match received {
            [] if self.required => Err(rejected(
                "the response has no issuer (iss) parameter, but the server is expected to send one",
            )),
            [] => Ok(()),
            [issuer] if *issuer == self.expected => Ok(()),
            [_] => Err(rejected(
                "the response names a different issuer than the one this login was sent to",
            )),
            _ => Err(rejected(
                "the response has more than one issuer (iss) parameter",
            )),
        }
    }
}

fn rejected(reason: &str) -> CliCoreError {
    CliCoreError::message(format!(
        "authorization response rejected: {reason} (possible mix-up attack)"
    ))
}
