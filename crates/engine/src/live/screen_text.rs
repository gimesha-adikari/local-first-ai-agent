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
use serde::Serialize;
use zeroize::Zeroizing;

/// The budget: vision-model tokens of screen text, counted line by line with
/// each line's break. The break that ends the text is allowed on top, as
/// measured in 06-C1b. In 06-C2a2 this was the largest of 800, 1000 and 1200
/// that kept a question about a dense screen within a 10 s median and 12 s at
/// worst.
pub(crate) const SELECTION_TOKENS: u32 = 1200;
/// Most bytes of screen text, whatever its script: 4 KiB for every 600
/// tokens. A question may leave less room in the prompt; see [`byte_cap`].
pub(crate) const MAX_SELECTION_BYTES: usize = SELECTION_TOKENS as usize * 4096 / 600;
/// A line sharing this many distinct words with the question is a good match.
const GOOD_MATCH: usize = 2;
/// Lines taken together when the budget is spread over a screen, so that a
/// label keeps its neighbours.
const BLOCK_LINES: usize = 4;
/// Introduces the screen's text in the prompt.
const HEADING: &str = "Text read from the screen:\n";
const ASKED: &str = "Question: ";
/// The app's own note that the picture was taken while the screen was moving.
/// It stands with the instruction, ahead of everything read from the screen.
const CHANGING: &str = "The screen was still changing when this picture was taken, so it may \
                        show a moment between two views.";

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
    /// Some line shared a word with the question.
    pub matched: bool,
    /// Every line was chosen.
    pub whole: bool,
    pub mode: SelectionMode,
}

/// How the lines sent with a question were chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionMode {
    /// Every line read was sent.
    Whole,
    /// Lines sharing words with the question, then the screen from the top.
    QuestionThenTop,
    /// Lines sharing words with the question, then lines spread over the
    /// whole screen.
    QuestionThenSpread,
}

/// Most bytes of screen text for this question: [`MAX_SELECTION_BYTES`], or
/// what the instruction, any note and the question leave of the largest
/// prompt.
pub(crate) fn byte_cap(question: &str, changing: bool) -> usize {
    let note = if changing { CHANGING.len() + 1 } else { 0 };
    let around = INSTRUCTION.len() + 1 + note + HEADING.len() + ASKED.len() + question.len();
    MAX_SELECTION_BYTES.min(MAX_VISION_PROMPT_BYTES.saturating_sub(around))
}

/// The lines taken so far, and what they cost.
struct Budget<'a> {
    lines: &'a [&'a str],
    counts: &'a [u32],
    chosen: Vec<bool>,
    tokens: u32,
    bytes: usize,
    most_tokens: u32,
    most_bytes: usize,
}

impl Budget<'_> {
    /// Take line `at` if it stays within these limits.
    fn take_within(&mut self, at: usize, tokens: u32, bytes: usize) -> bool {
        if self.chosen[at] {
            return false;
        }
        let total = self.tokens.saturating_add(self.counts[at]);
        let length = self.bytes + self.lines[at].len() + 1;
        let fits = total <= tokens && length <= bytes;
        if fits {
            self.chosen[at] = true;
            (self.tokens, self.bytes) = (total, length);
        }
        fits
    }

    /// Take line `at` if it fits the budget.
    fn take(&mut self, at: usize) {
        self.take_within(at, self.most_tokens, self.most_bytes);
    }

    /// Spend what is left over the whole screen rather than its top: half of
    /// it on the lines from the top, and the rest on blocks of lines further
    /// down, in an order that keeps halving the gaps between the blocks taken.
    fn spread(&mut self) {
        let tokens = self.tokens + (self.most_tokens - self.tokens) / 2;
        let bytes = self.bytes + (self.most_bytes - self.bytes) / 2;
        for at in 0..self.lines.len() {
            if !self.chosen[at] && !self.take_within(at, tokens, bytes) {
                break;
            }
        }
        let rest: Vec<usize> = (0..self.lines.len())
            .filter(|&at| !self.chosen[at])
            .collect();
        let mut blocks: Vec<usize> = (0..rest.len().div_ceil(BLOCK_LINES)).collect();
        // Ordered by the bits of its number read backwards: the first block,
        // then the one half way up the numbers, then the quarters.
        blocks.sort_by_key(|block| block.reverse_bits());
        for block in blocks {
            for &at in rest.iter().skip(block * BLOCK_LINES).take(BLOCK_LINES) {
                self.take(at);
            }
        }
    }
}

