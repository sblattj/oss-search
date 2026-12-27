//! "X to Y" searches. The sources match words, not their order, so a search
//! for "markdown to docx" is answered with tools for both ways. Here the text
//! of a project tells which way it goes.

use crate::shorter_search::{is_deliberate, language_word, says_little};

/// Which way a project goes, by its own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// The way that was asked for, or both.
    Asked,
    /// Only the other way.
    Other,
    /// The text does not say.
    Unknown,
}

/// What an "X to Y" search starts from and what it wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Direction {
    from: Vec<String>,
    to: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// "to", "into", "→": from the left to the right. `far`: what follows is
    /// the result, even some words away. `spoken`: the word "to", which may
    /// also tell a purpose ("generates types to check JSON").
    Right { far: bool, spoken: bool },
    /// "from": the other way round.
    Left,
    /// "⇄": both.
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Turn(Turn),
    /// The end of a sentence.
    End,
}

/// How many words after a turn can still name its result.
const REACH: usize = 8;

/// Beginnings of the words that say something is turned into something else.
const TURNING: &[&str] = &[
    "chang", "compil", "conver", "creat", "export", "extract", "generat", "pars", "render",
    "transform", "translat", "turn",
];

/// Short and long names of the same format.
const SAME: &[(&str, &str)] = &[
    ("md", "markdown"),
    ("word", "docx"),
    ("yml", "yaml"),
    ("htm", "html"),
    ("txt", "text"),
    ("jpeg", "jpg"),
    ("js", "javascript"),
    ("ts", "typescript"),
];

/// Verbs whose object is the result: "generate X to ..." does not start from X.
const MAKING: &[&str] = &["creat", "generat"];

/// A longer "word" is data, not text.
const LONGEST_WORD: usize = 100;

fn is_turning(word: &str) -> bool {
    TURNING.iter().any(|start| word.starts_with(start))
}

/// One spelling for a word: lowercase, no plural, no short name.
fn plain(word: &str) -> String {
    let word = word.to_lowercase();
    let same = |word: &str| SAME.iter().find(|(short, _)| *short == word).map(|(_, long)| long.to_string());
    let one = word.strip_suffix('s').filter(|w| w.len() > 2 && !w.ends_with('s'));
    same(&word).unwrap_or_else(|| one.map_or(word.clone(), str::to_string))
}

/// "MarkdownToWord", "PDFtoDOCX" and "md2docx" as the words in them.
fn parts(word: &str) -> Option<(&str, &str)> {
    if word.len() > LONGEST_WORD {
        return None;
    }
    let letters = |s: &str| s.len() > 1 && s.chars().all(char::is_alphabetic);
    let ends_upper = |s: &str| s.ends_with(|c: char| c.is_uppercase());
    let starts_upper = |s: &str| s.starts_with(|c: char| c.is_uppercase());
    let at = |sign: &str| {
        word.match_indices(sign)
            .map(|(at, _)| (&word[..at], &word[at + sign.len()..]))
            .find(|(a, b)| {
                letters(a)
                    && letters(b)
                    && match sign {
                        "To" => !ends_upper(a) && starts_upper(b),
                        "to" => ends_upper(a) && starts_upper(b),
                        _ => true,
                    }
            })
    };
    at("2").or_else(|| at("To")).or_else(|| at("to"))
}

/// Signs that stand for a turn, as words of their own.
fn arrows(text: &str) -> String {
    let text = ["<->", "<=>", "⇄", "⇆", "↔", "⇔"].iter().fold(text.to_string(), |t, s| t.replace(s, " \u{21c4} "));
    ["->", "=>", "→", "⇒", "➜"].iter().fold(text, |t, s| t.replace(s, " \u{2192} "))
}

fn tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let text = arrows(text);
    for piece in text.split_whitespace() {
        match piece {
            "\u{21c4}" => out.push(Token::Turn(Turn::Both)),
            "\u{2192}" => out.push(Token::Turn(Turn::Right { far: true, spoken: false })),
            _ => {
                let is_part = |c: char| c.is_alphanumeric() || "#+".contains(c);
                for word in piece.split(|c| !is_part(c)).filter(|w| !w.is_empty()) {
                    match (word.to_lowercase().as_str(), parts(word)) {
                        ("to", _) => out.push(Token::Turn(Turn::Right { far: false, spoken: true })),
                        ("into", _) => out.push(Token::Turn(Turn::Right { far: true, spoken: false })),
                        ("from", _) => out.push(Token::Turn(Turn::Left)),
                        (_, Some((a, b))) => out.extend([
                            Token::Word(plain(a)),
                            Token::Turn(Turn::Right { far: false, spoken: false }),
                            Token::Word(plain(b)),
                        ]),
                        (_, None) => out.push(Token::Word(plain(word))),
                    }
                }
                let end = piece.trim_end_matches([')', '"', '\'', '*']);
                if end.ends_with(['.', '!', '?', ';', ':']) || piece == "|" {
                    out.push(Token::End);
                }
            }
        }
    }
    out
}

