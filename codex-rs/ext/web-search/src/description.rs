//! Select the standalone search instructions for the current step's model.

// Keep examples and usage hints for these models, including provider-qualified IDs.
const STANDARD_PROMPT_MODELS: &[&str] = &[
    "gpt-5.6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-6-astra",
    "gpt-6-luna",
    "gpt-6-sol",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
];

pub(crate) fn web_run_description(
    model_slug: Option<&str>,
    supports_literature_search: bool,
) -> &'static str {
    let slug = model_slug.unwrap_or_default();
    if STANDARD_PROMPT_MODELS
        .iter()
        .any(|&name| slug.contains(name))
    {
        return include_str!("../web_run_description.md");
    }
    if supports_literature_search {
        concat!(
            include_str!("../web_run_compact_description.md"),
            "\n## Literature search guidance\n",
            "For arXiv papers, web search queries search titles and abstracts, while \
             literature_search_query also searches the full text. Relevant papers may be missed \
             when the information you need appears only in the body of the paper. You can use \
             literature_search_query when answering requires finding research papers and arXiv \
             is a relevant source.\n",
        )
    } else {
        include_str!("../web_run_compact_description.md")
    }
}

#[cfg(test)]
#[path = "description_tests.rs"]
mod tests;
