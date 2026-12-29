use std::collections::BTreeMap;

fn as_f64(value: usize) -> f64 {
    f64::from(u32::try_from(value).unwrap_or(u32::MAX))
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn bm25(query: &str, pages: &[(usize, &str)]) -> Vec<f64> {
    let mut scores = vec![0.0; pages.len()];
    let query = query.to_lowercase();
    // Count each distinct query term once, in deterministic summation order.
    let mut counts = BTreeMap::new();
    for term in words(&query) {
        counts.entry(term).or_insert_with(|| vec![0.0; pages.len()]);
    }
    if counts.is_empty() || pages.is_empty() {
        return scores;
    }

    let mut lengths = vec![0.0; pages.len()];
    for (i, (_, text)) in pages.iter().enumerate() {
        for word in words(&text.to_lowercase()) {
            lengths[i] += 1.0;
            if let Some(frequencies) = counts.get_mut(word) {
                frequencies[i] += 1.0;
            }
        }
    }

    // Both document frequency and average length use the candidate pages.
    let n = as_f64(pages.len());
    let average = lengths.iter().sum::<f64>() / n;
    if average == 0.0 {
        return scores;
    }
    for frequencies in counts.values() {
        let df = frequencies.iter().filter(|&&tf| tf > 0.0).count();
        let idf = ((n + 1.0) / (as_f64(df) + 0.5)).ln();
        for (i, &tf) in frequencies.iter().enumerate() {
            if tf > 0.0 {
                let norm = 1.2 * (0.25 + 0.75 * lengths[i] / average);
                scores[i] += idf * 2.2 * tf / (tf + norm);
            }
        }
    }
    scores
}

/// Fuse each page's first supporting entity rank (one-based) with its positive
/// BM25 rank. Both stable sorts preserve input page order on ties.
pub(super) fn rank_pages(query: &str, pages: &[(usize, &str)]) -> Vec<(usize, f64)> {
    let reciprocal = |rank| 1.0 / (60.0 + as_f64(rank));
    let mut ranked: Vec<_> = pages
        .iter()
        .enumerate()
        .map(|(i, &(rank, _))| (i, reciprocal(rank)))
        .collect();
    let mut lexical: Vec<_> = bm25(query, pages)
        .into_iter()
        .enumerate()
        .filter(|&(_, score)| score > 0.0)
        .collect();
    lexical.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (rank, (i, _)) in lexical.into_iter().enumerate() {
        ranked[i].1 += reciprocal(rank + 1);
    }
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked
}

#[cfg(test)]
mod tests {
    use super::{bm25, rank_pages};

    #[test]
    fn counts_distinct_query_terms_and_includes_empty_pages_in_statistics() {
        let scores = bm25("Été_ÉTÉ 42", &[(1, "été 42"), (1, "été été"), (2, "")]);
        let common = (4.0_f64 / 2.5).ln();
        let rare = (4.0_f64 / 1.5).ln();
        assert!((scores[0] - (common + rare) * 2.2 / 2.65).abs() < 1e-12);
        assert!((scores[1] - common * 4.4 / 3.65).abs() < 1e-12);
    }

    #[test]
    fn ranks_pages_from_the_same_entity_independently() {
        let result = rank_pages("tax", &[(1, "other"), (1, "tax"), (2, "tax")]);
        assert_eq!(result[0], (1, 2.0 / 61.0));
        assert_eq!(result[1], (2, 2.0 / 62.0));
        assert_eq!(result[2], (0, 1.0 / 61.0));
    }

    #[test]
    fn keeps_native_order_without_lexical_evidence() {
        let expected = vec![(0, 1.0 / 61.0), (1, 1.0 / 61.0), (2, 1.0 / 64.0)];
        for query in ["", "absent"] {
            assert_eq!(rank_pages(query, &[(1, "a"), (1, "b"), (4, "")]), expected);
        }
        assert_eq!(rank_pages("tax", &[(1, ""), (1, ""), (4, "")]), expected);
        assert!(rank_pages("tax", &[]).is_empty());
    }
}
