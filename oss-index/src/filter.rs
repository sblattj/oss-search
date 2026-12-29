//! Which files can match a pattern at all: the three-byte groups every match
//! must have, read from the regex crate's own parse of the pattern. It may let
//! a file through that does not match, but never drops one that does.

use regex_syntax::hir::{Class, Hir, HirKind};

/// How many texts one part of a pattern may stand for before it is split up.
const MAX_TEXTS: usize = 32;
/// Classes with more members say nothing: `[0-9]`, `\w`, `.`. Four has room
/// for every case of one letter.
const MAX_CLASS: usize = 4;
/// A fixed repeat longer than this adds no group that is not there already.
const MAX_COPIES: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Need {
    /// Every file can match.
    Nothing,
    Gram(u32),
    All(Vec<Need>),
    /// No entry at all: no file can match.
    OneOf(Vec<Need>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    pub need: Need,
    /// The pattern has three bytes of text in a row somewhere, if only in one
    /// arm or in a part that may be left out. Without it a search that needs
    /// nothing is refused; with it, every file is read.
    pub has_text: bool,
}

/// `pattern` must be one that `regex::Regex` takes.
pub(crate) fn plan(pattern: &str) -> Result<Plan, String> {
    let hir = regex_syntax::parse(pattern).map_err(|e| e.to_string())?;
    let mut run = Run::default();
    run.walk(&hir);
    run.stop();
    Ok(Plan { need: row(&hir).need(), has_text: run.best >= 3 })
}

pub(crate) fn grams(bytes: &[u8]) -> Vec<u32> {
    let mut out: Vec<u32> =
        bytes.windows(3).map(|w| (w[0] as u32) << 16 | (w[1] as u32) << 8 | w[2] as u32).collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn need_of(texts: &[Vec<u8>]) -> Need {
    one_of(texts.iter().map(|t| all(grams(t).into_iter().map(Need::Gram).collect())).collect())
}

fn all(mut needs: Vec<Need>) -> Need {
    needs.retain(|n| *n != Need::Nothing);
    needs.sort_unstable();
    needs.dedup();
    match needs.len() {
        0 => Need::Nothing,
        1 => needs.remove(0),
        _ => Need::All(needs),
    }
}

fn one_of(mut needs: Vec<Need>) -> Need {
    if needs.contains(&Need::Nothing) {
        return Need::Nothing;
    }
    needs.sort_unstable();
    needs.dedup();
    if needs.len() == 1 { needs.remove(0) } else { Need::OneOf(needs) }
}

/// The members of a small class.
fn members(class: &Class) -> Option<Vec<Vec<u8>>> {
    let count: usize = match class {
        Class::Unicode(c) => c.iter().map(|r| r.len()).sum(),
        Class::Bytes(c) => c.iter().map(|r| r.len()).sum(),
    };
    (count <= MAX_CLASS).then(|| match class {
        Class::Unicode(c) => c.iter().flat_map(|r| r.start()..=r.end()).map(|c| c.to_string().into_bytes()).collect(),
        Class::Bytes(c) => c.iter().flat_map(|r| r.start()..=r.end()).map(|b| vec![b]).collect(),
    })
}

/// Bytes that are not UTF-8 are read as U+FFFD: the index has other groups there.
fn can_be_unreadable(texts: &[Vec<u8>]) -> bool {
    texts.iter().any(|t| t.windows(3).any(|w| w == "\u{FFFD}".as_bytes()))
}

fn row(hir: &Hir) -> Row {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Row::default(),
        HirKind::Literal(l) => Row::known(vec![l.0.to_vec()]),
        HirKind::Class(c) => members(c).map_or_else(|| Row::anything(Need::Nothing), Row::known),
        HirKind::Capture(c) => row(&c.sub),
        HirKind::Repetition(r) => {
            if r.max == Some(0) {
                return Row::default();
            }
            let mut sub = row(&r.sub);
            if r.min == 0 {
                if r.max == Some(1) && sub.is_whole() && sub.texts.len() < MAX_TEXTS {
                    sub.texts.push(Vec::new());
                    return sub;
                }
                return Row::anything(Need::Nothing);
            }
            if r.max == Some(1) {
                return sub;
            }
            let mut copies = Row::default();
            for _ in 0..if sub.is_whole() { r.min.min(MAX_COPIES) } else { 1 } {
                copies.join(sub.clone());
            }
            if r.max != Some(r.min) || r.min > MAX_COPIES || !sub.is_whole() {
                // It starts and ends with these copies.
                let ends = copies.texts.clone();
                copies.gap();
                copies.texts = ends;
            }
            copies
        }
        HirKind::Concat(parts) => {
            let mut all = Row::default();
            parts.iter().for_each(|p| all.join(row(p)));
            all
        }
        HirKind::Alternation(arms) => {
            let arms: Vec<Row> = arms.iter().map(row).collect();
            if arms.iter().all(Row::is_whole) && arms.iter().map(|a| a.texts.len()).sum::<usize>() <= MAX_TEXTS {
                return Row::of(unique(arms.into_iter().flat_map(|a| a.texts).collect()));
            }
            Row::anything(one_of(arms.into_iter().map(Row::need).collect()))
        }
    }
}

fn unique(mut texts: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    texts.sort_unstable();
    texts.dedup();
    texts
}

/// Parts of a pattern that follow each other.
#[derive(Clone)]
struct Row {
    /// All the texts it can match, or with `start` those it can end with.
    texts: Vec<Vec<u8>>,
    /// The texts it can start with, once they are not the whole of it.
    start: Option<Vec<Vec<u8>>>,
    needs: Vec<Need>,
}

impl Default for Row {
    fn default() -> Self {
        Row::of(vec![Vec::new()])
    }
}

impl Row {
    fn of(texts: Vec<Vec<u8>>) -> Self {
        Row { texts, start: None, needs: Vec::new() }
    }

    fn known(texts: Vec<Vec<u8>>) -> Self {
        if can_be_unreadable(&texts) { Row::anything(Need::Nothing) } else { Row::of(texts) }
    }

    fn anything(need: Need) -> Self {
        let mut row = Row::default();
        row.gap();
        row.needs.push(need);
        row
    }

    fn is_whole(&self) -> bool {
        self.start.is_none()
    }

    /// From here on `texts` is not the whole of it.
    fn settle(&mut self) {
        self.needs.push(need_of(&self.texts));
        if self.start.is_none() {
            self.start = Some(self.texts.clone());
        }
    }

    /// Anything can come between what is before and what is next.
    fn gap(&mut self) {
        self.settle();
        self.texts = vec![Vec::new()];
    }

    fn join(&mut self, next: Row) {
        let Some(start) = next.start else {
            return self.then(next.texts);
        };
        self.then(start);
        self.gap();
        self.needs.extend(next.needs);
        self.texts = next.texts;
    }

    fn then(&mut self, next: Vec<Vec<u8>>) {
        if self.texts.len() * next.len() > MAX_TEXTS {
            // Two bytes are enough for every group that reaches into `next`.
            self.settle();
            let ends = self.texts.iter().map(|t| t[t.len().saturating_sub(2)..].to_vec());
            self.texts = unique(ends.collect());
            if self.texts.len() * next.len() > MAX_TEXTS {
                self.texts = next;
                return;
            }
        }
        let joined = self.texts.iter().flat_map(|a| next.iter().map(move |b| [&a[..], &b[..]].concat()));
        self.texts = unique(joined.collect());
    }

    fn need(mut self) -> Need {
        self.needs.push(need_of(&self.texts));
        all(self.needs)
    }
}

/// The longest text in a row, with every part that may be left out counted in.
#[derive(Default)]
struct Run {
    now: usize,
    best: usize,
    stops: usize,
}

impl Run {
    fn stop(&mut self) {
        self.best = self.best.max(self.now);
        self.now = 0;
        self.stops += 1;
    }

    fn walk(&mut self, hir: &Hir) {
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => {}
            HirKind::Literal(l) => self.now = self.now.saturating_add(l.0.len()),
            HirKind::Class(c) => match members(c) {
                Some(m) => self.now = self.now.saturating_add(m.iter().map(Vec::len).min().unwrap_or(0)),
                None => self.stop(),
            },
            HirKind::Capture(c) => self.walk(&c.sub),
            HirKind::Concat(parts) => parts.iter().for_each(|p| self.walk(p)),
            HirKind::Alternation(arms) => {
                let before = self.now;
                let mut after = 0;
                for arm in arms {
                    self.now = before;
                    self.walk(arm);
                    after = after.max(self.now);
                }
                self.now = after;
            }
            HirKind::Repetition(r) => {
                let (before, stops) = (self.now, self.stops);
                self.walk(&r.sub);
                if r.max == Some(r.min) && self.stops == stops {
                    let one = self.now.saturating_sub(before);
                    self.now = before.saturating_add(one.saturating_mul(r.min as usize));
                } else if r.max != Some(1) {
                    self.stop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gram(s: &str) -> Need {
        Need::Gram(grams(s.as_bytes())[0])
    }

    fn need(pattern: &str) -> Need {
        plan(pattern).unwrap().need
    }

    #[test]
    fn every_group_of_a_text_is_needed() {
        assert_eq!(need("abcde"), all(vec![gram("abc"), gram("bcd"), gram("cde")]));
        assert_eq!(need("abc.*def"), all(vec![gram("abc"), gram("def")]));
    }

    #[test]
    fn optional_parts_and_arms_are_not_required() {
        assert_eq!(need("abcd?"), one_of(vec![gram("abc"), all(vec![gram("abc"), gram("bcd")])]));
        assert_eq!(need("fo+"), Need::Nothing);
        assert_eq!(need("foo+"), gram("foo"));
        assert_eq!(need("(foo)+.b"), gram("foo"));
        assert_eq!(need("x{2,}x"), gram("xxx"));
        assert_eq!(need("a(b.c)+d.e"), Need::Nothing);
        assert_eq!(need("ab(c.a)+bc"), gram("abc"));
        assert_eq!(need("abcd*"), gram("abc"));
        assert_eq!(need("(xyz)?abc"), one_of(vec![
            gram("abc"),
            all(["xyz", "yza", "zab", "abc"].map(gram).to_vec()),
        ]));
        assert_eq!(need("abc|def"), one_of(vec![gram("abc"), gram("def")]));
        assert_eq!(need("abc.x|def.y"), one_of(vec![gram("abc"), gram("def")]));
        assert_eq!(need("(ab|xy)c"), one_of(vec![gram("abc"), gram("xyc")]));
        assert_eq!(need("a{3,}.b"), gram("aaa"));
        assert_eq!(need("ab{2}"), gram("abb"));
        assert_eq!(need("ab?c.{9}"), Need::Nothing);
    }

    #[test]
    fn a_letter_in_any_case_has_all_its_forms() {
        // `(?i)k` also matches the Kelvin sign, `(?i)s` the long s.
        let Need::OneOf(forms) = need("(?i)abk") else { panic!() };
        assert_eq!(forms.len(), 12);
        assert!(forms.contains(&all(grams("ab\u{212A}".as_bytes()).into_iter().map(Need::Gram).collect())));
        assert_ne!(need("(?i)a_long_name_with_many_letters"), Need::Nothing);
    }

    #[test]
    fn only_a_pattern_without_text_has_none() {
        for p in ["abc", "abc?", "a|bcd", "(foo)?", "(?i)abc", "x{3}", "a.*bcd"] {
            assert!(plan(p).unwrap().has_text, "{p}");
        }
        for p in ["[a-z]+", ".*", "ab", "a.*b", r"\d\d\d", "(x+x+)+y$", "(?i)is", "[0-9]{4}-[0-9]{2}"] {
            assert_eq!(plan(p).unwrap(), Plan { need: Need::Nothing, has_text: false }, "{p}");
        }
    }

    #[test]
    fn a_huge_repeat_is_planned_in_a_few_steps() {
        assert_ne!(need("(ab){60000}"), Need::Nothing);
        assert!(plan("((((x{900}){900}){900}){900}){900}").unwrap().has_text);
        let nested = format!("{}ab{}", "(".repeat(40), "+c)".repeat(40));
        assert_ne!(need(&nested), Need::Nothing);
    }
}
