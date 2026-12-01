//! Which recognised text goes to the vision model with a screen question, and
//! the prompt that carries it. Pure: nothing here performs I/O, keeps
//! anything or measures tokens itself.
//!
//! The text and the question are untrusted data. They are cleaned here so they
//! hold no control characters, and the vision helper tokenizes the whole
//! prompt without special tokens, so nothing in them can reach the chat
//! template.

use std::{cmp::Reverse, collections::HashSet};

use agent_core::vision::{MAX_VISION_COUNT_BYTES, MAX_VISION_COUNT_LINES, MAX_VISION_PROMPT_BYTES};
use zeroize::Zeroizing;

/// Vision-model tokens of screen text, counted line by line with each line's
/// break. The break that ends the text is allowed on top, as measured in
/// 06-C1b.
pub(crate) const SELECTION_TOKENS: u32 = 600;
/// Most bytes of screen text in a prompt, whatever its script.
pub(crate) const MAX_SELECTION_BYTES: usize = 4 * 1024;

/// Words that say nothing about which line answers a question.
const STOPWORDS: [&str; 33] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "did", "do", "does", "for", "from", "has",
    "have", "how", "in", "is", "it", "its", "many", "not", "of", "on", "or", "shown", "that",
    "the", "there", "this", "to", "what", "which",
];
/// Asks for a short answer and an admission of doubt, nothing more.
const INSTRUCTION: &str = "Answer the question about this screenshot briefly from the image and \
                           the screen text, and if you are unsure, say you cannot tell instead \
                           of guessing.";

/// A character of untrusted text on one line: no control characters, and none
/// of the marks that reorder what is displayed. Joiners are kept.
fn cleaned(character: char) -> Option<char> {
    match character {
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => None,
        '\u{2028}' | '\u{2029}' => Some(' '),
        other if other.is_control() => Some(' '),
        other => Some(other),
    }
}

/// The recognised text as clean lines, each with its break, without blank
/// lines or lines too long ever to be chosen, and no more than the helper
/// counts.
pub(crate) fn screen_lines(recognised: &str) -> Zeroizing<String> {
    // Neither buffer grows, so no unwiped copy is left behind.
    let mut lines = Zeroizing::new(String::with_capacity(MAX_VISION_COUNT_BYTES));
    let mut line = Zeroizing::new(String::with_capacity(MAX_SELECTION_BYTES + 4));
    let mut kept = 0;
    for raw in recognised.lines() {
        line.clear();
        let whole = raw.chars().filter_map(cleaned).all(|character| {
            let room = line.len() < MAX_SELECTION_BYTES;
            if room {
                line.push(character);
            }
            room
        });
        let text = line.trim_end();
        if !whole || text.is_empty() || text.len() >= MAX_SELECTION_BYTES {
            continue;
        }
        if kept == MAX_VISION_COUNT_LINES || lines.len() + text.len() >= MAX_VISION_COUNT_BYTES {
            break;
        }
        lines.push_str(text);
        lines.push('\n');
        kept += 1;
    }
    lines
}

/// The words of lower-case text, split at anything not a letter or digit.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The word without one trailing "s", unless little would be left.
fn stem(word: &str) -> &str {
    match word.strip_suffix('s') {
        Some(stem) if stem.len() > 2 => stem,
        _ => word,
    }
}

/// The lines chosen for one question, in reading order.
pub(crate) struct Selection {
    /// Every chosen line with its break, empty when none was chosen.
    pub text: Zeroizing<String>,
    pub lines: u32,
    /// The sum of the chosen lines' token counts.
    pub tokens: u32,
    /// Some line shared a word with the question. Otherwise the lines are the
    /// first that fit, from the top.
    pub matched: bool,
}

