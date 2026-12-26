use std::collections::HashSet;

use crate::redact::Vars;

macro_rules! envdocs {
    ($name:ident) => {
        include_str!(concat!("../docs/", $name!(), ".md"))
    };
    ($name:ident, $then:literal) => {
        include_str!(concat!("../docs/", $name!(), $then, ".md"))
    };
}

macro_rules! envdocs2 {
    ($name:ident) => {
        include_str!(concat!("../../docs/", $name!(), ".md"))
    };
    ($name:ident, $then:literal) => {
        include_str!(concat!("../../docs/", $name!(), $then, ".md"))
    };
}

macro_rules! envname {
    ($name:ident) => {
        // Eponym string literal
        macro_rules! $name {
            () => {
                stringify!($name)
            };
        }
        // Same literal, $-prefixed
        #[allow(non_upper_case_globals, unused)]
        pub(crate) const $name: &str = concat!("$", $name!());
    };
}

// Keep these sorted case-insensitively, with `_` before letters
envname!(BUILDKIT_HOST);
envname!(BUILDX_BUILDER); // buildx'
envname!(BUILDX_CONFIG); // buildx setting we read/write
envname!(CARGO); // rustup setting we read
envname!(CARGO_BIN_NAME); // cargo setting we read
envname!(CARGO_BUILD_INCREMENTAL); // cargo setting we read
envname!(CARGO_CRATE_NAME); // cargo setting we read
envname!(CARGO_ENCODED_RUSTFLAGS); // cargo setting we read/write/canonicalize
envname!(CARGO_INCREMENTAL); // cargo setting we read/write
envname!(CARGO_MANIFEST_DIR); // cargo setting we read
envname!(CARGO_PKG_NAME); // cargo setting we read
envname!(CARGO_PKG_VERSION); // cargo setting we read
envname!(CARGO_PRIMARY_PACKAGE); // cargo setting we read
envname!(CARGO_RUSTC_CURRENT_DIR); // cargo setting we write
envname!(CARGO_TARGET_DIR); // cargo setting we read/write
envname!(CARGO_TERM_COLOR); // cargo setting we read
envname!(CARGOGREEN); // sentinel
envname!(CARGOGREEN_ADD_APK);
envname!(CARGOGREEN_ADD_APT);
envname!(CARGOGREEN_BASE_IMAGE);
envname!(CARGOGREEN_BUILDER_IMAGE);
envname!(CARGOGREEN_BUILDKIT_TLSDIR);
envname!(CARGOGREEN_CACHE_FROM_IMAGES);
envname!(CARGOGREEN_CACHE_IMAGES);
envname!(CARGOGREEN_CACHE_TO_IMAGES);
envname!(CARGOGREEN_COMPONENTS);
envname!(CARGOGREEN_EXPERIMENT);
envname!(CARGOGREEN_FINAL_PATH);
envname!(CARGOGREEN_LOG);
envname!(CARGOGREEN_LOG_PATH);
envname!(CARGOGREEN_LOG_STYLE);
envname!(CARGOGREEN_PKG_); // Prefix: one variable per package expression
envname!(CARGOGREEN_PLUGINSETTINGS); // Internal: where rustc wrappers get the cargo plugin's settings from (see `chitchat`)
envname!(CARGOGREEN_REGISTRY_MIRRORS);
envname!(CARGOGREEN_RESULTS_BASE_URL);
envname!(CARGOGREEN_RESULTS_S3_ACCESS_KEY_ID);
envname!(CARGOGREEN_RESULTS_S3_BUCKET);
envname!(CARGOGREEN_RESULTS_S3_ENDPOINT);
envname!(CARGOGREEN_RESULTS_S3_REGION);
envname!(CARGOGREEN_RESULTS_S3_SECRET_ACCESS_KEY);
envname!(CARGOGREEN_RUNNER);
envname!(CARGOGREEN_SET_ENVS);
envname!(CARGOGREEN_SYNTAX_IMAGE);
envname!(CARGOGREEN_TOML);
envname!(CONTAINER_CONNECTION); // podman setting we read
envname!(CONTAINER_HOST); // podman setting we read
envname!(DOCKER_BUILDKIT);
envname!(DOCKER_CERT_PATH); // docker setting we read
envname!(DOCKER_CONFIG); // docker setting we read
envname!(DOCKER_CONTEXT);
envname!(DOCKER_HOST);
envname!(DOCKER_TLS); // docker setting we read
envname!(DOCKER_TLS_VERIFY); // docker setting we read
envname!(HOST); // cargo setting we read (build scripts)
envname!(HTTP_PROXY);
envname!(http_proxy); // As HTTP_PROXY: curl and Go also read these
envname!(HTTPS_PROXY);
envname!(https_proxy);
envname!(NO_COLOR); // https://no-color.org setting we read
envname!(NO_PROXY);
envname!(no_proxy);
envname!(OUT_DIR); // cargo setting we read
envname!(PATH);
envname!(RUSTC_WRAPPER); // cargo setting we read/write
envname!(RUSTUP_DIST_SERVER); // rustup setting we read
envname!(RUSTUP_TOOLCHAIN); // rustup setting we read
envname!(TARGET); // cargo setting we read (build scripts)

