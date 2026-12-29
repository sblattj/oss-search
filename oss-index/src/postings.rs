//! For every three-byte group, the ids of the files that have it: each file
//! once, however often the group is in it.

use crate::filter::Need;
use crate::IndexError;
use std::collections::HashMap;
use std::io::{Read, Write};

pub(crate) fn push_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(v as u8 | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn corrupt() -> IndexError {
    IndexError::Other("corrupt postings".into())
}

fn next_uvarint(mut byte: impl FnMut() -> Result<u8, IndexError>) -> Result<u64, IndexError> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = byte()?;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(corrupt())
}

fn read_uvarint(buf: &[u8], pos: &mut usize) -> Result<u64, IndexError> {
    next_uvarint(|| {
        let b = *buf.get(*pos).ok_or_else(corrupt)?;
        *pos += 1;
        Ok(b)
    })
}

/// Ids that only go up, each as the step from the one before.
#[derive(Default)]
struct List {
    last: u32,
    steps: Vec<u8>,
}

impl List {
    fn push(&mut self, id: u32) {
        push_uvarint(&mut self.steps, (id - self.last) as u64);
        self.last = id;
    }
}

fn read_list(steps: &[u8], out: &mut Vec<u32>) -> Result<(), IndexError> {
    let (mut pos, mut id) = (0, 0u32);
    while pos < steps.len() {
        let step = u32::try_from(read_uvarint(steps, &mut pos)?).map_err(|_| corrupt())?;
        id = id.checked_add(step).ok_or_else(corrupt)?;
        out.push(id);
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Postings {
    /// The saved lists, as in their file. `starts[i]` is where the list of
    /// `groups[i]` begins: its length, then its steps.
    saved: Vec<u8>,
    groups: Vec<u32>,
    starts: Vec<usize>,
    /// What was added since. Ids are never used twice, so these come after the
    /// saved ones, and a removed file only has to be skipped.
    added: HashMap<u32, List>,
}

impl Postings {
    pub fn add(&mut self, id: u32, grams: &[u32]) {
        for gram in grams {
            self.added.entry(*gram).or_default().push(id);
        }
    }

    fn saved_list(&self, gram: u32) -> Result<&[u8], IndexError> {
        let Ok(i) = self.groups.binary_search(&gram) else {
            return Ok(&[]);
        };
        let mut pos = self.starts[i];
        let len = read_uvarint(&self.saved, &mut pos)? as usize;
        self.saved.get(pos..).and_then(|rest| rest.get(..len)).ok_or_else(corrupt)
    }

    fn ids(&self, gram: u32) -> Result<Vec<u32>, IndexError> {
        let mut out = Vec::new();
        read_list(self.saved_list(gram)?, &mut out)?;
        if let Some(list) = self.added.get(&gram) {
            read_list(&list.steps, &mut out)?;
        }
        Ok(out)
    }

    /// The files that have what is needed, in order; `None` is every file.
    pub fn files(&self, need: &Need) -> Result<Option<Vec<u32>>, IndexError> {
        Ok(match need {
            Need::Nothing => None,
            Need::Gram(gram) => Some(self.ids(*gram)?),
            Need::OneOf(needs) => {
                let mut any = Vec::new();
                for need in needs {
                    match self.files(need)? {
                        Some(ids) => any.extend(ids),
                        None => return Ok(None),
                    }
                }
                any.sort_unstable();
                any.dedup();
                Some(any)
            }
            Need::All(needs) => {
                let mut both: Option<Vec<u32>> = None;
                for need in needs {
                    let Some(ids) = self.files(need)? else { continue };
                    both = Some(match both {
                        None => ids,
                        Some(mut before) => {
                            before.retain(|id| ids.binary_search(id).is_ok());
                            before
                        }
                    });
                    if both.as_ref().is_some_and(Vec::is_empty) {
                        break;
                    }
                }
                both
            }
        })
    }

    /// Writes the lists of the files that `keep` has, by group.
    pub fn write(&self, out: &mut impl Write, keep: impl Fn(u32) -> bool) -> Result<(), IndexError> {
        let mut groups: Vec<u32> = self.groups.iter().chain(self.added.keys()).copied().collect();
        groups.sort_unstable();
        groups.dedup();
        let mut head = Vec::new();
        let mut last = 0;
        for gram in groups {
            let mut list = List::default();
            self.ids(gram)?.into_iter().filter(|id| keep(*id)).for_each(|id| list.push(id));
            if list.steps.is_empty() {
                continue;
            }
            head.clear();
            push_uvarint(&mut head, (gram - last) as u64);
            push_uvarint(&mut head, list.steps.len() as u64);
            last = gram;
            out.write_all(&head)?;
            out.write_all(&list.steps)?;
        }
        Ok(())
    }

    pub fn read(saved: Vec<u8>) -> Result<Self, IndexError> {
        let (mut groups, mut starts) = (Vec::new(), Vec::new());
        let (mut pos, mut gram) = (0usize, 0u32);
        while pos < saved.len() {
            let step = u32::try_from(read_uvarint(&saved, &mut pos)?).map_err(|_| corrupt())?;
            gram = gram.checked_add(step).ok_or_else(corrupt)?;
            groups.push(gram);
            starts.push(pos);
            let len = read_uvarint(&saved, &mut pos)? as usize;
            pos = pos.checked_add(len).filter(|end| *end <= saved.len()).ok_or_else(corrupt)?;
        }
        Ok(Postings { saved, groups, starts, added: HashMap::new() })
    }

    /// The lists of an index from before 0.9.0, which also has every place in
    /// every file: read one number at a time, because it is that much bigger.
    pub fn read_version_1(from: impl Read) -> Result<Self, IndexError> {
        let mut bytes = std::io::BufReader::with_capacity(1 << 16, from).bytes();
        let mut next = || next_uvarint(|| bytes.next().ok_or_else(corrupt)?.map_err(IndexError::from));
        let mut lists = Vec::new();
        let mut saved = Vec::new();
        for _ in 0..next()? {
            let gram = u32::try_from(next()?).map_err(|_| corrupt())?;
            let _bytes = next()?;
            let mut list = List::default();
            for _ in 0..next()? {
                let step = u32::try_from(next()?).map_err(|_| corrupt())?;
                list.push(list.last.checked_add(step).ok_or_else(corrupt)?);
                for _ in 0..next()? {
                    next()?;
                }
            }
            lists.push((gram, saved.len()));
            push_uvarint(&mut saved, list.steps.len() as u64);
            saved.append(&mut list.steps);
        }
        lists.sort_unstable();
        saved.shrink_to_fit();
        let (groups, starts) = lists.into_iter().unzip();
        Ok(Postings { saved, groups, starts, added: HashMap::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some() -> Postings {
        let mut p = Postings::default();
        p.add(1, &[7, 300]);
        p.add(5, &[7]);
        p.add(1000, &[7, 0xff_ffff]);
        p
    }

    fn saved(p: &Postings, keep: impl Fn(u32) -> bool) -> Vec<u8> {
        let mut out = Vec::new();
        p.write(&mut out, keep).unwrap();
        out
    }

    #[test]
    fn saved_lists_come_back_and_take_more() {
        let mut p = Postings::read(saved(&some(), |_| true)).unwrap();
        p.add(1001, &[7, 8]);
        assert_eq!(p.ids(7).unwrap(), [1, 5, 1000, 1001]);
        assert_eq!(p.ids(8).unwrap(), [1001]);
        assert_eq!(p.ids(300).unwrap(), [1]);
        assert_eq!(p.ids(0xff_ffff).unwrap(), [1000]);
        assert!(p.ids(9).unwrap().is_empty());
        let again = Postings::read(saved(&p, |id| id != 1)).unwrap();
        assert_eq!(again.ids(7).unwrap(), [5, 1000, 1001]);
        assert_eq!(again.groups, [7, 8, 0xff_ffff], "a list without files is not saved");
    }

    #[test]
    fn cut_lists_are_an_error() {
        let whole = saved(&some(), |_| true);
        for len in 1..whole.len() {
            let Ok(p) = Postings::read(whole[..len].to_vec()) else { continue };
            assert!(p.groups.len() < 3, "cut at {len}");
        }
        assert!(Postings::read(vec![0xff; 12]).is_err());
        assert!(Postings::read_version_1(&[1u8, 7][..]).is_err());
    }

    #[test]
    fn needs_are_looked_up() {
        let p = some();
        let files = |need| p.files(&need).unwrap();
        assert_eq!(files(Need::Nothing), None);
        assert_eq!(files(Need::All(vec![Need::Gram(7), Need::Gram(300)])), Some(vec![1]));
        assert_eq!(files(Need::OneOf(vec![Need::Gram(300), Need::Gram(0xff_ffff)])), Some(vec![1, 1000]));
        assert_eq!(files(Need::OneOf(vec![])), Some(vec![]));
    }
}
