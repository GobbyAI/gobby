/// Parts of the provider's native skill expansion envelope.
pub struct SkillExpansion<'a> {
    pub file_path: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub body: &'a str,
    pub trailing: &'a str,
}

/// Product help routing supplied by the caller from installed configuration.
pub trait HelpRouting {
    /// Return the route prefix for a bare route or an explicit help prompt.
    fn help_prefix(&self, prompt: &str) -> Option<String>;

    /// Return a replacement for this skill expansion, or retain the native prompt.
    fn rewrite_skill_expansion(&self, expansion: &SkillExpansion<'_>) -> Option<String>;
}
