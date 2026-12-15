//! Translation of the app's query language into Tantivy queries.
//!
//! [`crate::search`] parses the language once and hands every clause over as a [`Test`]. Each test
//! becomes one Tantivy query, and a clause becomes the boolean combination the parser promises:
//! the alternatives ORed, the entry-type filter ANDed in front, and `!` a MUST NOT over everything
//! else.
//!
//! Almost every test has an exact Tantivy translation:
//! - a name substring of [`MIN_GRAM`] characters is the AND of its grams (one term for exactly
//!   three characters, which is exact), a superset that the name check below narrows down;
//! - a shorter one and a wildcard are matched against the term dictionary of the whole name
//!   (`name_lower`, or `name_raw` when *Match case* is on), where Tantivy requires the whole term
//!   to match, so the pattern is padded to `.*needle.*`;
//! - a path term is the same pattern over the whole path;
//! - `ext:`, `file:`, `folder:`, `size:` and `dm:` are term and range queries over fast fields.
//!
//! Three things are decided per document instead, and become a [`Verify`]: the confirmation of a
//! multi-gram substring (the grams alone are a superset), every `regex:` (Tantivy's automaton
//! refuses the anchors `^` and `$` that the language allows, and silently answers others wrongly,
//! so the clause is checked as a whole), and a wildcard that is nothing but `*`. The rest of the
//! query still narrows the candidates; a query that is nothing but such a clause therefore scans,
//! exactly as the in-memory engine does for the same query.

use super::schema::Fields;
use super::tokenizer::{MIN_GRAM, grams};
use crate::search::{Clause, Cmp, Query, Test};
use std::ops::Bound;
use tantivy::Term;
use tantivy::query::{
    AllQuery, BooleanQuery, EmptyQuery, Occur, Query as TantivyQuery, RangeQuery, RegexQuery, TermQuery, TermSetQuery,
};
use tantivy::schema::{Field, IndexRecordOption};

/// A check on a document that Tantivy cannot express as a query, run on every candidate.
pub type Verify<'a> = Box<dyn for<'r> Fn(&Row<'r>) -> bool + 'a>;

/// What a query became: a Tantivy query, and the checks to apply to its matches.
pub struct Plan<'a> {
    pub query: Box<dyn TantivyQuery>,
    /// `None` when the query is exact, which is every query without a `regex:` or an anchor.
    pub verify: Option<Verify<'a>>,
}

/// The plan for `query`. An empty query matches everything, as the parser's `is_empty` means
/// "no filter".
pub fn translate<'a>(query: &'a Query, fields: &Fields) -> tantivy::Result<Plan<'a>> {
    let case = query.case_sensitive();
    let mut parts: Vec<(Occur, Box<dyn TantivyQuery>)> = Vec::with_capacity(query.clauses().len());
    let mut checks: Vec<Verify<'a>> = Vec::new();
    for clause in query.clauses() {
        match clause_query(clause, case, fields) {
            Some((part, true)) => parts.push((Occur::Must, part)),
            // A query that only narrows: it runs, and the clause still decides itself.
            Some((part, false)) => {
                parts.push((Occur::Must, part));
                checks.push(Box::new(move |row| clause_matches(clause, row, case)));
            }
            // Not expressible: the clause decides on its own which documents pass.
            None => checks.push(Box::new(move |row| clause_matches(clause, row, case))),
        }
    }
    let query: Box<dyn TantivyQuery> = match parts.len() {
        0 => Box::new(AllQuery),
        1 => parts.pop().map(|(_, q)| q).expect("one clause"),
        _ => Box::new(BooleanQuery::new(parts)),
    };
    let verify: Option<Verify<'a>> = if checks.is_empty() {
        None
    } else {
        // Every check is already in its final form (the `!` of its clause included), so they are
        // all ANDed as they are.
        Some(Box::new(move |row| checks.iter().all(|check| check(row))))
    };
    Ok(Plan { query, verify })
}