/// Choose among the lines of [`screen_lines`], given each line's token count
/// in order. A text that fits the budget is chosen whole. Otherwise the lines
/// sharing distinct words with the question come first, those sharing more
/// before those sharing fewer, ties in reading order. When one of them shares
/// at least two, the rest of the budget is filled from the top, as measured in
/// 06-C1b; when none does, it is spread over the whole screen. A line that
/// does not fit is skipped. `None` unless there is one count for each line.
pub(crate) fn select(
    lines: &str,
    counts: &[u32],
    question: &str,
    changing: bool,
) -> Option<Selection> {
    let lines: Vec<&str> = lines.lines().collect();
    if lines.len() != counts.len() {
        return None;
    }
    let asked = Zeroizing::new(question.to_lowercase());
    let asked: HashSet<&str> = words(&asked)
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
    let mut budget = Budget {
        lines: &lines,
        counts,
        chosen: vec![false; lines.len()],
        tokens: 0,
        bytes: 0,
        most_tokens: SELECTION_TOKENS + 1,
        most_bytes: byte_cap(question, changing),
    };
    let mut mode = SelectionMode::Whole;
    let all_tokens = counts.iter().fold(0_u32, |sum, &n| sum.saturating_add(n));
    let all_bytes: usize = lines.iter().map(|line| line.len() + 1).sum();
    if all_tokens <= budget.most_tokens && all_bytes <= budget.most_bytes {
        (0..lines.len()).for_each(|at| budget.take(at));
    } else {
        let mut matching: Vec<usize> = (0..lines.len()).filter(|&at| scores[at] > 0).collect();
        matching.sort_by_key(|&at| (Reverse(scores[at]), at));
        matching.into_iter().for_each(|at| budget.take(at));
        if scores.iter().all(|&score| score < GOOD_MATCH) {
            mode = SelectionMode::QuestionThenSpread;
            budget.spread();
        } else {
            mode = SelectionMode::QuestionThenTop;
            (0..lines.len()).for_each(|at| budget.take(at));
        }
    }
    let mut text = Zeroizing::new(String::with_capacity(budget.bytes));
    let mut kept = 0;
    for (line, _) in lines
        .iter()
        .zip(&budget.chosen)
        .filter(|(_, chosen)| **chosen)
    {
        text.push_str(line);
        text.push('\n');
        kept += 1;
    }
    Some(Selection {
        text,
        lines: kept,
        tokens: budget.tokens,
        matched: scores.iter().any(|&score| score > 0),
        whole: kept as usize == lines.len(),
        mode,
    })
}

