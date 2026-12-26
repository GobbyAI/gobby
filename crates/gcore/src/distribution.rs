//! How this copy of Gobby was installed.

/// True when the Homebrew formula wrapper labels this process's distribution.
pub fn is_homebrew_distribution() -> bool {
    std::env::var("GOBBY_DISTRIBUTION")
        .is_ok_and(|distribution| distribution.trim().eq_ignore_ascii_case("homebrew"))
}