const OURS: &[&str] = &[
    CARGOGREEN_LOG_PATH!(),
    CARGOGREEN_LOG!(),
    CARGOGREEN_LOG_STYLE!(),
    CARGOGREEN_RUNNER!(),
    CARGOGREEN_BUILDER_IMAGE!(),
    CARGOGREEN_BUILDKIT_TLSDIR!(),
    CARGOGREEN_SYNTAX_IMAGE!(),
    CARGOGREEN_REGISTRY_MIRRORS!(),
    CARGOGREEN_CACHE_IMAGES!(),
    CARGOGREEN_CACHE_FROM_IMAGES!(),
    CARGOGREEN_CACHE_TO_IMAGES!(),
    CARGOGREEN_FINAL_PATH!(),
    CARGOGREEN_BASE_IMAGE!(),
    CARGOGREEN_SET_ENVS!(),
    CARGOGREEN_PKG_!(),
    CARGOGREEN_COMPONENTS!(),
    CARGOGREEN_ADD_APT!(),
    CARGOGREEN_ADD_APK!(),
    CARGOGREEN_EXPERIMENT!(),
    CARGOGREEN_RESULTS_BASE_URL!(),
    CARGOGREEN_RESULTS_S3_ENDPOINT!(),
    CARGOGREEN_RESULTS_S3_BUCKET!(),
    CARGOGREEN_RESULTS_S3_REGION!(),
    CARGOGREEN_RESULTS_S3_ACCESS_KEY_ID!(),
    CARGOGREEN_RESULTS_S3_SECRET_ACCESS_KEY!(),
    CARGOGREEN_TOML!(),
];

pub(crate) const PREFIX: &str = concat!(CARGOGREEN!(), "_");

pub(crate) fn find_unknowns(env: &Vars) -> Vec<&str> {
    let ours = OURS.iter().collect::<HashSet<_>>();
    // Those ending with `_` are prefixes
    let prefixes: Vec<_> = OURS.iter().filter(|var| var.ends_with('_')).collect();
    env.keys()
        .filter(|var| var.starts_with(PREFIX))
        .filter(|var| !ours.contains(&var.as_str()))
        .filter(|var| !prefixes.iter().any(|prefix| var.starts_with(*prefix)))
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
}

/// [`snapbox::assert_data_eq!`] with path normalization off.
///
/// Containerfiles are full of `\` line continuations, which snapbox would otherwise
/// rewrite to `/` as if they were Windows path separators, so every `RUN` line would
/// compare equal no matter which one it was.
///
/// Like the macro it wraps, `SNAPSHOTS=overwrite` updates the inline `str![[…]]`.
#[cfg(test)]
macro_rules! assert_snapshots_eq {
    ($actual:expr, $expected:expr $(,)?) => {{
        let actual = ::snapbox::IntoData::into_data($actual);
        let expected = ::snapbox::IntoData::into_data($expected);
        ::snapbox::Assert::new()
            .action_env(::snapbox::assert::DEFAULT_ACTION_ENV)
            .normalize_paths(false)
            .eq(actual, expected);
    }};
}