/// The whole clause as one Tantivy query, with whether that query is exact. `None` when no useful
/// query can be built, in which case the clause is only checked.
fn clause_query(clause: &Clause, case: bool, fields: &Fields) -> Option<(Box<dyn TantivyQuery>, bool)> {
    let mut parts: Vec<(Occur, Box<dyn TantivyQuery>)> = Vec::with_capacity(2);
    let mut exact = true;
    if let Some(kind) = &clause.kind {
        let (query, kind_exact) = translate_test(kind, case, fields)?;
        exact &= kind_exact;
        parts.push((Occur::Must, query));
    }
    let mut alts: Vec<(Occur, Box<dyn TantivyQuery>)> = Vec::with_capacity(clause.alts.len());
    for test in &clause.alts {
        let (query, alt_exact) = translate_test(test, case, fields)?;
        exact &= alt_exact;
        alts.push((Occur::Should, query));
    }
    parts.push((
        Occur::Must,
        match alts.len() {
            0 => Box::new(EmptyQuery),
            1 => alts.pop().map(|(_, q)| q).expect("one alternative"),
            _ => Box::new(BooleanQuery::new(alts)),
        },
    ));
    let inner: Box<dyn TantivyQuery> = Box::new(BooleanQuery::new(parts));
    if !clause.negate {
        return Some((inner, exact));
    }
    // A negated clause can only be a query when it is exact: `!abc` over a superset would exclude
    // documents that hold the grams without holding the needle. An exact one keeps everything it
    // does not match, so the positive side has to be MUST NOT behind a query matching everything:
    // a boolean query of MUST NOTs alone matches nothing.
    exact.then(|| {
        (
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, Box::new(AllQuery) as Box<dyn TantivyQuery>),
                (Occur::MustNot, inner),
            ])) as Box<dyn TantivyQuery>,
            true,
        )
    })
}

/// One test as a Tantivy query, with whether it matches exactly what the test means.
fn translate_test(test: &Test, case: bool, fields: &Fields) -> Option<(Box<dyn TantivyQuery>, bool)> {
    Some(match test {
        Test::Text { needle, path, .. } => text_query(needle, *path, case, fields)?,
        Test::Wildcard { pattern, path, .. } => {
            // `*`, `**`, … is every name or path, including the empty name of a volume root, which
            // no term in the dictionary stands for. It is decided per document.
            if pattern.chars().all(|c| c == '*') {
                return None;
            }
            let field = pattern_field(*path, case, fields)?;
            (regex_query(glob_pattern(pattern, case), field).ok()?, true)
        }
        // Tantivy's automaton refuses `^` and `$` with an error, and answers some patterns it
        // accepts with no match at all, so a regular expression is never left to it.
        Test::Regex { .. } => return None,
        Test::Ext(exts) => {
            let terms: Vec<Term> = exts.iter().map(|e| Term::from_field_text(fields.ext, e)).collect();
            if terms.is_empty() {
                return Some((Box::new(EmptyQuery), true));
            }
            // A folder has no extension, whatever dots its name has: `ext:rs` never matches one.
            (
                Box::new(BooleanQuery::new(vec![
                    (Occur::Must, Box::new(TermSetQuery::new(terms)) as Box<dyn TantivyQuery>),
                    (Occur::Must, Box::new(entry_type(fields, false))),
                ])),
                true,
            )
        }
        Test::Folder => (Box::new(entry_type(fields, true)), true),
        Test::File => (Box::new(entry_type(fields, false)), true),
        Test::Size(cmp) => {
            let (lo, hi) = u64_bounds(*cmp);
            (
                Box::new(BooleanQuery::new(vec![
                    (Occur::Must, Box::new(entry_type(fields, false)) as Box<dyn TantivyQuery>),
                    (Occur::Must, Box::new(range_query(fields.size, lo, hi, Term::from_field_u64))),
                ])),
                true,
            )
        }
        Test::Modified(cmp) => {
            let (lo, hi) = i64_bounds(*cmp);
            (Box::new(range_query(fields.modified, lo, hi, Term::from_field_i64)), true)
        }
    })
}

/// The field a name-or-path pattern is matched against, or `None` when no field can answer it.
///
/// Three cases work from a term dictionary: a name (as typed, through `name_raw`, or lowercased
/// through `name_lower`) and a lowercased path (through `path_lower`). A path **as typed** has no
/// indexed field — `path` is stored only, because a term dictionary of one unique long string per
/// file costs ~30 MiB per million files — so that one is decided by a per-document check.
fn pattern_field(path: bool, case: bool, fields: &Fields) -> Option<Field> {
    match (path, case) {
        (true, true) => None,
        (true, false) => Some(fields.path_lower),
        (false, true) => Some(fields.name_raw),
        (false, false) => Some(fields.name_lower),
    }
}

