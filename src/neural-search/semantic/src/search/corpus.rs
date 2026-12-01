//! Two-pass, query-independent source reconstruction. Retained state is positions
//! and query-relevant statistics, not corpus text, full word maps or embeddings.
use crate::{
    Result,
    chunk::Chunk,
    digest::sha256,
    index::reuse::{RebuildSource, ReusedRecord},
    lexical,
    source::{
        self, SourceContents, rg_input,
        snapshot::{self, SourceChanged, SourceFileDigest, SourceSnapshot},
        splitter,
    },
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

// Request-local corpus metadata, separate from result and disk-cache limits.
const MAX_CORPUS_METADATA_BYTES: usize = 128 * 1024 * 1024;
// Allow for allocator and lookup-map bookkeeping in addition to stored fields.
const FILE_ENTRY_OVERHEAD_BYTES: usize = 128;
const CHUNK_ENTRY_OVERHEAD_BYTES: usize = 96;

struct SourceFileEntry {
    path: PathBuf,
    display: String,
    digest: [u8; 32],
    in_snapshot: bool,
}
struct ChunkEntry {
    file: usize,
    start: usize,
    end: usize,
    provided: bool,
    length: usize,
    matches: Vec<(usize, usize)>,
    exact: bool,
    reused: Option<ReusedRecord>,
}
pub struct Corpus {
    files: Vec<SourceFileEntry>,
    documents: Vec<ChunkEntry>,
    pub corpus_len: usize,
    pub supplied: Vec<usize>,
    pub prose_only: bool,
    pub metadata_bytes: usize,
    pub source_peak_bytes: usize,
    pub source_snapshot: Option<SourceSnapshot>,
}
#[derive(Clone, Copy)]
pub(super) enum Provided<'a> {
    None,
    StdinOnly,
    Extra(&'a Path),
}

#[derive(Clone, Copy)]
enum Origin {
    Scope(Option<ReusedRecord>),
    Stdin,
    Supplement,
}

struct Capture<'a> {
    corpus: Corpus,
    terms: &'a [String],
    matcher: lexical::QueryMatcher<'a>,
    pattern: Option<lexical::ExactIdentifierMatcher>,
    files: HashMap<PathBuf, usize>,
    locations: HashMap<(String, usize, usize), usize>,
}

pub(super) struct CorpusBuilder<'a> {
    capture: Capture<'a>,
    source_snapshot: SourceSnapshot,
}

impl<'a> CorpusBuilder<'a> {
    pub(super) fn new(
        query: &str,
        terms: &'a [String],
        scope: &Path,
        file_count: usize,
    ) -> Result<Self> {
        let mut capture = Capture::new(query, terms)?;
        let source_snapshot = SourceSnapshot {
            scope: scope.as_os_str().as_encoded_bytes().to_vec(),
            files: Vec::with_capacity(file_count),
        };
        capture.corpus.budget(
            source_snapshot.scope.capacity()
                + source_snapshot.files.capacity() * std::mem::size_of::<SourceFileDigest>(),
        )?;
        Ok(Self {
            capture,
            source_snapshot,
        })
    }

    pub(super) fn take_pattern(&mut self) -> Option<lexical::ExactIdentifierMatcher> {
        self.capture.pattern.take()
    }

    pub(super) fn restore_pattern(&mut self, pattern: Option<lexical::ExactIdentifierMatcher>) {
        self.capture.pattern = pattern;
    }

    pub(super) fn push_snapshot_file(
        &mut self,
        name: &Path,
        digest: [u8; 32],
        peak_bytes: usize,
    ) -> Result<()> {
        let stamp = SourceFileDigest {
            path: name.as_os_str().as_encoded_bytes().to_vec(),
            digest,
        };
        self.capture.corpus.budget(stamp.path.capacity())?;
        self.source_snapshot.files.push(stamp);
        self.capture.corpus.source_peak_bytes =
            self.capture.corpus.source_peak_bytes.max(peak_bytes);
        Ok(())
    }

    pub(super) fn register_scope_file(
        &mut self,
        path: &Path,
        digest: [u8; 32],
        display: &str,
    ) -> Result<usize> {
        self.capture.register_file(path, digest, display, true)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_precomputed_chunk(
        &mut self,
        file: usize,
        display: &str,
        start: usize,
        end: usize,
        length: usize,
        matches: Vec<(usize, usize)>,
        exact: bool,
    ) -> Result<bool> {
        let key = (display.to_owned(), start, end);
        if self.capture.locations.contains_key(&key) {
            return Ok(false);
        }
        self.capture
            .push_chunk_entry(file, key, length, matches, exact, Origin::Scope(None))?;
        Ok(true)
    }

    pub(super) fn finish_scope(mut self) -> Corpus {
        self.capture.corpus.source_snapshot = Some(self.source_snapshot);
        self.capture.corpus.corpus_len = self.capture.corpus.len();
        self.capture.corpus
    }

    fn into_capture(mut self) -> Capture<'a> {
        self.capture.corpus.source_snapshot = Some(self.source_snapshot);
        self.capture.corpus.corpus_len = self.capture.corpus.len();
        self.capture
    }
}

