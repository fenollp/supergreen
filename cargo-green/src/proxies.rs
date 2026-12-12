//! Proxy settings

/// Both cases, as Go reads both
pub(crate) const PROXY_VARS: &[&str] =
    &[HTTP_PROXY!(), HTTPS_PROXY!(), NO_PROXY!(), http_proxy!(), https_proxy!(), no_proxy!()];
