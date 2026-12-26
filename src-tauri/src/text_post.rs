//! Unified text post-processing shared by both local Whisper and Groq cloud transcription.

/// Stock subtitle credits Whisper invents on silence or background noise.
pub const HALLUCINATION_MARKERS: &[&str] = &[
    "продолжение следует",
    "субтитры сделал",
    "субтитры создавал",
    "субтитры подогнал",
    "редактор субтитров",
    "dimatorzok",
    "спасибо за просмотр",
    "подписывайтесь на канал",
    "thank you for watching",
    "thanks for watching",
    "subtitles by",
];

fn has_cyrillic(text: &str) -> bool {
    text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

/// Wrap a user vocabulary list in a punctuated sentence so Whisper keeps proper punctuation.
pub fn build_whisper_prompt(raw_words: &str, language: &str) -> Option<String> {
    let words: Vec<&str> = raw_words
        .split([',', '\n'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return None;
    }
    let list = words.join(", ");
    let effective_lang = if language == "auto" {
        if has_cyrillic(&list) {
            "ru"
        } else {
            "en"
        }
    } else {
        language
    };

    Some(match effective_lang {
        "ru" => format!(
            "В тексте могут встречаться следующие термины: {}. Расставляй знаки препинания.",
            list
        ),
        "uk" => format!(
            "У тексті можуть зустрічатися такі терміни: {}. Розставляй розділові знаки.",
            list
        ),
        "de" => format!(
            "Im Text können folgende Begriffe vorkommen: {}. Verwende korrekte Zeichensetzung.",
            list
        ),
        _ => format!(
            "The following terms may appear: {}. Use proper punctuation.",
            list
        ),
    })
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_valid_core(core: &str) -> bool {
    !core.is_empty()
        && core.chars().any(char::is_alphanumeric)
        && core
            .chars()
            .all(|c| is_word_char(c) || c == '-' || c == '\'' || c == '\u{2019}')
}

/// Split a non-whitespace token into (leading_punct, core_word, trailing_punct).
fn split_token(token: &str) -> (&str, &str, &str) {
    let start = token.find(is_word_char).unwrap_or(token.len());
    let rest = &token[start..];
    let end_rel = rest
        .rfind(is_word_char)
        .map(|idx| idx + rest[idx..].chars().next().map_or(0, char::len_utf8))
        .unwrap_or(0);
    (&token[..start], &rest[..end_rel], &rest[end_rel..])
}

/// Collapse 3 or more consecutive identical words (case-insensitive) down to one, preserving
/// first-word casing, leading/trailing punctuation around the run, and surrounding whitespace.
pub fn collapse_runaway_repeats(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }

    // Tokenize into (preceding_whitespace, non_whitespace_token) plus trailing whitespace.
    let mut items: Vec<(&str, &str)> = Vec::new();
    let mut pos = 0;
    let bytes = text.as_bytes();
    while pos < bytes.len() {
        let ws_start = pos;
        while pos < bytes.len() {
            let ch = text[pos..].chars().next().unwrap();
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        let ws = &text[ws_start..pos];
        if pos >= bytes.len() {
            // Remaining slice is trailing whitespace; emit after loop.
            let mut out = String::with_capacity(text.len());
            collapse_items(&items, &mut out);
            out.push_str(ws);
            return out;
        }

        let tok_start = pos;
        while pos < bytes.len() {
            let ch = text[pos..].chars().next().unwrap();
            if !ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        items.push((ws, &text[tok_start..pos]));
    }

    let mut out = String::with_capacity(text.len());
    collapse_items(&items, &mut out);
    out
}

fn collapse_items(items: &[(&str, &str)], out: &mut String) {
    let mut i = 0;
    while i < items.len() {
        let (ws_i, tok_i) = items[i];
        let (lead_i, core_i, trail_i) = split_token(tok_i);

        let mut j = i + 1;
        let mut last_trail = trail_i;

        if is_valid_core(core_i) && trail_i.is_empty() {
            let key = core_i.to_lowercase();
            while j < items.len() {
                let (lead_j, core_j, trail_j) = split_token(items[j].1);
                if !lead_j.is_empty() || core_j.to_lowercase() != key {
                    break;
                }
                last_trail = trail_j;
                j += 1;
                if !trail_j.is_empty() {
                    break;
                }
            }
        }

        if j - i >= 3 {
            out.push_str(ws_i);
            out.push_str(lead_i);
            out.push_str(core_i);
            out.push_str(last_trail);
        } else {
            for &(ws, tok) in &items[i..j] {
                out.push_str(ws);
                out.push_str(tok);
            }
        }
        i = j;
    }
}

/// Narrow filter: drops only short segments consisting essentially of a known hallucination phrase.
pub fn is_hallucination(segment: &str) -> bool {
    let lower = segment.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    let lower_len = lower.chars().count();
    HALLUCINATION_MARKERS
        .iter()
        .any(|m| lower.contains(m) && lower_len <= m.chars().count() + 25)
}

/// Return an empty string if the whole transcription is a known Whisper hallucination.
pub fn filter_hallucination(text: &str) -> String {
    let trimmed = text.trim();
    if is_hallucination(trimmed) {
        String::new()
    } else {
        trimmed.to_string()
    }
}

/// Apply the full canonical cleanup pipeline to a transcription result.
pub fn post_process(text: &str) -> String {
    let collapsed = collapse_runaway_repeats(text);
    filter_hallucination(&collapsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_three_or_more() {
        assert_eq!(collapse_runaway_repeats("да да да да"), "да");
        assert_eq!(collapse_runaway_repeats("ну да да да."), "ну да.");
        assert_eq!(collapse_runaway_repeats("Да да ДА, хорошо"), "Да, хорошо");
    }

    #[test]
    fn keeps_pairs_and_punctuated_runs() {
        assert_eq!(collapse_runaway_repeats("да да"), "да да");
        assert_eq!(collapse_runaway_repeats("да, да, да"), "да, да, да");
        assert_eq!(collapse_runaway_repeats("привет мир"), "привет мир");
        assert_eq!(collapse_runaway_repeats("да да. да"), "да да. да");
    }

    #[test]
    fn handles_leading_punctuation_quotes_and_parens() {
        assert_eq!(collapse_runaway_repeats("(да да да)"), "(да)");
        assert_eq!(collapse_runaway_repeats("«Да да да»."), "«Да».");
        assert_eq!(collapse_runaway_repeats("\"ok ok ok\""), "\"ok\"");
        assert_eq!(collapse_runaway_repeats("да (да да да)"), "да (да)");
        assert_eq!(collapse_runaway_repeats("(да) (да) (да)"), "(да) (да) (да)");
    }

    #[test]
    fn handles_underscores_and_hyphenated_words() {
        assert_eq!(
            collapse_runaway_repeats("foo_bar foo_bar foo_bar"),
            "foo_bar"
        );
        assert_eq!(collapse_runaway_repeats("что-то что-то что-то!"), "что-то!");
        assert_eq!(
            collapse_runaway_repeats("по-русски по-русски по-русски"),
            "по-русски"
        );
        assert_eq!(collapse_runaway_repeats("что-то что-то"), "что-то что-то");
    }

    #[test]
    fn preserves_whitespace_and_newlines() {
        assert_eq!(
            collapse_runaway_repeats("Привет.\n\nДа да да!\nКонец."),
            "Привет.\n\nДа!\nКонец."
        );
        assert_eq!(
            collapse_runaway_repeats("  первая строка\nвторая строка  "),
            "  первая строка\nвторая строка  "
        );
        assert_eq!(collapse_runaway_repeats("да\nда"), "да\nда");
    }

    #[test]
    fn hallucination_filter_is_narrow() {
        assert!(is_hallucination("Продолжение следует..."));
        assert!(is_hallucination("  Субтитры сделал DimaTorzok  "));
        assert!(is_hallucination("Thank you for watching!"));
        assert!(!is_hallucination(
            "Я написал, что продолжение следует, в конце длинного письма коллегам по работе"
        ));
        assert_eq!(filter_hallucination("Продолжение следует..."), "");
        assert_eq!(filter_hallucination("  Привет, мир.  "), "Привет, мир.");
    }

    #[test]
    fn prompt_wrapping_all_languages_and_auto() {
        assert_eq!(build_whisper_prompt(" , \n ", "ru"), None);
        assert_eq!(
            build_whisper_prompt("агента, Sottora", "ru").unwrap(),
            "В тексте могут встречаться следующие термины: агента, Sottora. Расставляй знаки препинания."
        );
        assert_eq!(
            build_whisper_prompt("Привіт, Sottora", "uk").unwrap(),
            "У тексті можуть зустрічатися такі терміни: Привіт, Sottora. Розставляй розділові знаки."
        );
        assert_eq!(
            build_whisper_prompt("Übung, Sottora", "de").unwrap(),
            "Im Text können folgende Begriffe vorkommen: Übung, Sottora. Verwende korrekte Zeichensetzung."
        );
        assert_eq!(
            build_whisper_prompt("Kubernetes, Sottora", "en").unwrap(),
            "The following terms may appear: Kubernetes, Sottora. Use proper punctuation."
        );
        assert!(build_whisper_prompt("Sottora, диктовка", "auto")
            .unwrap()
            .starts_with("В тексте"));
        assert!(build_whisper_prompt("Sottora, whisper", "auto")
            .unwrap()
            .starts_with("The following terms"));
    }

    #[test]
    fn post_process_combines_repeat_and_hallucination_cleanup() {
        assert_eq!(post_process("  да да да да  "), "да");
        assert_eq!(post_process("  Спасибо за просмотр!  "), "");
    }
}
