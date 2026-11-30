//! What a spoken reply asks of the model, and where its speech ends when the
//! reply is cut off. Typed Chat and Read aloud use none of this.

use agent_core::chat::assistant_answer;

/// A spoken reply's token budget. Two replies that reached it each held about
/// 35 s of speech (docs/stage-06-b2-local-voice.md).
pub(crate) const VOICE_MAX_TOKENS: u32 = 120;

/// Appended after the conversation's instructions for a voice turn only. The
/// wording was chosen on the 1.2B local model: naming an example offer made it
/// add that offer to every reply.
pub(crate) const VOICE_INSTRUCTIONS: &str = "Speak briefly. Give the direct answer in one to three short sentences, with no lists, markdown, headings or URLs. If more detail would help, offer it in a few words instead of giving it. When the user asks for more, share new facts in a few plain sentences.";

// Words whose period rarely ends a sentence.
const ABBREVIATIONS: &[&str] = &[
    "approx", "capt", "col", "dr", "e.g", "fig", "gen", "i.e", "jr", "lt", "mr", "mrs", "ms", "mt",
    "prof", "rev", "sgt", "sr", "st", "vs",
];

/// How many bytes of a reply that reached the token limit are spoken: through
/// its last complete sentence, or all of it when it has none.
pub(crate) fn spoken_prefix(reply: &str) -> usize {
    let answer = assistant_answer(reply);
    let (mut end, mut worded) = (None, false);
    for (byte, ch) in answer.char_indices() {
        worded |= ch.is_alphanumeric();
        let after = byte + ch.len_utf8();
        let boundary = match ch {
            '。' | '！' | '？' | '\n' => Some(after),
            '.' | '!' | '?' => {
                let rest =
                    answer[after..].trim_start_matches(['"', '\'', '”', '’', ')', ']', '*', '_']);
                let closed = rest.is_empty() || rest.starts_with(char::is_whitespace);
                (closed && !(ch == '.' && abbreviates(&answer[..byte])))
                    .then(|| answer.len() - rest.len())
            }
            _ => None,
        };
        if worded && boundary.is_some() {
            end = boundary;
        }
    }
    end.map_or(reply.len(), |end| reply.len() - answer.len() + end)
}

/// Whether a period after `before` belongs to an abbreviation, an initial or a
/// list number.
fn abbreviates(before: &str) -> bool {
    let line = before.rsplit('\n').next().unwrap_or_default().trim();
    if !line.is_empty() && line.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    let word = before
        .rsplit(|ch: char| !(ch.is_alphabetic() || ch == '.'))
        .next()
        .unwrap_or_default();
    // "U.S" ends in the initial "S"; the pronoun "I" ends ordinary sentences.
    let mut last = word.rsplit('.').next().unwrap_or_default().chars();
    let initial =
        matches!((last.next(), last.next()), (Some(ch), None) if ch.is_uppercase() && ch != 'I');
    initial
        || ABBREVIATIONS
            .iter()
            .any(|known| word.eq_ignore_ascii_case(known))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spoken(reply: &str) -> &str {
        &reply[..spoken_prefix(reply)]
    }

    #[test]
    fn a_cut_off_reply_is_spoken_through_its_last_complete_sentence() {
        for (reply, expected) in [
            ("Paris is lovely. It sits on the", "Paris is lovely."),
            ("Is it big? Yes! It has", "Is it big? Yes!"),
            ("He said \"go.\" Then they", "He said \"go.\""),
            ("巴黎很美。它位于", "巴黎很美。"),
            ("The sights include\nthe Louvre and", "The sights include\n"),
            ("It was built in 1889. It has", "It was built in 1889."),
        ] {
            assert_eq!(spoken(reply), expected, "{reply}");
        }
    }

    #[test]
    fn a_reply_that_ends_on_a_sentence_is_spoken_whole() {
        for reply in [
            "Paris is lovely.",
            "Paris is lovely. Shall I go on?",
            "It is **very old.**",
            "It was finished in 1889.",
        ] {
            assert_eq!(spoken(reply), reply);
        }
    }

    #[test]
    fn a_reply_without_a_sentence_end_is_spoken_whole() {
        for reply in [
            "Paris sits on the Seine and",
            "About 3.5 million people live in",
            "I met Dr. Smith near St. Paul and",
            "Writers such as J. K. Rowling and",
            "<think>\nnotes. more\n</think>\n\nParis sits on the",
            "",
        ] {
            assert_eq!(spoken(reply), reply);
        }
    }

    #[test]
    fn abbreviations_decimals_and_list_numbers_do_not_end_a_sentence() {
        for (reply, expected) in [
            ("Hello. The area is 105.4 square", "Hello."),
            ("Hello. I met Dr. Smi", "Hello."),
            ("Hello. Ask Mr. and Mrs. Lee about", "Hello."),
            ("Hello. Some foods, e.g. cheese and", "Hello."),
            ("Hello. Some foods, i.e. cheese and", "Hello."),
            ("Hello. The U.S. embassy is", "Hello."),
            ("Hello. The peak (Mt. Olympus) is", "Hello."),
            (
                "Sights:\n1. The Louvre.\n2. The Or",
                "Sights:\n1. The Louvre.\n",
            ),
            ("Sights:\n1. The Lou", "Sights:\n"),
        ] {
            assert_eq!(spoken(reply), expected, "{reply}");
        }
    }
}