impl Corpus {
    pub fn empty_scope(scope: &Path) -> Result<Self> {
        let mut corpus = Self::empty();
        let source_snapshot = SourceSnapshot {
            scope: scope.as_os_str().as_encoded_bytes().to_vec(),
            files: Vec::new(),
        };
        corpus.budget(source_snapshot.scope.capacity())?;
        corpus.source_snapshot = Some(source_snapshot);
        Ok(corpus)
    }

    fn empty() -> Self {
        Self {
            files: Vec::new(),
            documents: Vec::new(),
            corpus_len: 0,
            supplied: Vec::new(),
            prose_only: true,
            metadata_bytes: 0,
            source_peak_bytes: 0,
            source_snapshot: None,
        }
    }

    pub(super) fn scan(
        query: &str,
        provided: Provided<'_>,
        scope: &Path,
        exclude: &(impl Fn(&Path) -> bool + Sync),
        terms: &[String],
        reuse: &mut Option<RebuildSource>,
        discovered: Option<(&Path, Vec<PathBuf>)>,
    ) -> Result<Self> {
        let mut capture = if !matches!(provided, Provided::StdinOnly) {
            let (root, names) = match discovered {
                Some(pair) => pair,
                None => snapshot::discover_files(scope, exclude)?,
            };
            if let Some(source) = reuse.as_ref()
                && !source.compatible_paths(&names)?
            {
                *reuse = None;
            }
            if reuse.is_none()
                && names.len() >= super::cold::PARALLEL_MIN_FILES
                && crate::request::computing_threads() > 1
            {
                let mut builder = CorpusBuilder::new(query, terms, scope, names.len())?;
                super::cold::scan_scope(root, &names, terms, &mut builder)?;
                builder.into_capture()
            } else {
                let mut capture = Capture::new(query, terms)?;
                let mut source_snapshot = SourceSnapshot {
                    scope: scope.as_os_str().as_encoded_bytes().to_vec(),
                    files: Vec::with_capacity(names.len()),
                };
                capture.corpus.budget(
                    source_snapshot.scope.capacity()
                        + source_snapshot.files.capacity()
                            * std::mem::size_of::<SourceFileDigest>(),
                )?;
                for name in names {
                    crate::request::check()?;
                    let relative = name.strip_prefix(".").unwrap_or(&name);
                    let path = root.join(relative);
                    let bytes =
                        std::fs::read(&path).map_err(|error| source_read_error(error.into()))?;
                    let digest = sha256(&bytes);
                    let stamp = SourceFileDigest {
                        path: name.as_os_str().as_encoded_bytes().to_vec(),
                        digest,
                    };
                    capture.corpus.budget(stamp.path.capacity())?;
                    source_snapshot.files.push(stamp);
                    capture.corpus.source_peak_bytes =
                        capture.corpus.source_peak_bytes.max(bytes.capacity());
                    if bytes.contains(&0) {
                        continue;
                    }
                    let mut previous = reuse
                        .as_mut()
                        .map(|source| source.file(name.as_os_str().as_encoded_bytes(), &digest))
                        .transpose()?;
                    if let Some(previous) = &mut previous
                        && previous.unchanged
                    {
                        while let Some(record) = previous.next()? {
                            capture.add(
                                path.clone(),
                                digest,
                                record.chunk,
                                Origin::Scope(Some(record.reused)),
                            )?;
                        }
                        continue;
                    }
                    let source = SourceContents::from_text_bytes(bytes, digest);
                    capture.corpus.source_peak_bytes = capture
                        .corpus
                        .source_peak_bytes
                        .max(source.resident_bytes());
                    let ranges = splitter::ranges(&source.text, relative, &source.starts)?;
                    let display = relative.to_string_lossy();
                    for (start, end) in ranges {
                        let (start, end) = (start.max(1), end.min(source.lines()));
                        if start > end {
                            continue;
                        }
                        let content = source.part(start, end)?;
                        let reused = previous
                            .as_mut()
                            .map(|file| file.find(content))
                            .transpose()?
                            .flatten();
                        capture.add_scanned(
                            &path,
                            digest,
                            &display,
                            start,
                            end,
                            content,
                            Origin::Scope(reused),
                        )?;
                    }
                }
                capture.corpus.source_snapshot = Some(source_snapshot);
                capture.corpus.corpus_len = capture.corpus.len();
                capture
            }
        } else {
            Capture::new(query, terms)?
        };
        let input = match provided {
            Provided::None => None,
            Provided::StdinOnly => Some((Path::new("-"), Origin::Stdin)),
            Provided::Extra(path) => Some((path, Origin::Supplement)),
        };
        if let Some((input, origin)) = input {
            rg_input::visit(input, scope, |path, digest, chunk| {
                capture.add(path, digest, chunk, origin)
            })?;
            if matches!(origin, Origin::Stdin) {
                capture.corpus.corpus_len = capture.corpus.len();
            }
        }
        Ok(capture.corpus)
    }
    fn budget(&mut self, bytes: usize) -> Result<()> {
        self.metadata_bytes = self
            .metadata_bytes
            .checked_add(bytes)
            .ok_or("RAM_BUDGET: source metadata overflow")?;
        if self.metadata_bytes > MAX_CORPUS_METADATA_BYTES {
            return Err(
                "RAM_BUDGET: source metadata exceeds 128MiB; no partial scope returned".into(),
            );
        }
        Ok(())
    }
    pub fn len(&self) -> usize {
        self.documents.len()
    }
    pub fn exact(&self) -> std::collections::HashSet<usize> {
        self.documents
            .iter()
            .enumerate()
            .filter_map(|(i, d)| d.exact.then_some(i))
            .collect()
    }
    pub fn lexical(&self, terms: usize) -> Vec<f64> {
        if self.corpus_len == 0 {
            return vec![0.; self.len()];
        }
        let mut frequencies = vec![0usize; terms];
        let mut total = 0usize;
        for row in self.documents.iter().take(self.corpus_len) {
            total += row.length;
            for &(term, _) in &row.matches {
                frequencies[term] += 1;
            }
        }
        let average = (total as f64 / self.corpus_len as f64).max(1.);
        let idf: Vec<_> = frequencies
            .iter()
            .map(|&df| lexical::inverse_document_frequency(self.corpus_len, df))
            .collect();
        self.documents
            .iter()
            .map(|row| {
                row.matches
                    .iter()
                    .filter(|(term, _)| frequencies[*term] > 0)
                    .map(|&(term, count)| {
                        lexical::bm25_term_score(idf[term], count, row.length, average)
                    })
                    .sum()
            })
            .collect()
    }
    pub fn reused(&self, index: usize) -> Option<(ReusedRecord, (usize, usize))> {
        let doc = self.documents.get(index)?;
        doc.reused.map(|record| (record, (doc.start, doc.end)))
    }
    pub fn verify(&self, scope: &Path, exclude: &(impl Fn(&Path) -> bool + Sync)) -> Result<()> {
        for file in self.files.iter().filter(|f| !f.in_snapshot) {
            if snapshot::file_sha256(&file.path).map_or(true, |d| d != file.digest) {
                return Err(SourceChanged.into());
            }
        }
        if let Some(snapshot) = &self.source_snapshot {
            snapshot.verify(scope, exclude)?;
        }
        Ok(())
    }
}