/// A name substring: grams when the needle is long enough to have them, the term dictionary
/// otherwise (and when the case has to be preserved, since the gram index is lowercased).
fn text_query(needle: &str, path: bool, case: bool, fields: &Fields) -> Option<(Box<dyn TantivyQuery>, bool)> {
    if path {
        let field = pattern_field(true, case, fields)?;
        return Some((regex_query(substring_pattern(needle, case), field).ok()?, true));
    }
    if case {
        return Some((regex_query(format!(".*{}.*", regex::escape(needle)), fields.name_raw).ok()?, true));
    }
    if needle.chars().count() < MIN_GRAM {
        return Some((regex_query(substring_pattern(needle, false), fields.name_lower).ok()?, true));
    }
    Some(gram_query(needle, fields.name))
}

/// The query for a needle of at least [`MIN_GRAM`] characters: its grams, all of them, as an AND.
///
/// One gram is exactly the needle. Several grams are a superset — they match wherever the grams
/// are, adjacent or not — which the caller narrows with a check on the name. That is a deliberate
/// trade: a phrase query over the grams would be exact in Tantivy, but its scorer asserts when a
/// boolean query seeks it backwards, so the confirmation is done here instead of trusting it.
fn gram_query(needle: &str, field: Field) -> (Box<dyn TantivyQuery>, bool) {
    let terms = grams(needle);
    match terms.len() {
        0 => (Box::new(EmptyQuery), true),
        1 => {
            let term = Term::from_field_text(field, &terms[0]);
            (Box::new(TermQuery::new(term, IndexRecordOption::Basic)), true)
        }
        _ => {
            let parts: Vec<(Occur, Box<dyn TantivyQuery>)> = terms
                .into_iter()
                .map(|gram| (Occur::Must, Box::new(TermQuery::new(Term::from_field_text(field, &gram), IndexRecordOption::Basic)) as Box<dyn TantivyQuery>))
                .collect();
            (Box::new(BooleanQuery::new(parts)), false)
        }
    }
}

/// `needle` as a pattern that matches a whole term containing it. Tantivy requires the pattern to
/// match the entire term, and the old matcher searched anywhere in the text, so the pattern is
/// padded on both sides.
fn substring_pattern(needle: &str, case: bool) -> String {
    let flags = if case { "" } else { "(?i)" };
    format!("{flags}.*(?:{}).*", regex::escape(needle))
}

/// `pattern` as a pattern that matches a whole term, as the glob matcher does: `*` is any run of
/// characters, `?` is one, everything else is literal.
fn glob_pattern(pattern: &str, case: bool) -> String {
    let mut out = String::with_capacity(pattern.len() + 4);
    if !case {
        out.push_str("(?i)");
    }
    for c in pattern.chars() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            c => out.push_str(&regex::escape(&c.to_string())),
        }
    }
    out
}

fn regex_query(pattern: String, field: Field) -> tantivy::Result<Box<dyn TantivyQuery>> {
    Ok(Box::new(RegexQuery::from_pattern(&pattern, field)?))
}

fn entry_type(fields: &Fields, folder: bool) -> TermQuery {
    TermQuery::new(Term::from_field_u64(fields.is_dir, folder as u64), IndexRecordOption::Basic)
}

fn range_query<T>(field: Field, lo: Bound<T>, hi: Bound<T>, term: impl Fn(Field, T) -> Term) -> RangeQuery {
    RangeQuery::new(lo.map(|v| term(field, v)), hi.map(|v| term(field, v)))
}

/// `cmp` as bounds on a size, which is never negative: a bound below zero keeps its meaning.
fn u64_bounds(cmp: Cmp) -> (Bound<u64>, Bound<u64>) {
    let v = |x: i64| x.max(0) as u64;
    match cmp {
        Cmp::Lt(x) => (Bound::Unbounded, Bound::Excluded(v(x))),
        Cmp::Le(x) => (Bound::Unbounded, Bound::Included(v(x))),
        Cmp::Gt(x) => (Bound::Excluded(v(x)), Bound::Unbounded),
        Cmp::Ge(x) => (Bound::Included(v(x)), Bound::Unbounded),
        Cmp::Range(lo, hi) => (Bound::Included(v(lo)), Bound::Excluded(v(hi))),
    }
}

fn i64_bounds(cmp: Cmp) -> (Bound<i64>, Bound<i64>) {
    match cmp {
        Cmp::Lt(x) => (Bound::Unbounded, Bound::Excluded(x)),
        Cmp::Le(x) => (Bound::Unbounded, Bound::Included(x)),
        Cmp::Gt(x) => (Bound::Excluded(x), Bound::Unbounded),
        Cmp::Ge(x) => (Bound::Included(x), Bound::Unbounded),
        Cmp::Range(lo, hi) => (Bound::Included(lo), Bound::Excluded(hi)),
    }
}