/// Do the words stand side by side in `text`?
fn has(text: &[String], words: &[String]) -> bool {
    !words.is_empty() && text.windows(words.len()).any(|some| some == words)
}

impl Direction {
    /// The direction in a search as typed; `None` for any other search.
    pub(crate) fn of(query: &str) -> Option<Self> {
        if is_deliberate(&arrows(query)) || query.contains(';') || query.split_whitespace().count() < 3 {
            return None;
        }
        let says_nothing = |w: &&String| says_little(w) || is_turning(w);
        let tokens = tokens(query);
        let turn = tokens.iter().rposition(|t| matches!(t, Token::Turn(Turn::Right { .. })))?;
        // "how to convert docx": a verb after "to", not a result.
        if matches!((&tokens[turn], tokens.get(turn + 1)), (Token::Turn(Turn::Right { spoken: true, .. }), Some(Token::Word(w))) if is_turning(w))
        {
            return None;
        }
        let words = |side: &[Token]| -> Vec<String> {
            side.iter().filter_map(|t| if let Token::Word(w) = t { Some(w.clone()) } else { None }).collect()
        };
        let (left, right) = (words(&tokens[..turn]), words(&tokens[turn + 1..]));
        // "convert json schema to typescript types": the two words next to the
        // turn at most, without those that only say that something is turned.
        let mut from: Vec<String> =
            left.iter().rev().skip_while(says_nothing).take_while(|w| !says_nothing(w)).take(2).cloned().collect();
        from.reverse();
        let to: Vec<String> = right
            .iter()
            .skip_while(says_nothing)
            .enumerate()
            .take_while(|(at, w)| !says_nothing(w) && (*at == 0 || language_word(w).is_none()))
            .take(2)
            .map(|(_, w)| w.clone())
            .collect();
        (!from.is_empty() && !to.is_empty() && from != to).then_some(Self { from, to })
    }

    /// Which way the project with these texts goes. A text for the asked way
    /// outweighs any for the other: many tools do both.
    pub(crate) fn way<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> Way {
        let mut other = false;
        for text in texts {
            let tokens = tokens(text);
            for sentence in tokens.split(|t| *t == Token::End) {
                match self.way_of(sentence) {
                    Way::Asked => return Way::Asked,
                    Way::Other => other = true,
                    Way::Unknown => {}
                }
            }
        }
        if other { Way::Other } else { Way::Unknown }
    }

