//! Budgeted selection: which candidates fit into a fixed token budget.
//!
//! [`select`] is a pure function. Candidates below the relevance threshold
//! are dropped; the rest are taken best score first (ties keep the caller's
//! order, which carries its own tie-breaks, e.g. usage at session start)
//! while they fit. A candidate that does not fit is skipped and a smaller one
//! after it may still be taken. If nothing qualifies, nothing is selected,
//! and the header is not paid for.

/// Token estimate used for budgets: `ceil(utf8_bytes / 3)`.
///
/// Claude's tokenizer averages roughly 3.5-4 characters per token on English
/// prose. Counting bytes, not characters, and dividing by 3 overestimates
/// English by ~20-30% and stays on the safe side for text with many non-ASCII
/// letters (Finnish/Turkish letters are 2 bytes) and for CJK (3 bytes, about
/// one token per character). Overestimating means an injection can come in
/// under budget, never over it.
pub fn estimate_tokens(text: &str) -> u32 {
    let bytes = u32::try_from(text.len()).unwrap_or(u32::MAX);
    bytes.div_ceil(3)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub id: i64,
    /// Query relevance, compared against the threshold.
    pub relevance: f64,
    /// Final ranking score (relevance × kind × recency × validity).
    pub score: f64,
    /// The text that would be injected for this candidate.
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    /// Selected (id, tokens), in injection order.
    pub items: Vec<(i64, u32)>,
    /// Header plus items, or 0 when nothing was selected.
    pub total_tokens: u32,
}

/// Choose candidates for a budget. `header_tokens` is paid once, only if at
/// least one candidate is selected.
pub fn select(
    candidates: &[Candidate],
    budget: u32,
    threshold: f64,
    header_tokens: u32,
) -> Selection {
    let mut order: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.relevance >= threshold && c.score > 0.0)
        .collect();
    // Stable: equal scores stay in the order the caller ranked them.
    order.sort_by(|a, b| b.score.total_cmp(&a.score));

    let mut selection = Selection::default();
    let mut used = header_tokens;
    for c in order {
        if selection.items.iter().any(|(id, _)| *id == c.id) {
            continue;
        }
        let cost = estimate_tokens(&c.text);
        if used.saturating_add(cost) <= budget {
            used += cost;
            selection.items.push((c.id, cost));
        }
    }
    if !selection.items.is_empty() {
        selection.total_tokens = used;
    }
    selection
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: i64, relevance: f64, score: f64, len: usize) -> Candidate {
        Candidate {
            id,
            relevance,
            score,
            text: "x".repeat(len),
        }
    }

    #[test]
    fn estimator_is_ceil_bytes_over_three() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 1);
        assert_eq!(estimate_tokens("abc"), 1);
        assert_eq!(estimate_tokens("abcd"), 2);
        // 'ä' is two bytes: four of them are 8 bytes, 3 tokens.
        assert_eq!(estimate_tokens("ääää"), 3);
        // CJK: 3 bytes per character, one token each.
        assert_eq!(estimate_tokens("日本語"), 3);
    }

    #[test]
    fn estimator_overestimates_english_prose() {
        // ~4 chars/token is typical; we must not undercount.
        let text = "Never reuse an invoice number; the series must be continuous.";
        assert!(estimate_tokens(text) as usize >= text.len() / 4);
    }

    #[test]
    fn nothing_relevant_means_nothing_selected_and_no_header_cost() {
        let s = select(&[c(1, 0.5, 9.0, 3)], 1000, 1.0, 50);
        assert_eq!(s, Selection::default());
        assert_eq!(select(&[], 1000, 0.0, 50), Selection::default());
    }

    #[test]
    fn zero_budget_selects_nothing() {
        assert_eq!(
            select(&[c(1, 5.0, 5.0, 3)], 0, 0.0, 0),
            Selection::default()
        );
    }

    #[test]
    fn best_score_first_and_never_over_budget() {
        // costs: 30 bytes = 10 tokens each
        let cands = [c(1, 2.0, 1.0, 30), c(2, 2.0, 3.0, 30), c(3, 2.0, 2.0, 30)];
        let s = select(&cands, 25, 1.0, 5);
        assert_eq!(s.items, vec![(2, 10), (3, 10)]);
        assert_eq!(s.total_tokens, 25);
        assert!(s.total_tokens <= 25);
    }

    #[test]
    fn a_big_candidate_is_skipped_and_a_smaller_one_still_fits() {
        let cands = [c(1, 2.0, 3.0, 300), c(2, 2.0, 2.0, 30)];
        let s = select(&cands, 20, 1.0, 0);
        assert_eq!(s.items, vec![(2, 10)]);
    }

    #[test]
    fn ties_keep_the_callers_order_and_duplicates_are_taken_once() {
        let cands = [c(5, 2.0, 1.0, 3), c(4, 2.0, 1.0, 3), c(5, 2.0, 1.0, 3)];
        let s = select(&cands, 100, 1.0, 0);
        assert_eq!(s.items, vec![(5, 1), (4, 1)]);
    }

    #[test]
    fn header_that_does_not_fit_blocks_everything() {
        let s = select(&[c(1, 2.0, 1.0, 3)], 10, 1.0, 10);
        assert!(s.items.is_empty());
    }
}
