//! The saved index: `manifest.json` names the three files of one build. They
//! have the build in their names and the manifest is replaced last, so a
//! program that has an older build open keeps reading that one.

use crate::postings::Postings;
use crate::{DocMeta, IndexError, StoredDoc, Text, TrigramIndex};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The version `save` writes. `load` also reads version 1.
pub const INDEX_VERSION: u64 = 2;

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u64,
    docs: usize,
    /// Not in version 1.
    #[serde(default)]
    build: String,
    /// The sizes of the docs, the texts and the postings file. Not in version 1.
    #[serde(default)]
    bytes: [u64; 3],
}

#[derive(Serialize, Deserialize)]
struct SavedDoc {
    #[serde(flatten)]
    meta: DocMeta,
    /// Not in version 1. The texts follow each other in the order of the docs.
    #[serde(default)]
    len: u32,
}

/// Where the texts are that are not in memory.
#[derive(Default)]
pub(crate) enum Texts {
    #[default]
    None,
    /// All in one file.
    Packed(Mutex<File>),
    /// Version 1: `doc_<id>.bin` for each.
    Folder(PathBuf),
}

impl Texts {
    pub fn read(&self, id: u32, text: &Text) -> Result<Vec<u8>, IndexError> {
        match (text, self) {
            (Text::Memory(bytes), _) => Ok(bytes.clone()),
            (Text::Saved { at, len }, Texts::Packed(file)) => {
                let mut bytes = vec![0; *len as usize];
                // A reader that panicked left nothing half done: every read
                // goes to its own place first.
                let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
                file.seek(SeekFrom::Start(*at))?;
                file.read_exact(&mut bytes)?;
                Ok(bytes)
            }
            (Text::Saved { .. }, Texts::Folder(dir)) => named(&doc_file(dir, id), |p| std::fs::read(p)),
            (Text::Saved { .. }, Texts::None) => Err(IndexError::Other(format!("no text for file {id}"))),
        }
    }
}

fn doc_file(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("doc_{id}.bin"))
}

fn named<T>(path: &Path, act: impl FnOnce(&Path) -> std::io::Result<T>) -> Result<T, IndexError> {
    act(path).map_err(|e| std::io::Error::new(e.kind(), format!("read {}: {e}", path.display())).into())
}

fn parsed<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, IndexError> {
    serde_json::from_slice(&named(path, |p| std::fs::read(p))?)
        .map_err(|e| IndexError::Other(format!("parse {}: {e}", path.display())))
}

fn manifest(dir: &Path) -> Result<Manifest, IndexError> {
    let path = dir.join("manifest.json");
    let raw: serde_json::Value = parsed(&path)?;
    let version = raw["version"].as_u64().unwrap_or(0);
    if !(1..=INDEX_VERSION).contains(&version) {
        return Err(IndexError::Other(format!(
            "unsupported index manifest version {version} (expected {INDEX_VERSION}); `oss-cli hotset build` makes a new index"
        )));
    }
    serde_json::from_value(raw).map_err(|e| IndexError::Other(format!("parse {}: {e}", path.display())))
}

/// The version of the index in `dir`, if it has one that can be read.
pub fn saved_version(dir: &Path) -> Option<u64> {
    manifest(dir).ok().map(|m| m.version)
}

struct Files {
    docs: String,
    texts: String,
    postings: String,
}

fn files(build: &str) -> Files {
    Files {
        docs: format!("docs-{build}.json"),
        texts: format!("texts-{build}.bin"),
        postings: format!("postings-{build}.bin"),
    }
}

/// The build in the name of one of its files.
fn build_of(name: &str) -> Option<&str> {
    let between = |start, end| name.strip_prefix(start)?.strip_suffix(end);
    let build: &str = between("docs-", ".json")
        .or_else(|| between("texts-", ".bin"))
        .or_else(|| between("postings-", ".bin"))
        .or_else(|| between("manifest-", ".json.new"))?;
    let (time, process) = build.split_once('-')?;
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    (hex(time) && hex(process)).then_some(build)
}