/// The prompt that follows the picture: the instruction, the app's note when
/// the screen was changing, the screen's text marked as data when there is
/// any, and the question on one line. `text` is a selection's.
pub(crate) fn screen_prompt(text: &str, question: &str, changing: bool) -> Zeroizing<String> {
    let mut prompt = Zeroizing::new(String::with_capacity(MAX_VISION_PROMPT_BYTES));
    prompt.push_str(INSTRUCTION);
    prompt.push('\n');
    if changing {
        prompt.push_str(CHANGING);
        prompt.push('\n');
    }
    if !text.is_empty() {
        prompt.push_str(HEADING);
        prompt.push_str(text);
    }
    prompt.push_str(ASKED);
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
        select(&text, &counts, question, false).expect("one count for each line")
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

    /// Half and a tenth of the budget, so that these tests hold for any.
    const HALF: u32 = SELECTION_TOKENS / 2;
    const TENTH: u32 = SELECTION_TOKENS / 10;

    /// Numbered lines of one cost, `special` ones replaced, and the numbers
    /// of those chosen for the question.
    fn numbered(count: usize, special: &[(usize, &str)], question: &str) -> Vec<usize> {
        let lines: Vec<String> = (0..count)
            .map(|at| {
                special
                    .iter()
                    .find(|(line, _)| *line == at)
                    .map_or_else(|| format!("row{at}"), |(_, text)| format!("row{at} {text}"))
            })
            .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let selection = chosen(&lines, |_| TENTH, question);
        assert!(!selection.whole);
        selection
            .text
            .lines()
            .map(|line| {
                let number = line.split_whitespace().next().unwrap();
                number.strip_prefix("row").unwrap().parse().unwrap()
            })
            .collect()
    }

    #[test]
    fn text_that_fits_the_budget_is_sent_whole_whatever_is_asked() {
        let lines = ["port a", "other", "port invoice", "last"];
        for question in ["unrelated?", "port invoice?"] {
            let all = chosen(&lines, |_| 1, question);
            assert!(all.whole, "{question}");
            assert_eq!(all.text.as_str(), "port a\nother\nport invoice\nlast\n");
            assert_eq!((all.lines, all.tokens), (4, 4));
            assert_eq!(all.matched, question.starts_with("port"));
        }
        // The budget covers the text and its last line break, and no more.
        let cost = |last: u32| move |line: &str| if line == "a" { SELECTION_TOKENS } else { last };
        let all = chosen(&["a", "b"], cost(1), "q");
        assert_eq!(
            (all.whole, all.lines, all.tokens),
            (true, 2, SELECTION_TOKENS + 1)
        );
        let one = chosen(&["a", "b"], cost(2), "q");
        assert_eq!(
            (one.whole, one.lines, one.tokens),
            (false, 1, SELECTION_TOKENS)
        );
        let none = chosen(&["a", "b"], |_| u32::MAX, "q");
        assert_eq!((none.lines, none.tokens, none.text.as_str()), (0, 0, ""));
        assert!(!none.whole);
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
        let two = chosen(&lines, |_| HALF, "invoice amount?");
        // Equal scores go to the earlier line; the result keeps reading order.
        assert_eq!(
            two.text.as_str(),
            "invoice invoice invoice\ninvoice amount due\n"
        );
        assert_eq!((two.lines, two.tokens, two.matched), (2, 2 * HALF, true));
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
        let lines = ["port open a", "port open too big", "port open b", "other"];
        let cost = |line: &str| match line {
            "port open too big" => 7 * TENTH,
            "other" => TENTH,
            _ => 4 * TENTH,
        };
        let chosen = chosen(&lines, cost, "port open");
        assert_eq!(chosen.text.as_str(), "port open a\nport open b\nother\n");
        assert_eq!(chosen.tokens, 9 * TENTH);
    }

    #[test]
    fn with_two_shared_words_on_a_line_the_rest_is_read_from_the_top() {
        let found = numbered(40, &[(30, "port open")], "Which port is open?");
        assert_eq!(found, [0, 1, 2, 3, 4, 5, 6, 7, 8, 30]);
    }

    #[test]
    fn without_a_good_match_the_budget_covers_the_whole_screen() {
        // Half from the top; then blocks of four from what is left: the first,
        // then the one furthest from those taken.
        let found = numbered(40, &[], "unrelated question?");
        assert_eq!(found, [0, 1, 2, 3, 4, 5, 6, 7, 8, 37]);
        // A longer screen shows the order of the blocks: after the first of the
        // 19 blocks from line 5 comes the seventeenth, far down.
        let found = numbered(81, &[], "unrelated question?");
        assert_eq!(found[..5], [0, 1, 2, 3, 4]);
        assert_eq!(found[5..9], [5, 6, 7, 8]);
        assert_eq!(found[9..], [69]);
        // One shared word is not a good match: its line is sent first, and the
        // rest is spread in the same way.
        let found = numbered(40, &[(30, "port"), (31, "open")], "Which port is open?");
        assert_eq!(found, [0, 1, 2, 3, 4, 5, 6, 7, 30, 31]);
        let found = numbered(40, &[(20, "port")], "Which port is open?");
        assert_eq!(found, [0, 1, 2, 3, 4, 5, 6, 7, 20, 37]);
    }

    #[test]
    fn the_byte_cap_counts_bytes_so_no_script_exceeds_it() {
        // Three bytes a character, and one token a line.
        let line = "ම".repeat(100);
        let lines = vec![line.as_str(); 80];
        for question in ["q".to_owned(), "?".repeat(MAX_SCREEN_QUESTION_BYTES)] {
            let chosen = chosen(&lines, |_| 1, &question);
            let cap = byte_cap(&question, false);
            assert!(cap <= MAX_SELECTION_BYTES);
            assert_eq!(chosen.lines as usize, cap / 301);
            assert!(chosen.text.len() <= cap);
            assert!(chosen.text.chars().count() < cap / 2);
            // Bytes alone stop it, so it is not the whole text.
            assert!(!chosen.whole);
            assert!(prompt_usable(&screen_prompt(
                &chosen.text,
                &question,
                false
            )));
        }
        // Exactly at the cap fits; a short line still fills what is left.
        let big = "x".repeat(byte_cap("q", false) - 3);
        let chosen = self::chosen(&[&big, "too long now", "y"], |_| 1, "q");
        assert_eq!(chosen.text.len(), byte_cap("q", false));
        assert_eq!((chosen.lines, chosen.whole), (2, false));
    }

    #[test]
    fn a_text_at_the_byte_cap_is_still_whole() {
        let fits = "x".repeat(byte_cap("q", false) - 1);
        let all = chosen(&[&fits], |_| 1, "q");
        assert!(all.whole);
        assert_eq!(all.text.len(), byte_cap("q", false));
    }

    #[test]
    fn every_line_needs_its_count() {
        assert!(select("a\nb\n", &[1], "q", false).is_none());
        assert!(select("a\n", &[1, 2], "q", false).is_none());
        assert!(select("", &[], "q", false).is_some());
    }

    #[test]
    fn the_prompt_presents_the_screen_text_as_data() {
        assert_eq!(
            screen_prompt("Port 5817\nready\n", "Which port?", false).as_str(),
            "Answer the question about this screenshot briefly from the image and the screen \
             text, and if you are unsure, say you cannot tell instead of guessing.\n\
             Text read from the screen:\nPort 5817\nready\nQuestion: Which port?"
        );
        assert_eq!(
            screen_prompt("", "Which\tport\nis\u{0}it?", false).as_str(),
            "Answer the question about this screenshot briefly from the image and the screen \
             text, and if you are unsure, say you cannot tell instead of guessing.\n\
             Question: Which port is it?"
        );
    }

    #[test]
    fn the_largest_prompt_is_one_the_helper_accepts() {
        // The longest question leaves the least room for the screen's text.
        let question = "?".repeat(MAX_SCREEN_QUESTION_BYTES);
        let line = "x".repeat(byte_cap(&question, false) - 1);
        let text = chosen(&[&line], |_| 1, &question);
        assert_eq!(text.lines, 1);
        assert!(prompt_usable(&screen_prompt(&text.text, &question, false)));
    }

    #[test]
    fn a_changing_screen_is_noted_by_the_app_ahead_of_what_was_read() {
        // Text on screen cannot move or fake the note: it comes before the
        // heading, and a settled prompt never carries it.
        let on_screen = "Port 5817\n";
        let settled = screen_prompt(on_screen, "Which port?", false);
        let moving = screen_prompt(on_screen, "Which port?", true);
        assert!(!settled.contains(CHANGING));
        assert_eq!(
            moving.as_str(),
            settled.replacen(HEADING, &format!("{CHANGING}\n{HEADING}"), 1)
        );
        let (before, read) = moving.split_once(HEADING).unwrap();
        assert!(before.ends_with(&format!("{CHANGING}\n")));
        assert_eq!(read, "Port 5817\nQuestion: Which port?");
        // Without readable text it still precedes the question.
        assert_eq!(
            screen_prompt("", "Which port?", true).as_str(),
            format!("{INSTRUCTION}\n{CHANGING}\nQuestion: Which port?")
        );
        // The note is paid for out of the screen text's bytes.
        let question = "?".repeat(MAX_SCREEN_QUESTION_BYTES);
        assert!(byte_cap(&question, true) < byte_cap(&question, false));
        let line = "x".repeat(byte_cap(&question, true) - 1);
        let text = select(&format!("{line}\n"), &[1], &question, true).unwrap();
        assert_eq!(text.lines, 1);
        assert!(prompt_usable(&screen_prompt(&text.text, &question, true)));
    }

    #[test]
    fn a_selection_says_how_its_lines_were_chosen() {
        let mode =
            |lines: &[&str], cost: u32, question: &str| chosen(lines, |_| cost, question).mode;
        assert_eq!(mode(&["a", "b"], 1, "q"), SelectionMode::Whole);
        let lines = ["port open", "b", "c"];
        let much = SELECTION_TOKENS / 2;
        assert_eq!(
            mode(&lines, much, "Which port is open?"),
            SelectionMode::QuestionThenTop
        );
        assert_eq!(
            mode(&lines, much, "Which colour?"),
            SelectionMode::QuestionThenSpread
        );
    }
}
