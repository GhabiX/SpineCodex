/// The Spine Codex product version shown in the TUI, independent of protocol compatibility.
#[cfg(not(test))]
pub const CODEX_CLI_VERSION: &str = codex_install_context::distribution::PRODUCT_VERSION;

// Use the upstream development version in TUI unit fixtures. This keeps
// release numbers out of snapshots without rewriting rendered user content.
// The binary and service handshake always use their distribution versions.
#[cfg(test)]
pub const CODEX_CLI_VERSION: &str = "0.0.0";

/// Version negotiated with native Codex services, independent of the product release.
pub const CODEX_CLIENT_VERSION: &str = codex_install_context::distribution::CODEX_COMPAT_VERSION;