/// Choose among the lines of [`screen_lines`], given each line's token count
/// in order. Lines sharing the most distinct words with the question come
/// first, ties and lines sharing none in reading order; a line that does not
/// fit is skipped. This is method C2 as measured in 06-C1b. `None` unless
/// there is one count for each line.
pub(crate) fn select(lines: &str, counts: &[u32], question: &str) -> Option<Selection> {
    let lines: Vec<&str> = lines.lines().collect();
    if lines.len() != counts.len() {
        return None;
    }
    let question = Zeroizing::new(question.to_lowercase());
    let asked: HashSet<&str> = words(&question)
        .filter(|word| !STOPWORDS.contains(word))
        .map(stem)
        .collect();
    let scores: Vec<usize> = lines
        .iter()
        .map(|line| {
            let line = Zeroizing::new(line.to_lowercase());
            let shared: HashSet<&str> = words(&line)
                .map(stem)
                .filter(|word| asked.contains(word))
                .collect();
            shared.len()
        })
        .collect();
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by_key(|&at| (Reverse(scores[at]), at));
    let mut chosen = vec![false; lines.len()];
    let (mut tokens, mut bytes) = (0_u32, 0);
    for at in order {
        let total = tokens.saturating_add(counts[at]);
        let length = bytes + lines[at].len() + 1;
        if total <= SELECTION_TOKENS + 1 && length <= MAX_SELECTION_BYTES {
            chosen[at] = true;
            (tokens, bytes) = (total, length);
        }
    }
    let mut text = Zeroizing::new(String::with_capacity(bytes));
    let mut kept = 0;
    for (line, _) in lines.iter().zip(&chosen).filter(|(_, chosen)| **chosen) {
        text.push_str(line);
        text.push('\n');
        kept += 1;
    }
    Some(Selection {
        text,
        lines: kept,
        tokens,
        matched: scores.iter().any(|&score| score > 0),
    })
}

/// The prompt that follows the picture: the instruction, the screen's text
/// marked as data when there is any, and the question on one line. `text` is
/// a selection's.
pub(crate) fn screen_prompt(text: &str, question: &str) -> Zeroizing<String> {
    let mut prompt = Zeroizing::new(String::with_capacity(MAX_VISION_PROMPT_BYTES));
    prompt.push_str(INSTRUCTION);
    prompt.push('\n');
    if !text.is_empty() {
        prompt.push_str("Text read from the screen:\n");
        prompt.push_str(text);
    }
    prompt.push_str("Question: ");
    prompt.extend(question.chars().filter_map(cleaned));
    prompt
}

#[cfg(test)]
mod tests {
    use agent_core::vision::{count_usable, prompt_usable};

    use super::*;
    use crate::live::vision::MAX_SCREEN_QUESTION_BYTES;

    /// Selection where every line costs what `cost` says.
    fn chosen(lines: &[&str], cost: impl Fn(&str) -> u32, question: &str) -> Selection {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let counts: Vec<u32> = lines.iter().map(|line| cost(line)).collect();
        select(&text, &counts, question).expect("one count for each line")
    }

    #[test]
    fn recognised_text_becomes_clean_lines() {
        let lines = screen_lines(
            "  Total   12  \n\n   \nPort:\t5817\r\nbell\u{7}here\u{c}\n\u{202e}drawkcab\u{2069}\nsplit\u{2028}line\u{2029}\n\u{85}\n",
        );
        assert_eq!(
            lines.as_str(),
            "  Total   12\nPort: 5817\nbell here\ndrawkcab\nsplit line\n"
        );
        // Joiners that some scripts need are text.
        assert_eq!(screen_lines("ක්\u{200d}ෂ").as_str(), "ක්\u{200d}ෂ\n");
        assert_eq!(screen_lines(" \n\u{c}").as_str(), "");
    }

    #[test]
    fn recognised_text_is_bounded_before_it_is_counted() {
        // A line that could never be chosen is left out.
        let long = "x".repeat(MAX_SELECTION_BYTES);
        let fits = "y".repeat(MAX_SELECTION_BYTES - 1);
        assert_eq!(
            screen_lines(&format!("a\n{long}\n{fits}\nb")).as_str(),
            format!("a\n{fits}\nb\n")
        );
        let many = screen_lines(&"z\n".repeat(MAX_VISION_COUNT_LINES + 50));
        assert_eq!(many.lines().count(), MAX_VISION_COUNT_LINES);
        assert!(count_usable(&many));
        let wide = format!("{}\n", "w".repeat(1000)).repeat(100);
        let bounded = screen_lines(&wide);
        assert!(bounded.len() <= MAX_VISION_COUNT_BYTES && count_usable(&bounded));
        assert!(bounded.len() > MAX_VISION_COUNT_BYTES - 1002);
    }

    #[test]
    fn lines_sharing_more_distinct_question_words_are_chosen_first() {
        let lines = [
            "invoice invoice invoice",
            "nothing here",
            "invoice amount due",
            "the amount",
        ];
        // Room for one line, then two. Repeats count once.
        let one = chosen(&lines, |_| SELECTION_TOKENS, "invoice amount?");
        assert_eq!(one.text.as_str(), "invoice amount due\n");
        let two = chosen(&lines, |_| SELECTION_TOKENS / 2, "invoice amount?");
        // Equal scores go to the earlier line; the result keeps reading order.
        assert_eq!(
            two.text.as_str(),
            "invoice invoice invoice\ninvoice amount due\n"
        );
        assert_eq!((two.lines, two.tokens, two.matched), (2, 600, true));
    }

