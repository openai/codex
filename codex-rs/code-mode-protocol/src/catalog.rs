//! Selects how Code Mode presents tool metadata in ALL_TOOLS and its prompt.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolCatalogFormat {
    #[default]
    Legacy,
    Structured,
}
