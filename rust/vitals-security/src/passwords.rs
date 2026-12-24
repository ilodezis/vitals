//! bcrypt password hashing with 72-byte UTF-8 truncation and async wrappers.
//!
//! bcrypt only considers the first 72 bytes of a password. Truncating the UTF-8
//! encoding explicitly keeps existing hashes and newly minted hashes aligned
//! even for non-ASCII or long passwords.

use std::sync::OnceLock;
use tokio::sync::Semaphore;

/// bcrypt's maximum input length in bytes.
pub const BCRYPT_MAX_BYTES: usize = 72;
/// Production bcrypt cost (`$2b$12$...`).
pub const BCRYPT_ROUNDS: u32 = 12;
/// Fast bcrypt cost available for explicit test/tooling calls.
pub const BCRYPT_TEST_ROUNDS: u32 = 4;

// Precomputed valid cost-12 bcrypt hash for timing equalization when a user or
// public-report token does not exist (avoids runtime generation failure and
// removes the old Mutex<HashMap> cache).
const DUMMY_HASH_COST_12: &str = "$2b$12$R9h/cIPz0gi.URNNX3kh2OPST9/PgBkqquzi.Ss7KIUgO2t0jWMUW";

// Cap concurrent blocking bcrypt operations so a burst of login/unlock POSTs
// cannot exhaust Tokio's blocking thread pool.
const MAX_CONCURRENT_BCRYPT: usize = 4;

fn bcrypt_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(MAX_CONCURRENT_BCRYPT))
}

/// UTF-8 encode a password and truncate it at bcrypt's 72-byte limit.
pub fn encode_password(password: &str) -> Vec<u8> {
    let bytes = password.as_bytes();
    let end = bytes.len().min(BCRYPT_MAX_BYTES);
    bytes[..end].to_vec()
}

/// The bcrypt cost used by Vitals in this build.
///
/// Always returns [`BCRYPT_ROUNDS`] in production builds so stray environment
/// variables cannot silently downgrade hashing strength.
pub fn bcrypt_rounds() -> u32 {
    #[cfg(test)]
    {
        BCRYPT_TEST_ROUNDS
    }
    #[cfg(not(test))]
    {
        BCRYPT_ROUNDS
    }
}

/// Hash a password with the environment-appropriate bcrypt cost.
pub fn hash_password(password: &str) -> Result<String, String> {
    hash_password_with_cost(password, bcrypt_rounds())
}

/// Hash a password with an explicit bcrypt cost (tests/tooling).
pub fn hash_password_with_cost(password: &str, cost: u32) -> Result<String, String> {
    bcrypt::hash(encode_password(password), cost).map_err(|e| e.to_string())
}

/// Async wrapper around [`hash_password`] executed on Tokio's blocking pool
/// with bounded concurrency.
pub async fn hash_password_async(password: String) -> Result<String, String> {
    let _permit = bcrypt_semaphore()
        .acquire()
        .await
        .map_err(|e| format!("bcrypt semaphore closed: {e}"))?;
    tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|e| format!("bcrypt task failed: {e}"))?
}

/// Verify a password against a bcrypt hash (`$2b$`, `$2a$`, `$2y$` accepted
/// by the crate). Missing/empty/invalid hashes and invalid input return false.
pub fn verify_password(password: &str, hashed: Option<&str>) -> bool {
    let Some(hashed) = hashed.filter(|h| !h.is_empty()) else {
        return false;
    };
    bcrypt::verify(encode_password(password), hashed).unwrap_or(false)
}

/// Async wrapper around [`verify_password`] executed on Tokio's blocking pool
/// with bounded concurrency.
pub async fn verify_password_async(password: String, hashed: Option<String>) -> bool {
    let Ok(_permit) = bcrypt_semaphore().acquire().await else {
        return false;
    };
    tokio::task::spawn_blocking(move || verify_password(&password, hashed.as_deref()))
        .await
        .unwrap_or(false)
}

fn dummy_hash(cost: u32) -> &'static str {
    if cost == BCRYPT_ROUNDS {
        return DUMMY_HASH_COST_12;
    }
    static TEST_HASH: OnceLock<String> = OnceLock::new();
    TEST_HASH
        .get_or_init(|| {
            bcrypt::hash(b"timing-equalizer", cost)
                .unwrap_or_else(|_| DUMMY_HASH_COST_12.to_string())
        })
        .as_str()
}

/// Run one bcrypt verification against a throwaway hash, then return false.
///
/// Used on the login path when the username does not match so "wrong user"
/// and "wrong password" take the same wall-clock time.
pub fn verify_password_dummy(password: &str) -> bool {
    let _ = verify_password(password, Some(dummy_hash(bcrypt_rounds())));
    false
}

/// Async wrapper around [`verify_password_dummy`] executed on Tokio's blocking
/// pool with bounded concurrency.
pub async fn verify_password_dummy_async(password: String) -> bool {
    let Ok(_permit) = bcrypt_semaphore().acquire().await else {
        return false;
    };
    let _ = tokio::task::spawn_blocking(move || verify_password_dummy(&password)).await;
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    // bcrypt 5.1 / rounds 4 compatibility fixtures.
    const PASSWORD_HASH: &str = "$2b$04$Qyb6H7DFLg72MxOMggHq8uU9pAmOtyQQFRxSbrN6rKg0AUpZI8/h6";
    const LONG_HASH: &str = "$2b$04$c8gb.y2y0AJo4KYVVOxj/eEmOA.KUlvQMmHVBg6I0M3Jiyg8iKKjy";
    const HASH_72: &str = "$2b$04$TBMdZZSHDRJ1dv3gTjKPAORyPbGoUntkaigqYkRdn9F2rHOAcoHm2";
    const LONG_PASSWORD: &str =
        "pässword-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

    #[test]
    fn verifies_bcrypt_hash() {
        assert!(verify_password("password", Some(PASSWORD_HASH)));
        assert!(!verify_password("wrong", Some(PASSWORD_HASH)));
        assert!(!verify_password("password", None));
        assert!(!verify_password("password", Some("")));
        assert!(!verify_password("password", Some("not-a-bcrypt-hash")));
    }

    #[test]
    fn truncates_utf8_at_72_bytes() {
        assert!(verify_password(LONG_PASSWORD, Some(LONG_HASH)));
        // The suffix after the first 72 bytes is ignored by bcrypt.
        assert!(verify_password(
            "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxIGNORED-SUFFIX",
            Some(HASH_72)
        ));
    }

    #[test]
    fn rust_hash_is_bcrypt_and_verifies() {
        let hash = hash_password_with_cost("password", 4).expect("hash");
        assert!(hash.starts_with("$2b$04$"));
        assert!(bcrypt::verify(b"password", &hash).unwrap());
        assert!(verify_password("password", Some(&hash)));
        assert!(!verify_password("Password", Some(&hash)));
    }

    #[test]
    fn dummy_verification_always_false() {
        assert!(!verify_password_dummy("password"));
    }

    #[test]
    fn static_dummy_hash_cost_12_is_valid() {
        assert!(DUMMY_HASH_COST_12.starts_with("$2b$12$"));
        assert!(!verify_password("wrong", Some(DUMMY_HASH_COST_12)));
    }

    #[tokio::test]
    async fn async_hash_and_verify_round_trip() {
        let hash = hash_password_async("secret-pass".to_string())
            .await
            .expect("hash");
        assert!(verify_password_async("secret-pass".to_string(), Some(hash.clone())).await);
        assert!(!verify_password_async("wrong".to_string(), Some(hash)).await);
        assert!(!verify_password_dummy_async("secret-pass".to_string()).await);
    }
}
