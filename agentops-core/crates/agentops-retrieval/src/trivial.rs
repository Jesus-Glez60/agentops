//! Prompts with nothing to recall on (H2): an acknowledgement ("ok",
//! "sigue") or a bare slash command. The previous turn's recall is still in
//! context, and searching on a word with no signal only adds noise. Kept
//! apart from `recall::STOPWORDS` on purpose: changing that list moves eval
//! ranks for every prompt, this check touches only whole-prompt matches.

/// Why a prompt was judged trivial; its `as_str` is what `recall_skipped`
/// events record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrivialReason {
    Ack,
    SlashCommand,
}

impl TrivialReason {
    pub fn as_str(self) -> &'static str {
        match self {
            TrivialReason::Ack => "ack",
            TrivialReason::SlashCommand => "slash_command",
        }
    }
}

/// Whole-prompt acknowledgements, English and Spanish, after `normalize`.
const ACKS: &[&str] = &[
    "ok", "okay", "k", "continue", "go on", "proceed", "yes", "y", "lgtm", "thanks", "ty", "thank you", "gracias", "ok gracias", "ok thanks", "sí", "si", "dale", "sigue", "listo", "va", "perfecto", "de acuerdo",
];

/// Lowercased, punctuation dropped, whitespace collapsed: "Ok, gracias!"
/// becomes "ok gracias".
fn normalize(prompt: &str) -> String {
    let cleaned: String = prompt.to_lowercase().chars().map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' }).collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `Some` when the whole prompt is an acknowledgement or a single slash
/// command token; anything with more content ("ok but also check X",
/// "/plan add a router", "k8s") recalls as usual.
pub fn is_trivial_prompt(prompt: &str) -> Option<TrivialReason> {
    let trimmed = prompt.trim();
    if trimmed.starts_with('/') && !trimmed.contains(char::is_whitespace) && trimmed.len() > 1 {
        return Some(TrivialReason::SlashCommand);
    }
    let normalized = normalize(trimmed);
    (!normalized.is_empty() && ACKS.contains(&normalized.as_str())).then_some(TrivialReason::Ack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledgements_and_bare_slash_commands_are_trivial_and_near_misses_are_not() {
        for p in ["ok", "OK.", "ok, gracias", "Ok gracias!", "continue", "lgtm", "sí", "Si", "dale", "sigue", "listo", "  proceed  ", "thanks!"] {
            assert_eq!(is_trivial_prompt(p), Some(TrivialReason::Ack), "{p:?}");
        }
        for p in ["/compact", "/clear"] {
            assert_eq!(is_trivial_prompt(p), Some(TrivialReason::SlashCommand), "{p:?}");
        }
        for p in ["k8s", "note", "fix the dale parser", "/plan add a router", "ok but also check X", "continue with the migration", "/", "...", "proceed with H1"] {
            assert_eq!(is_trivial_prompt(p), None, "{p:?}");
        }
    }
}
