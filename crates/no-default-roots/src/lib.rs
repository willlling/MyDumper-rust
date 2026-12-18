//! mysql 26.0.1 imports this slice before adding the configured roots.
//! Keep the same type with no ambient trust. Review src/io/tls/rustls_io.rs
//! and the resolved dependency graph on every driver upgrade.
#![no_std]
#![forbid(unsafe_code)]

pub const TLS_SERVER_ROOTS: &[rustls_pki_types::TrustAnchor<'static>] = &[];
