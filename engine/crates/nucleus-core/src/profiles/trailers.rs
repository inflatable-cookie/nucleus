//! Author models named by a pull request's `Co-Authored-By:` commit trailers.

use std::collections::BTreeSet;

/// The most models one author record holds.
const LIMIT: usize = 16;

/// Concrete provider/model names from co-author trailers. A name that does not
/// identify one versioned model, such as an editor or a bare family, is ignored.
#[must_use]
pub fn trailer_models<'a>(messages: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let models: BTreeSet<_> = messages
        .into_iter()
        .flat_map(str::lines)
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("co-authored-by")
                .then(|| named_model(value))
                .flatten()
        })
        .collect();
    models.into_iter().take(LIMIT).collect()
}

/// Read `Claude Opus 5.5 (1M context) <email>` or a model ID as `provider/model`.
fn named_model(value: &str) -> Option<String> {
    let name = value.split(['<', '(']).next()?.trim().to_ascii_lowercase();
    let id = name.split_whitespace().collect::<Vec<_>>().join("-");
    if id.len() > 100
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
    {
        return None;
    }
    let (family, rest) = id.split_once('-')?;
    let versioned = |part: &str| part.starts_with(|c: char| c.is_ascii_digit());
    match family {
        // Claude model IDs spell the version with hyphens.
        "claude" => rest
            .split(['-', '.'])
            .any(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
            .then(|| format!("anthropic/{}", id.replace('.', "-"))),
        "gpt" => versioned(rest).then(|| format!("openai/{id}")),
        "gemini" => versioned(rest).then(|| format!("google/{id}")),
        _ => None,
    }
}