fn is_version_1(name: &str) -> bool {
    let id = name.strip_prefix("doc_").and_then(|rest| rest.strip_suffix(".bin"));
    ["docs.json", "postings.bin"].contains(&name)
        || id.is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a build was begun so long ago that nobody is still writing it.
fn is_abandoned(build: &str, now: u128) -> bool {
    let begun = build.split_once('-').and_then(|(time, _)| u128::from_str_radix(time, 16).ok());
    begun.is_some_and(|begun| now.saturating_sub(begun) > A_DAY)
}

const A_DAY: u128 = 24 * 60 * 60 * 1_000_000_000;

fn same_folder(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Writes a file so that it is on the disk before the manifest names it.
fn written(path: &Path, fill: impl FnOnce(&mut BufWriter<File>) -> Result<(), IndexError>) -> Result<u64, IndexError> {
    let mut out = BufWriter::new(File::create(path)?);
    fill(&mut out)?;
    let file = out.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

/// An error if a file of the build is not there or was cut: a search in a part
/// of the lists would leave out files without a word.
fn check_sizes(dir: &Path, manifest: &Manifest) -> Result<(), IndexError> {
    let files = files(&manifest.build);
    for (name, bytes) in [&files.docs, &files.texts, &files.postings].into_iter().zip(manifest.bytes) {
        let path = dir.join(name);
        let size = named(&path, |p| std::fs::metadata(p))?.len();
        if size != bytes {
            return Err(IndexError::Other(format!("{} has {size} bytes, not {bytes}", path.display())));
        }
    }
    Ok(())
}

/// Whether `dir` has an index of the current version with all its files.
pub fn is_current(dir: &Path) -> bool {
    manifest(dir).is_ok_and(|m| m.version == INDEX_VERSION && check_sizes(dir, &m).is_ok())
}

impl TrigramIndex {
    pub fn save(&self, dir: &Path) -> Result<(), IndexError> {
        std::fs::create_dir_all(dir)?;
        let since_1970 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let now = since_1970.map_or(0, |t| t.as_nanos());
        let build = format!("{now:x}-{:x}", std::process::id());
        let files = files(&build);

        let mut docs: Vec<&StoredDoc> = self.docs.values().collect();
        docs.sort_unstable_by_key(|d| d.meta.id);
        let mut rows = Vec::with_capacity(docs.len());
        let texts = written(&dir.join(&files.texts), |out| {
            for doc in docs {
                let text = self.texts.read(doc.meta.id, &doc.text)?;
                out.write_all(&text)?;
                rows.push(SavedDoc { meta: doc.meta.clone(), len: text.len() as u32 });
            }
            Ok(())
        })?;
        let docs = written(&dir.join(&files.docs), |out| Ok(serde_json::to_writer(out, &rows)?))?;
        let postings = written(&dir.join(&files.postings), |out| {
            self.postings.write(out, |id| self.docs.contains_key(&id))
        })?;

        let new = dir.join(format!("manifest-{build}.json.new"));
        let named = Manifest { version: INDEX_VERSION, docs: rows.len(), build, bytes: [docs, texts, postings] };
        written(&new, |out| Ok(serde_json::to_writer(out, &named)?))?;
        let before = manifest(dir).ok();
        std::fs::rename(&new, dir.join("manifest.json"))?;
        self.clean(dir, &named, before, now)
    }

    /// Removes the build that was replaced and what an older crash left. A
    /// build that another program is writing now stays.
    fn clean(&self, dir: &Path, current: &Manifest, before: Option<Manifest>, now: u128) -> Result<(), IndexError> {
        // A program that has version 1 open reads its files at each search, so
        // they stay a day longer than the index.
        let version_1 = before.as_ref().is_some_and(|m| is_abandoned(&m.build, now))
            && !matches!(&self.texts, Texts::Folder(from) if same_folder(from, dir));
        for entry in std::fs::read_dir(dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let old = match build_of(&name) {
                Some(build) => {
                    build != current.build
                        && (before.as_ref().is_some_and(|m| m.build == build) || is_abandoned(build, now))
                }
                None => version_1 && is_version_1(&name),
            };
            if old {
                // Another program can have it open; it goes a day later.
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    /// Reads the lists of an index. The texts stay on disk until a search or
    /// `text` needs them.
    pub fn load(dir: &Path) -> Result<Self, IndexError> {
        let mut found = manifest(dir)?;
        loop {
            match Self::load_build(dir, &found) {
                Ok(index) => return Ok(index),
                Err(e) => {
                    // A new build can take the place of the one just named.
                    let now = manifest(dir)?;
                    if now.build == found.build {
                        return Err(e);
                    }
                    found = now;
                }
            }
        }
    }

    fn load_build(dir: &Path, manifest: &Manifest) -> Result<Self, IndexError> {
        if manifest.version == 1 {
            return Self::load_version_1(dir);
        }
        check_sizes(dir, manifest)?;
        let files = files(&manifest.build);
        let rows: Vec<SavedDoc> = parsed(&dir.join(&files.docs))?;
        let path = dir.join(&files.texts);
        let texts = named(&path, |p| File::open(p))?;
        let mut at = 0u64;
        let mut index = TrigramIndex::in_memory();
        for SavedDoc { meta, len } in rows {
            index.insert(meta, Text::Saved { at, len });
            at += len as u64;
        }
        if at != manifest.bytes[1] || index.docs.len() != manifest.docs {
            return Err(IndexError::Other(format!("{} is not of this list of files", path.display())));
        }
        index.texts = Texts::Packed(Mutex::new(texts));
        index.postings = Postings::read(named(&dir.join(&files.postings), |p| std::fs::read(p))?)?;
        Ok(index)
    }

    fn load_version_1(dir: &Path) -> Result<Self, IndexError> {
        let mut index = TrigramIndex::in_memory();
        let rows: Vec<SavedDoc> = parsed(&dir.join("docs.json"))?;
        for SavedDoc { meta, .. } in rows {
            let len = named(&doc_file(dir, meta.id), |p| std::fs::metadata(p))?.len() as u32;
            index.insert(meta, Text::Saved { at: 0, len });
        }
        index.texts = Texts::Folder(dir.to_path_buf());
        index.postings = Postings::read_version_1(named(&dir.join("postings.bin"), |p| File::open(p))?)?;
        Ok(index)
    }

    fn insert(&mut self, meta: DocMeta, text: Text) {
        self.next_id = self.next_id.max(meta.id.saturating_add(1));
        self.key_to_id.insert((meta.repo.clone(), meta.path.clone()), meta.id);
        self.docs.insert(meta.id, StoredDoc { meta, text });
    }
}

/// Gives the saved index another build name, such as one of long ago.
#[cfg(test)]
pub(crate) fn set_build(dir: &Path, build: &str) {
    let mut named = manifest(dir).unwrap();
    let (from, to) = (files(&named.build), files(build));
    for (a, b) in [(from.docs, to.docs), (from.texts, to.texts), (from.postings, to.postings)] {
        std::fs::rename(dir.join(a), dir.join(b)).unwrap();
    }
    named.build = build.to_string();
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&named).unwrap()).unwrap();
}

/// Writes `index` the way versions before 0.9.0 did.
#[cfg(test)]
pub(crate) fn save_version_1(index: &TrigramIndex, dir: &Path) {
    use crate::postings::push_uvarint;
    std::fs::create_dir_all(dir).unwrap();
    let mut lists: HashMap<u32, std::collections::BTreeMap<u32, Vec<u32>>> = HashMap::new();
    for (id, doc) in &index.docs {
        let text = index.text(*id).unwrap();
        std::fs::write(doc_file(dir, *id), &text).unwrap();
        for (at, w) in text.windows(3).enumerate() {
            let gram = u32::from_be_bytes([0, w[0], w[1], w[2]]);
            lists.entry(gram).or_default().entry(doc.meta.id).or_default().push(at as u32);
        }
    }
    let mut out = Vec::new();
    push_uvarint(&mut out, lists.len() as u64);
    for (gram, files) in lists {
        let mut list = Vec::new();
        push_uvarint(&mut list, files.len() as u64);
        let mut last = 0;
        for (id, places) in files {
            push_uvarint(&mut list, (id - last) as u64);
            last = id;
            push_uvarint(&mut list, places.len() as u64);
            let mut before = 0;
            for at in places {
                push_uvarint(&mut list, (at - before) as u64);
                before = at;
            }
        }
        push_uvarint(&mut out, gram as u64);
        push_uvarint(&mut out, list.len() as u64);
        out.extend(list);
    }
    std::fs::write(dir.join("postings.bin"), out).unwrap();
    let metas: Vec<&DocMeta> = index.docs.values().map(|d| &d.meta).collect();
    std::fs::write(dir.join("docs.json"), serde_json::to_vec(&metas).unwrap()).unwrap();
    std::fs::write(dir.join("manifest.json"), format!(r#"{{"version":1,"docs":{}}}"#, metas.len())).unwrap();
}