// ─── The checks Tantivy cannot run ──────────────────────────────────────────

/// The values a per-document check reads: the name and the path **as typed**, and the three
/// columns a filter can test. A check lowercases the text itself when the query is
/// case-insensitive, because the needle it compares against is already lowercased by the parser.
pub struct Row<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub is_dir: bool,
    pub size: u64,
    pub modified: i64,
}

/// Whether `clause` matches `row`, with its `!` applied: the same rules as
/// [`crate::search::Query`] applies to an in-memory entry.
fn clause_matches(clause: &Clause, row: &Row<'_>, case: bool) -> bool {
    let hit = clause.kind.as_ref().is_none_or(|kind| row_matches(kind, row, case))
        && clause.alts.iter().any(|test| row_matches(test, row, case));
    hit != clause.negate
}

fn row_matches(test: &Test, row: &Row<'_>, case: bool) -> bool {
    match test {
        Test::Text { needle, path, .. } => {
            let hay = if *path { row.path } else { row.name };
            // `needle` is already lowercased unless the query matches case.
            if case { hay.contains(needle.as_str()) } else { hay.to_lowercase().contains(needle.as_str()) }
        }
        // The wildcard and the regular expression were compiled with the same case rule, so they
        // take the text as typed.
        Test::Wildcard { glob, path, .. } => glob.is_match(if *path { row.path } else { row.name }),
        Test::Regex { re, path, .. } => re.is_match(if *path { row.path } else { row.name }),
        Test::Ext(exts) => !row.is_dir && exts.iter().any(|ext| has_extension(row.name, ext)),
        Test::Folder => row.is_dir,
        Test::File => !row.is_dir,
        Test::Size(cmp) => !row.is_dir && cmp.matches(row.size.min(i64::MAX as u64) as i64),
        Test::Modified(cmp) => cmp.matches(row.modified),
    }
}

/// Whether the extension of `name` is `ext`, ignoring case and without allocating. A folder never
/// has one, however many dots its name has: the caller excludes folders.
fn has_extension(name: &str, ext: &str) -> bool {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot + 1..].eq_ignore_ascii_case(ext),
        _ => ext.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchOptions;

    #[test]
    fn a_substring_pattern_matches_anywhere_and_escapes() {
        assert_eq!(substring_pattern("a.b", false), "(?i).*(?:a\\.b).*");
        assert_eq!(substring_pattern("a.b", true), ".*(?:a\\.b).*");
    }

    #[test]
    fn a_glob_pattern_keeps_its_wildcards() {
        assert_eq!(glob_pattern("*.rs", false), "(?i).*\\.rs");
        assert_eq!(glob_pattern("a?c", true), "a.c");
        assert_eq!(glob_pattern("a[1]", true), "a\\[1\\]");
    }

    /// The parser hands over text that is already lowercased unless the query matches case, so the
    /// check lowercases the row (never the needle) and leaves the text alone when *Match case* is
    /// on.
    #[test]
    fn the_row_check_follows_the_parsed_tests() {
        let mixed = Row { name: "MAIN.RS", path: r"C:\Docs\MAIN.RS", is_dir: false, size: 100, modified: 5 };
        let insensitive = Query::parse("main", SearchOptions::default()).unwrap();
        let sensitive = Query::parse("main", SearchOptions { match_case: true, ..SearchOptions::default() }).unwrap();
        assert!(clause_matches(&insensitive.clauses()[0], &mixed, false), "case-insensitive matches MAIN.RS");
        assert!(!clause_matches(&sensitive.clauses()[0], &mixed, true), "MAIN.RS does not contain `main`");
        let negated = Query::parse("!main", SearchOptions::default()).unwrap();
        assert!(!clause_matches(&negated.clauses()[0], &mixed, false), "`!main` excludes it");
        // `folder:x` is the type test ANDed with the term, both inside the one clause.
        let folder = Row { name: "docs", path: r"c:\docs", is_dir: true, size: 0, modified: 0 };
        let folders = Query::parse("folder:docs", SearchOptions::default()).unwrap();
        assert!(clause_matches(&folders.clauses()[0], &folder, false));
        assert!(!clause_matches(&folders.clauses()[0], &mixed, false), "a file is not a folder");
    }
}