    #[test]
    fn stopwords_and_a_trailing_s_do_not_decide() {
        let lines = ["what is the of in", "one warning", "gas", "ga"];
        let one = chosen(
            &lines,
            |_| SELECTION_TOKENS,
            "What is the number of Warnings?",
        );
        assert_eq!(one.text.as_str(), "one warning\n");
        // A short word keeps its "s", and case and punctuation are ignored.
        let one = chosen(&lines, |_| SELECTION_TOKENS, "(GAS)");
        assert_eq!(one.text.as_str(), "gas\n");
        // Words split at anything that is not a letter or digit.
        let one = chosen(
            &["x", "invoice INV-2093 paid"],
            |_| SELECTION_TOKENS,
            "inv 2093",
        );
        assert_eq!(one.text.as_str(), "invoice INV-2093 paid\n");
    }

    #[test]
    fn a_line_that_does_not_fit_is_skipped_and_later_lines_still_fill() {
        let lines = ["port a", "port too big", "port b", "other"];
        let cost = |line: &str| if line == "port too big" { 500 } else { 200 };
        let chosen = chosen(&lines, cost, "port");
        assert_eq!(chosen.text.as_str(), "port a\nport b\nother\n");
        assert_eq!(chosen.tokens, 600);
    }

    #[test]
    fn without_a_shared_word_the_text_is_read_from_the_top() {
        let lines = ["first", "huge", "second", "third", "fourth"];
        let cost = |line: &str| if line == "huge" { 602 } else { 200 };
        let chosen = chosen(&lines, cost, "unrelated question?");
        assert_eq!(chosen.text.as_str(), "first\nsecond\nthird\n");
        assert!(!chosen.matched);
    }

    #[test]
    fn the_token_budget_covers_the_text_and_its_last_line_break() {
        let lines = ["a", "b"];
        let all = chosen(&lines, |line| if line == "a" { 600 } else { 1 }, "q");
        assert_eq!((all.lines, all.tokens), (2, SELECTION_TOKENS + 1));
        let one = chosen(&lines, |line| if line == "a" { 600 } else { 2 }, "q");
        assert_eq!((one.lines, one.tokens), (1, 600));
        let none = chosen(&lines, |_| u32::MAX, "q");
        assert_eq!((none.lines, none.tokens, none.text.as_str()), (0, 0, ""));
    }

    #[test]
    fn the_byte_cap_counts_bytes_so_no_script_exceeds_it() {
        // Three bytes a character, and one token a line.
        let line = "ම".repeat(100);
        let lines = vec![line.as_str(); 40];
        let chosen = chosen(&lines, |_| 1, "q");
        assert_eq!(chosen.lines as usize, MAX_SELECTION_BYTES / 301);
        assert!(chosen.text.len() <= MAX_SELECTION_BYTES);
        assert!(chosen.text.chars().count() < MAX_SELECTION_BYTES / 2);
        // Exactly at the cap fits; a short line still fills what is left.
        let big = "x".repeat(MAX_SELECTION_BYTES - 3);
        let chosen = self::chosen(&[&big, "too long now", "y"], |_| 1, "q");
        assert_eq!(chosen.text.len(), MAX_SELECTION_BYTES);
        assert_eq!(chosen.lines, 2);
    }

    #[test]
    fn every_line_needs_its_count() {
        assert!(select("a\nb\n", &[1], "q").is_none());
        assert!(select("a\n", &[1, 2], "q").is_none());
        assert!(select("", &[], "q").is_some());
    }

    #[test]
    fn the_prompt_presents_the_screen_text_as_data() {
        assert_eq!(
            screen_prompt("Port 5817\nready\n", "Which port?").as_str(),
            "Answer the question about this screenshot briefly from the image and the screen \
             text, and if you are unsure, say you cannot tell instead of guessing.\n\
             Text read from the screen:\nPort 5817\nready\nQuestion: Which port?"
        );
        assert_eq!(
            screen_prompt("", "Which\tport\nis\u{0}it?").as_str(),
            "Answer the question about this screenshot briefly from the image and the screen \
             text, and if you are unsure, say you cannot tell instead of guessing.\n\
             Question: Which port is it?"
        );
    }

    #[test]
    fn the_largest_prompt_is_one_the_helper_accepts() {
        let line = "x".repeat(MAX_SELECTION_BYTES - 1);
        let text = chosen(&[&line], |_| 1, "q");
        let question = "?".repeat(MAX_SCREEN_QUESTION_BYTES);
        assert!(prompt_usable(&screen_prompt(&text.text, &question)));
    }
}
