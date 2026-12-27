//! The app's HTTP client, for the update check and app keys: reqwest on the
//! Tokio runtime, TLS by rustls with graviola's crypto (Rust and assembly:
//! no C compiler for the phone's build, post-quantum key exchange included),
//! certificates checked against the phone's own store.
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub(crate) enum ClientError {
    #[error("this CPU lacks the crypto instructions TLS needs here")]
    Cpu,
    #[error("{0}")]
    Build(#[from] reqwest::Error),
}

/// A client, if TLS can run here.
pub(crate) fn client() -> Result<reqwest::Client, ClientError> {
    if !cpu_supported() {
        return Err(ClientError::Cpu);
    }
    // Already installed by an earlier client: fine.
    let _ = rustls_graviola::default_provider().install_default();
    Ok(reqwest::Client::builder()
        // GitHub refuses requests without one.
        .user_agent(concat!("ElectricEel/", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        .build()?)
}

/// Whether graviola runs on this CPU: it asserts its CPU features at first
/// use, and a panic would end the app (`panic = "abort"`). Its documented
/// requirements; any other architecture has none of its code.
fn cpu_supported() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("neon")
            && std::arch::is_aarch64_feature_detected!("aes")
            && std::arch::is_aarch64_feature_detected!("pmull")
            && std::arch::is_aarch64_feature_detected!("sha2")
    }
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("aes")
            && std::arch::is_x86_feature_detected!("ssse3")
            && std::arch::is_x86_feature_detected!("avx")
            && std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("adx")
            && std::arch::is_x86_feature_detected!("bmi2")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        false
    }
}

/// What went wrong with a request, in words: reqwest's own message only
/// says the request failed ("error sending request for url ..."); the cause
/// is in its sources.
pub(crate) fn cause(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "no answer in time".into();
    }
    let mut cause: &dyn std::error::Error = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}