impl<'a> Capture<'a> {
    fn new(query: &str, terms: &'a [String]) -> Result<Self> {
        Ok(Self {
            corpus: Corpus::empty(),
            terms,
            matcher: lexical::QueryMatcher::new(terms),
            pattern: lexical::exact_identifier_pattern(query)?,
            files: HashMap::new(),
            locations: HashMap::new(),
        })
    }

    fn register_file(
        &mut self,
        path: &Path,
        digest: [u8; 32],
        display: &str,
        in_snapshot: bool,
    ) -> Result<usize> {
        let corpus = &mut self.corpus;
        if let Some(&id) = self.files.get(path) {
            if corpus.files[id].digest != digest {
                return Err(SourceChanged.into());
            }
            corpus.files[id].in_snapshot |= in_snapshot;
            Ok(id)
        } else {
            corpus.budget(
                std::mem::size_of::<SourceFileEntry>()
                    + path.as_os_str().len() * 2
                    + display.len()
                    + FILE_ENTRY_OVERHEAD_BYTES,
            )?;
            let id = corpus.files.len();
            corpus.files.push(SourceFileEntry {
                path: path.to_path_buf(),
                display: display.to_owned(),
                digest,
                in_snapshot,
            });
            self.files.insert(path.to_path_buf(), id);
            Ok(id)
        }
    }

