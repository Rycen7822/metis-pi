//! Request-only query frequencies. Never retain decoded records or full counts.
use super::record::Record;
use crate::{Result, lexical};
use std::collections::BTreeMap;

const SCRATCH: usize = 1 << 20;
const WIDE: u16 = u16::MAX;

pub(super) struct Scratch {
    cells: usize,
    wide: usize,
}

impl Scratch {
    pub fn admit(
        records: usize,
        total_length: usize,
        query: &BTreeMap<String, usize>,
    ) -> Option<Self> {
        let cells = records.checked_mul(query.len() + 1)?;
        // Both document lengths and the distinct queried frequencies each sum to at most total_length.
        let wide = (2 * (total_length / usize::from(WIDE))).min(cells);
        let arrays = cells
            .checked_mul(size_of::<u16>())?
            .checked_add(wide.checked_mul(size_of::<usize>())?)?;
        let bytes = query.keys().try_fold(arrays, |sum, word| {
            sum.checked_add(
                word.capacity() + size_of::<String>() + size_of::<usize>() + size_of::<f64>(),
            )
        })?;
        (bytes <= SCRATCH).then_some(Self { cells, wide })
    }
}

pub(super) struct Statistics<'a> {
    words: &'a [String],
    cells: Vec<u16>,
    wide: Vec<usize>,
    remaining_length: usize,
}

impl<'a> Statistics<'a> {
    pub fn new(scratch: &Scratch, words: &'a [String], total_length: usize) -> Self {
        Self {
            words,
            cells: Vec::with_capacity(scratch.cells),
            wide: Vec::with_capacity(scratch.wide),
            remaining_length: total_length,
        }
    }

    pub fn push(&mut self, record: &Record<'_>) -> Result<()> {
        self.remaining_length = self
            .remaining_length
            .checked_sub(record.length)
            .ok_or("inconsistent corpus length")?;
        self.push_cell(record.length);
        for word in self.words {
            self.push_cell(record.chunk.counts.get(word).copied().unwrap_or(0));
        }
        Ok(())
    }

    fn push_cell(&mut self, value: usize) {
        let packed = if value < usize::from(WIDE) {
            value as u16
        } else {
            self.wide.push(value);
            WIDE
        };
        self.cells.push(packed);
    }

    pub fn finish(self, average_length: f64, output: &mut [f64]) -> Result<()> {
        let width = self.words.len() + 1;
        if self.remaining_length != 0 {
            return Err("inconsistent corpus length".into());
        }
        if self.cells.len() != output.len() * width {
            return Err("incomplete lexical statistics".into());
        }
        let mut df = vec![0usize; self.words.len()];
        for row in self.cells.chunks_exact(width) {
            for (df, tf) in df.iter_mut().zip(&row[1..]) {
                *df += usize::from(*tf > 0);
            }
        }
        let count = output.len();
        let idf: Vec<_> = df
            .into_iter()
            .map(|df| lexical::inverse_document_frequency(count, df))
            .collect();
        let mut wide = self.wide.into_iter();
        let mut unpack = |value: u16| {
            if value == WIDE {
                wide.next().expect("wide lexical cell has a sidecar value")
            } else {
                usize::from(value)
            }
        };
        for (result, row) in output.iter_mut().zip(self.cells.chunks_exact(width)) {
            let length = unpack(row[0]);
            *result = row[1..]
                .iter()
                .zip(&idf)
                .filter(|(tf, _)| **tf > 0)
                .map(|(&tf, &idf)| {
                    lexical::bm25_term_score(idf, unpack(tf), length, average_length)
                })
                .sum();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunk::Chunk,
        index::{codec::Decoder, record::write_record},
        models::{CODE_EMBEDDING_DIMENSION, DocumentVector},
    };
    use half::f16;
    use std::{collections::HashMap, io::Cursor};

    #[test]
    fn wide_slots_preserve_counts_and_signed_zero() -> Result<()> {
        let words = ["alpha".to_owned(), "beta".to_owned()];
        let vectors = [f16::ZERO; CODE_EMBEDDING_DIMENSION];
        let mut output = Cursor::new(Vec::new());
        let wide = usize::from(WIDE);
        let rows = [
            HashMap::from([("alpha".into(), wide - 1)]),
            HashMap::from([("alpha".into(), wide), ("beta".into(), 1)]),
            HashMap::from([("alpha".into(), wide + 1), ("beta".into(), wide + 2)]),
            HashMap::from([("other".into(), wide + 1)]),
        ];
        let expected = 5 * wide + 4;
        let terms = words.iter().cloned().map(|word| (word, 0)).collect();
        let mut decoder = Decoder::new()?;
        let scratch = Scratch::admit(rows.len(), expected, &terms).expect("fixture fits");
        let mut stats = Statistics::new(&scratch, &words, expected);
        for counts in rows {
            let mut chunk = Chunk::new("document.rs".into(), 1, 1, "alpha\n".into());
            chunk.counts = counts;
            let (offset, _) = write_record(&mut output, &chunk, DocumentVector::Code(&vectors))?;
            let record = Record::open(output.get_ref(), offset as usize, &mut decoder)?;
            let too_short = record.length - 1;
            let scratch = Scratch::admit(1, too_short, &terms).expect("fixture fits");
            let mut wrong_size = Statistics::new(&scratch, &words, too_short);
            assert!(wrong_size.push(&record).is_err());
            stats.push(&record)?;
        }
        let mut scores = [0.0; 4];
        let avg = expected as f64 / 4.0;
        stats.finish(avg, &mut scores)?;
        let alpha = lexical::inverse_document_frequency(4, 3);
        let beta = lexical::inverse_document_frequency(4, 2);
        let term = |idf, tf, length| lexical::bm25_term_score(idf, tf, length, avg);
        let fixed = [
            term(alpha, wide - 1, wide - 1),
            term(alpha, wide, wide + 1) + term(beta, 1, wide + 1),
            term(alpha, wide + 1, 2 * wide + 3) + term(beta, wide + 2, 2 * wide + 3),
            -0.0,
        ];
        assert_eq!(scores.map(f64::to_bits), fixed.map(f64::to_bits));
        Ok(())
    }

    #[test]
    fn keeps_lower_and_upper_memory_boundaries() {
        let terms = (0..13).map(|i| (format!("term{i}"), 0)).collect();
        assert!(Scratch::admit(30_964, 7_000_000, &terms).is_some());
        assert!(Scratch::admit(100_000, 7_000_000, &terms).is_none());
        assert!(Scratch::admit(usize::MAX, 0, &terms).is_none());
    }
}
