//! Keyword relevance: which texts are worth reading for a query. A rank says
//! nothing about a result's authority, truth or currency.

/// Words that shape a question rather than name its subject.
const STOPWORDS: &[&str] = &[
    "about", "all", "also", "and", "any", "are", "been", "being", "but", "can", "could", "did",
    "does", "each", "for", "from", "get", "had", "has", "have", "how", "into", "its", "may",
    "might", "more", "most", "must", "not", "one", "only", "other", "our", "out", "per", "shall",
    "should", "some", "such", "than", "that", "the", "their", "them", "then", "there", "these",
    "they", "this", "those", "two", "use", "used", "uses", "using", "via", "was", "were", "what",
    "when", "where", "which", "who", "why", "will", "with", "would", "you", "your",
];

/// Results scoring under this share of the best one are noise beside it.
const RELATIVE_CUTOFF: f64 = 0.25;

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 3)
        .map(str::to_lowercase)
}

/// The distinct subject words of a query, in order.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for word in words(query) {
        if !STOPWORDS.contains(&word.as_str()) && !terms.contains(&word) {
            terms.push(word);
        }
    }
    terms
}

/// A lower-case word without its common English endings.
fn stem(word: &str) -> String {
    let mut stem = word.to_string();
    if let Some(rest) = word.strip_suffix("ies").filter(|r| r.len() >= 3) {
        stem = format!("{rest}y");
    } else if word.len() >= 4 && !word.ends_with("ss") {
        stem = word.strip_suffix('s').unwrap_or(word).to_string();
    }
    // At least four letters must remain, so "string" is not "str" + "ing".
    if let Some(rest) = ["ing", "ed"]
        .iter()
        .find_map(|e| stem.strip_suffix(e).filter(|r| r.len() >= 4))
    {
        let mut rest = rest.to_string();
        let mut end = rest.chars().rev();
        let (last, before) = (end.next(), end.next());
        if last == before && !matches!(last, Some('l' | 's' | 'z' | 'e' | 'o')) {
            rest.pop();
        }
        stem = rest;
    }
    if stem.len() > 3 && stem.ends_with('e') {
        stem.pop();
    }
    stem
}

/// Whether the text word is a form of the query term: the same stem, an
/// extension of a term of four letters or more ("auth", "authentication"), or a
/// short extension of its stem ("writ", "writer").
fn is_form_of(word: &str, term: &str) -> bool {
    let (word_stem, term_stem) = (stem(word), stem(term));
    word_stem == term_stem
        || (term.len() >= 4 && word.starts_with(term))
        || (term_stem.len() >= 4
            && word_stem.starts_with(&term_stem)
            && word_stem.len() <= term_stem.len() + 2)
}

/// Whether any word of `text` is a form of any of `terms`.
pub fn mentions_any(text: &str, terms: &[String]) -> bool {
    words(text).any(|w| terms.iter().any(|t| is_form_of(&w, t)))
}

pub struct Document<'a> {
    pub title: &'a str,
    pub body: String,
}

/// BM25 over the given documents, a title word counting three times: the
/// indices of the relevant ones with their scores, best first. Rarer words weigh
/// more, and results far below the best are left out.
pub fn rank(query: &str, documents: &[Document<'_>]) -> Vec<(usize, f64)> {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    let texts: Vec<(Vec<String>, Vec<String>)> = documents
        .iter()
        .map(|d| (words(d.title).collect(), words(&d.body).collect()))
        .collect();
    let total = texts.len() as f64;
    let average = texts.iter().map(|(_, body)| body.len()).sum::<usize>() as f64 / total.max(1.0);
    let mut scores = vec![0.0; texts.len()];
    for term in query_terms(query) {
        let hits = |list: &[String]| list.iter().filter(|w| is_form_of(w, &term)).count() as f64;
        let counts: Vec<f64> = texts.iter().map(|(t, b)| 3.0 * hits(t) + hits(b)).collect();
        let having = counts.iter().filter(|c| **c > 0.0).count() as f64;
        let rarity = (1.0 + (total - having + 0.5) / (having + 0.5)).ln();
        for (index, count) in counts.into_iter().enumerate() {
            let length = texts[index].1.len() as f64 / average.max(1.0);
            scores[index] += rarity * count * (K1 + 1.0) / (count + K1 * (1.0 - B + B * length));
        }
    }
    let best = scores.iter().copied().fold(0.0, f64::max);
    let mut ranked: Vec<(usize, f64)> = scores
        .into_iter()
        .enumerate()
        .filter(|(_, s)| *s > 0.0 && *s >= RELATIVE_CUTOFF * best)
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc<'a>(title: &'a str, body: &str) -> Document<'a> {
        Document { title, body: body.to_string() }
    }

    #[test]
    fn question_words_do_not_make_a_text_relevant() {
        let documents = [
            doc("Pull requests", "How they are read: the commits can be used when there are any."),
            doc("Writing ADR files", "The server never writes ADR files."),
            doc("Freshness", "Evidence is checked."),
        ];
        let ranked = rank("can the agent write ADR files?", &documents);
        assert_eq!(ranked.iter().map(|r| r.0).collect::<Vec<_>>(), [1]);
        assert!(rank("how can they", &documents).is_empty());
    }

    #[test]
    fn word_forms_match_and_a_rare_word_outweighs_a_common_one() {
        let documents = [
            doc("a", "claims claims claims"),
            doc("b", "claims become stale"),
            doc("c", "claims"),
        ];
        assert_eq!(rank("stale claim", &documents)[0].0, 1);
        assert!(mentions_any("writing", &["writes".to_string()]));
    }

    #[test]
    fn common_word_forms_find_each_other() {
        let matches = |query: &str, word: &str| mentions_any(word, &query_terms(query));
        for (query, word) in [
            ("embedding", "embeddings"),
            ("embed", "Embeddings"),
            ("embeddings", "embed"),
            ("auth", "Authentication"),
            ("setting", "settings"),
            ("cache", "caching"),
            ("queries", "query"),
            ("writes", "writing"),
            ("class", "classes"),
        ] {
            assert!(matches(query, word), "{query} should find {word}");
        }
        assert!(!matches("string", "strict"));
    }
}