    fn push_chunk_entry(
        &mut self,
        file: usize,
        key: (String, usize, usize),
        length: usize,
        matches: Vec<(usize, usize)>,
        exact: bool,
        origin: Origin,
    ) -> Result<()> {
        let in_snapshot = matches!(origin, Origin::Scope(_));
        let supplied = matches!(origin, Origin::Supplement);
        let corpus = &mut self.corpus;
        corpus.budget(
            std::mem::size_of::<ChunkEntry>()
                + matches.capacity() * std::mem::size_of::<(usize, usize)>()
                + key.0.len()
                + CHUNK_ENTRY_OVERHEAD_BYTES,
        )?;
        let document = corpus.documents.len();
        corpus.documents.push(ChunkEntry {
            file,
            start: key.1,
            end: key.2,
            provided: !in_snapshot,
            length,
            matches,
            exact,
            reused: match origin {
                Origin::Scope(record) => record,
                _ => None,
            },
        });
        corpus.prose_only &= source::is_prose(&key.0);
        self.locations.insert(key, document);
        if supplied {
            corpus.supplied.push(document);
        }
        Ok(())
    }

    fn finish_entry(
        &mut self,
        file: usize,
        key: (String, usize, usize),
        content: &str,
        length: usize,
        matches: Vec<(usize, usize)>,
        origin: Origin,
    ) -> Result<()> {
        let exact = self
            .pattern
            .as_ref()
            .is_some_and(|pattern| pattern.is_match(content));
        self.push_chunk_entry(file, key, length, matches, exact, origin)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_scanned(
        &mut self,
        path: &Path,
        digest: [u8; 32],
        display: &str,
        start: usize,
        end: usize,
        content: &str,
        origin: Origin,
    ) -> Result<()> {
        let in_snapshot = matches!(origin, Origin::Scope(_));
        let supplied = matches!(origin, Origin::Supplement);
        let file = self.register_file(path, digest, display, in_snapshot)?;
        let key = (display.to_owned(), start, end);
        if let Some(&id) = self.locations.get(&key) {
            if supplied {
                self.corpus.budget(std::mem::size_of::<usize>())?;
                self.corpus.supplied.push(id);
            }
            return Ok(());
        }
        let (length, matches) = self.matcher.match_document(display, content);
        self.finish_entry(file, key, content, length, matches, origin)
    }

    fn add(&mut self, path: PathBuf, digest: [u8; 32], chunk: Chunk, origin: Origin) -> Result<()> {
        let in_snapshot = matches!(origin, Origin::Scope(_));
        let supplied = matches!(origin, Origin::Supplement);
        let file = self.register_file(&path, digest, &chunk.path, in_snapshot)?;
        let key = (chunk.path, chunk.start, chunk.end);
        if let Some(&id) = self.locations.get(&key) {
            if supplied {
                self.corpus.budget(std::mem::size_of::<usize>())?;
                self.corpus.supplied.push(id);
            }
            return Ok(());
        }
        let matches: Vec<_> = self
            .terms
            .iter()
            .enumerate()
            .filter_map(|(id, term)| chunk.counts.get(term).map(|&count| (id, count)))
            .collect();
        let length = chunk.counts.values().sum();
        self.finish_entry(file, key, &chunk.content, length, matches, origin)
    }
}

pub(super) fn source_read_error(error: crate::Error) -> crate::Error {
    if error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        SourceChanged.into()
    } else {
        error
    }
}
const RANK_READER_CACHE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct ChunkReader {
    views: Vec<(usize, bool, SourceContents)>,
    retained: usize,
    cache_limit: usize,
    pub peak: usize,
}
impl ChunkReader {
    pub fn for_ranking() -> Self {
        Self {
            cache_limit: RANK_READER_CACHE_BYTES,
            ..Self::default()
        }
    }
    pub fn retained_bytes(&self) -> usize {
        self.retained
    }
    pub fn chunk(&mut self, corpus: &Corpus, index: usize) -> Result<Chunk> {
        let doc = corpus
            .documents
            .get(index)
            .ok_or("invalid source document id")?;
        let file = &corpus.files[doc.file];
        let pos = if let Some(pos) = self
            .views
            .iter()
            .position(|(id, provided, _)| *id == doc.file && *provided == doc.provided)
        {
            pos
        } else {
            if self.cache_limit == 0 {
                // never retain the previous file during load
                self.views.clear();
                self.retained = 0;
            }
            let source = SourceContents::read(&file.path).map_err(source_read_error)?;
            if source.digest != file.digest || source.binary {
                return Err(SourceChanged.into());
            }
            let resident = source.resident_bytes();
            if self.cache_limit > 0 {
                while !self.views.is_empty() && self.retained + resident > self.cache_limit {
                    let (_, _, evicted) = self.views.remove(0);
                    self.retained = self.retained.saturating_sub(evicted.resident_bytes());
                }
            }
            self.retained += resident;
            self.peak = self.peak.max(self.retained);
            self.views.push((doc.file, doc.provided, source));
            self.views.len() - 1
        };
        let source = &self.views[pos].2;
        Ok(Chunk {
            path: file.display.clone(),
            start: doc.start,
            end: doc.end,
            content: source.part(doc.start, doc.end)?.into(),
            counts: HashMap::new(),
            scores: None,
        })
    }
}
