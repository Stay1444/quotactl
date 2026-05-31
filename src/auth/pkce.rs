use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use sha2::{Digest, Sha256};

pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
}

pub fn generate() -> PkceChallenge {
    generate_with_random_bytes::<64>()
}

pub fn generate_compact() -> PkceChallenge {
    generate_with_random_bytes::<32>()
}

fn generate_with_random_bytes<const N: usize>() -> PkceChallenge {
    let mut bytes = [0u8; N];
    rand::thread_rng().fill_bytes(&mut bytes);
    let verifier = URL_SAFE_NO_PAD.encode(bytes);

    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);

    PkceChallenge {
        verifier,
        challenge,
    }
}

pub fn random_state() -> String {
    random_state_with_bytes::<16>()
}

pub fn random_state_compact() -> String {
    random_state_with_bytes::<32>()
}

fn random_state_with_bytes<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_base64url_no_pad(s: &str) -> bool {
        s.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    }

    #[test]
    fn generated_pkce_values_are_base64url_without_padding() {
        let pkce = generate();

        assert_eq!(pkce.verifier.len(), 86);
        assert_eq!(pkce.challenge.len(), 43);
        assert!(is_base64url_no_pad(&pkce.verifier));
        assert!(is_base64url_no_pad(&pkce.challenge));
    }

    #[test]
    fn random_state_is_base64url_without_padding() {
        let state = random_state();

        assert_eq!(state.len(), 22);
        assert!(is_base64url_no_pad(&state));
    }

    #[test]
    fn compact_pkce_matches_claude_code_lengths() {
        let pkce = generate_compact();
        let state = random_state_compact();

        assert_eq!(pkce.verifier.len(), 43);
        assert_eq!(pkce.challenge.len(), 43);
        assert_eq!(state.len(), 43);
        assert!(is_base64url_no_pad(&pkce.verifier));
        assert!(is_base64url_no_pad(&pkce.challenge));
        assert!(is_base64url_no_pad(&state));
    }
}
