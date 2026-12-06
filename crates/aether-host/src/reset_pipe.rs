//! AETHER-LOCAL-IDENTITY-2C: the reset pipe wire protocol.
//!
//! The implementation lives in `aether-platform-windows/src/uac_reset.rs`, beside
//! the Win32 code that creates and reads the pipe -- the platform crate cannot
//! depend on this composition root, so the protocol sits with the OS boundary and
//! is re-exported here for callers that only need the framing.
//!
//! The nonce is minted here rather than in the platform crate, so that crate does
//! not have to depend on a CSPRNG.

pub use aether_platform_windows::uac_reset::{
    decode, decode_challenge, encode, encode_challenge, pipe_name, read_challenge, read_message,
    write_challenge, write_message, ChallengeFrame, HelperMessage, HelperOutcome, PipeError,
    ACCEPT_TIMEOUT, MAX_MESSAGE_BYTES,
};

/// Mint a 256-bit nonce for a pipe name, rendered as 64 lowercase hex characters.
///
/// # Errors
///
/// [`PipeError::Unavailable`] when the OS CSPRNG fails.
pub fn mint_nonce() -> Result<String, PipeError> {
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| PipeError::Unavailable("no entropy".to_owned()))?;
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minted_nonce_is_unique_and_long() {
        let a = mint_nonce().expect("entropy");
        let b = mint_nonce().expect("entropy");
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn a_minted_nonce_is_lowercase_hex() {
        let nonce = mint_nonce().expect("entropy");
        assert!(
            nonce.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
            "{nonce}"
        );
    }
}
