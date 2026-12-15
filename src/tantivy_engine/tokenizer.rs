//! The trigram tokenizer that makes substring search possible.
//!
//! Tantivy matches whole terms, so a term index can answer `ext:` or a whole name, but not
//! "contains". The `name` field is therefore indexed with every 3-character gram of the value,
//! lowercased: a name of `n` characters yields `n - 2` tokens.
//!
//! A needle of three characters is then one term, and a longer needle is the AND of its grams
//! (see [`grams`]) — a **superset** of the documents whose name contains it, because the grams only
//! have to be present somewhere, not adjacent. `super::query` turns that into an exact match by
//! checking the needle against the name of every candidate; that is why no positions are indexed
//! here at all.
//!
//! Needles shorter than [`MIN_GRAM`] cannot be answered from this index and fall back to a scan of
//! the term dictionary (see [`super::query`]).

use tantivy::Index;
use tantivy::tokenizer::{LowerCaser, NgramTokenizer, TextAnalyzer};

/// The tokenizer name the `name` field refers to in the schema.
pub const NAME_TOKENIZER: &str = "name_ngram";

/// The size of every gram, and so the shortest needle this index can answer.
pub const MIN_GRAM: usize = 3;

/// Registers [`NAME_TOKENIZER`] on `index`. Must run before the first document is written and
/// after every open, because a tokenizer is never read back from the index directory.
pub fn install(index: &Index) -> tantivy::Result<()> {
    // One size only: with several, the grams of one offset would be interleaved with the next
    // offset's and the term set of a name would be no more selective than it needs to be.
    let ngram = NgramTokenizer::new(MIN_GRAM, MIN_GRAM, false)?;
    let analyzer = TextAnalyzer::builder(ngram).filter(LowerCaser).build();
    index.tokenizers().register(NAME_TOKENIZER, analyzer);
    Ok(())
}

/// The grams of `text`, in offset order, by characters: `text[i..i + MIN_GRAM]` for every `i`.
///
/// Indexing the name with these and querying with all of them gives a set of candidates that
/// contains every document where `text` occurs; a check on the name narrows it to exactly those.
pub fn grams(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < MIN_GRAM {
        return Vec::new();
    }
    chars.windows(MIN_GRAM).map(|w| w.iter().collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grams_are_every_window() {
        assert_eq!(grams("abcd"), ["abc", "bcd"]);
        assert_eq!(grams("abc"), ["abc"]);
        assert!(grams("ab").is_empty());
        assert!(grams("").is_empty());
    }

    #[test]
    fn grams_count_characters_not_bytes() {
        // Three characters, six bytes: the gram must be the whole string, not a split UTF-8 slice.
        assert_eq!(grams("日本語"), ["日本語"]);
        assert_eq!(grams("日本"), Vec::<String>::new());
        assert_eq!(grams("日本語x"), ["日本語", "本語x"]);
    }
}