    fn way_of(&self, sentence: &[Token]) -> Way {
        // "docxtomarkdown" is one word.
        let joined = |a: &[String], b: &[String]| {
            sentence.iter().any(|t| matches!(t, Token::Word(w) if *w == format!("{}to{}", a.concat(), b.concat())))
        };
        if joined(&self.from, &self.to) {
            return Way::Asked;
        }
        let mut other = joined(&self.to, &self.from);
        let mut turning = false;
        let mut only_making = true;
        let mut start = 0;
        for (at, token) in sentence.iter().enumerate() {
            let Token::Turn(turn) = token else {
                if let Token::Word(w) = token {
                    turning |= is_turning(w);
                    only_making &= !is_turning(w) || MAKING.iter().any(|start| w.starts_with(start));
                }
                continue;
            };
            let words = |side: &[Token]| -> Vec<String> {
                side.iter()
                    .map_while(|t| if let Token::Word(w) = t { Some(w.clone()) } else { None })
                    .collect()
            };
            let (left, right) = (words(&sentence[start..at]), words(&sentence[at + 1..]));
            start = at + 1;
            // "files from A to B": the "to" tells it all.
            let next = sentence[at + 1..].iter().find(|t| matches!(t, Token::Turn(_)));
            if *turn == Turn::Left && matches!(next, Some(Token::Turn(Turn::Right { .. }))) {
                continue;
            }
            if turning && only_making && matches!(turn, Turn::Right { spoken: true, .. }) {
                continue;
            }
            let far = turning || matches!(turn, Turn::Right { far: true, .. });
            // Without a word like "convert" only the direct neighbours count:
            // "a tool to edit markdown" turns nothing into markdown.
            let left_has = |w: &[String]| if turning { has(&left, w) } else { left.ends_with(w) };
            let right_has = |w: &[String]| {
                if far { has(&right[..right.len().min(REACH)], w) } else { right.starts_with(w) }
            };
            let (first, last) = (&self.to[..1], &self.from[self.from.len() - 1..]);
            // "PDF to X" alone may be about anything ("backup postgres to S3").
            let from_it = |found: bool| found && turning;
            let (asked, reverse) = match turn {
                Turn::Both => (left_has(last) || right_has(last), false),
                Turn::Right { .. } => {
                    (left_has(last) || right_has(first), from_it(left_has(&self.to)) || right_has(&self.from))
                }
                Turn::Left => {
                    (right_has(last) || left_has(first), from_it(right_has(&self.to)) || left_has(&self.from))
                }
            };
            if asked {
                return Way::Asked;
            }
            other |= reverse;
        }
        if other { Way::Other } else { Way::Unknown }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn way(query: &str, texts: &[&str]) -> Way {
        Direction::of(query).expect(query).way(texts.iter().copied())
    }

    #[test]
    fn only_a_search_from_one_thing_to_another_has_a_direction() {
        for q in ["zorblat parser", "to zorblat", "how to convert docx", "zorblat to", "\"a to b\"", "a to b user:acme", ""] {
            assert!(Direction::of(q).is_none(), "{q:?}");
        }
        assert!(Direction::of("convert markdown to docx").is_some());
        assert!(Direction::of("md2docx").is_none(), "one word is a name");
    }

    #[test]
    fn a_text_that_says_the_other_way_is_told() {
        for text in [
            "Docx to markdown converter",
            "docx-to-markdown",
            "DocxToMarkdown",
            "docx2md",
            "docxtomarkdown",
            "Convert Word (.docx) documents to clean Markdown",
            "Convert PDF, DOCX and HTML files into Markdown",
            "Turns PDFs into structured, tidy Markdown",
            "PDF → Markdown",
            "Creates Markdown from Word files",
            "Convert Word files from docx to clean HTML and Markdown",
            "Parsing PDF, DOCX, HTML, and more, to one document model",
        ] {
            assert_eq!(way("markdown to docx converter", &[text]), Way::Other, "{text}");
        }
        assert_eq!(way("json schema to typescript", &["Generate JSON Schema from TypeScript types"]), Way::Other);
        assert_eq!(way("speech to text python", &["Text to speech for Python"]), Way::Other);
    }

    #[test]
    fn a_text_that_says_the_asked_way_or_both_is_not() {
        for text in [
            "Markdown to DOCX converter",
            "md2docx",
            "MarkdownToWord",
            "Convert Markdown to Word documents",
            "Transform Markdown and trees into high-fidelity DOCX documents",
            "Generates docx from markdown",
            "Convert notes from Markdown to Word",
            "Convert DOCX to Markdown and Markdown to DOCX",
            "Markdown ⇆ Word, HTML → Markdown",
            "Convert anything to PDF, HTML, Markdown, DOCX or XLSX",
        ] {
            assert_eq!(way("markdown to docx converter", &[text]), Way::Asked, "{text}");
        }
        // One text that says the asked way is enough.
        assert_eq!(way("markdown to docx", &["docx to markdown", "md2docx"]), Way::Asked);
        assert_eq!(way("json schema to typescript", &["Compile JSON Schema to TypeScript"]), Way::Asked);
    }

    #[test]
    fn a_text_without_a_direction_says_nothing() {
        for text in [
            "",
            "A Markdown editor",
            "A tool to edit Markdown files",
            "Read and write docx files. To get started with Markdown see the guide.",
            "Universal document converter",
            "Easy to use, fast to learn",
        ] {
            assert_eq!(way("markdown to docx converter", &[text]), Way::Unknown, "{text}");
        }
    }

    #[test]
    fn everyday_uses_of_to_put_nobody_below() {
        for (q, text) in [
            ("how to retry requests", "Retry requests with backoff"),
            ("guide to rust", "Connect to Rust services"),
            ("rust bindings to sqlite", "Rust bindings to SQLite"),
            ("script to backup postgres", "Backup Postgres to S3"),
            ("react hook to upload images", "Upload images to S3"),
            ("github action to deploy docs", "Deploy docs to GitHub Pages"),
            ("how to use docker", "Use Docker to run databases"),
            ("introduction to machine learning", "Applying machine learning to finance"),
        ] {
            if let Some(d) = Direction::of(q) {
                assert_ne!(d.way([text]), Way::Other, "{q} / {text}");
            }
        }
    }

    #[test]
    fn to_can_tell_a_purpose() {
        for (q, text) in [
            ("openapi to typescript", "Generate TypeScript clients to call OpenAPI services"),
            ("json schema to typescript", "Generates TypeScript types to validate JSON Schema documents"),
            ("csv to sqlite", "Creates a SQLite database to query CSV files"),
        ] {
            assert_ne!(way(q, &[text]), Way::Other, "{q} / {text}");
        }
    }

    #[test]
    fn arrows_are_a_direction_and_endless_words_are_skipped() {
        assert_eq!(way("markdown -> docx", &["docx -> markdown"]), Way::Other);
        assert_eq!(way("markdown to docx", &["to".repeat(50_000).as_str()]), Way::Unknown);
    }
}
