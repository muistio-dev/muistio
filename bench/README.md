# Benchmarks

## LongMemEval_S, retrieval only (2026-12-18)

[LongMemEval](https://github.com/xiaowu0162/LongMemEval) (Wu et al., ICLR 2025, MIT) asks questions about a user's past chat sessions. The S set gives each question about 50 sessions (about 115k tokens). We score retrieval only, at the session level: each session becomes one memory, the question goes through `muistio search`, and the ranked sessions are compared with the labelled evidence sessions. No language model is used. The 30 abstention questions are excluded, as in LongMemEval's own retrieval metrics, which leaves 470 questions.

Reproduce with `bench/longmemeval.py` (instructions at the top of the file; standard library only).

| method | recall_any@5 | recall_all@5 | ndcg_any@5 | recall_any@10 | recall_all@10 | ndcg_any@10 |
|---|---|---|---|---|---|---|
| Muistio search | 0.960 | **0.855** | 0.870 | **0.981** | **0.930** | 0.886 |
| Muistio search before plural matching (2026-12-18) | 0.955 | 0.847 | 0.866 | 0.983 | 0.921 | 0.884 |
| Muistio search, a term counted once (before 2026-12-18) | 0.951 | 0.817 | 0.848 | 0.979 | 0.915 | 0.871 |
| Okapi BM25 (k1 1.5, b 0.75) | **0.968** | 0.834 | **0.883** | **0.981** | 0.904 | **0.897** |
| static dense (blink-multilingual-64M) | 0.923 | 0.764 | 0.784 | 0.953 | 0.857 | 0.809 |
| RRF of Muistio (term counted once) and dense | 0.957 | 0.845 | 0.853 | 0.981 | 0.911 | 0.869 |

recall_all@5 by question type (number of questions in brackets):

| method | knowledge update (72) | multi-session (121) | single-session assistant (56) | single-session preference (30) | single-session user (64) | temporal reasoning (127) |
|---|---|---|---|---|---|---|
| Muistio | 0.944 | 0.777 | 1.000 | 0.733 | 0.969 | 0.787 |
| Muistio, a term counted once (before 2026-12-18) | 0.917 | 0.678 | 1.000 | 0.667 | 0.969 | 0.772 |
| Okapi BM25 | 0.958 | 0.653 | 1.000 | 0.867 | 1.000 | 0.772 |
| static dense | 0.806 | 0.702 | 0.982 | 0.700 | 0.875 | 0.661 |
| RRF | 0.944 | 0.744 | 0.982 | 0.767 | 0.984 | 0.772 |

Muistio search: whole process p50 28 ms, p95 41 ms, with 50 sessions of about 9.5k characters each.

What this says:

- **Counting how often a word occurs matters on long documents.** Until 2026-12-18 Muistio counted a word once per memory, which suits short notes. On whole chat sessions that lost signal: in a one-off run outside the script, Okapi BM25 with the same restriction dropped from 0.832 to 0.772 recall_all@5, and from 0.867 to 0.600 on the preference questions (that run tokenizes slightly differently, hence 0.832, not 0.834). Muistio now orders results with the word counted as often as it occurs (read from the full-text index; the relevance thresholds a hook applies still count it once). That took recall_all@5 from 0.817 to 0.847, level with Okapi and slightly ahead (6 questions of 470), with BM25's usual constants (k1 1.2, b 0.75), not tuned on these questions. Matching a short plural query word to its singular (`dashes` finds `dash`) then took it to 0.855, and recall_all@10 from 0.921 to 0.930. Okapi is still ahead on "at least one evidence session in the top five" (0.968 against 0.960) and on the preference questions (0.867 against 0.733, 4 questions). Reordering can also change which memories fit a hook's token budget, so what a hook injects can change even though its thresholds do not.
- **A static embedding model does not earn its cost.** The dense model alone is the weakest method. Fused with Muistio (reciprocal rank fusion, measured before term counting) it added 2.8 points of recall_all@5 and nothing at ten results; Muistio alone now matches that. It needs a 256 MB model and 0.6 to 1.4 s to load it, many times a hook's whole budget. On the synthetic evaluation set in `eval/synthetic` BM25 alone reaches recall@5 1.000 and fusion lowers it to 0.984. Embeddings are not part of Muistio; this repeats an earlier result with a 241 MB sentence-transformer.
- **Most of the remaining gap on the preference questions comes from how the benchmark builds titles.** It gives each session the first user message as its title, and Muistio weighs title hits three times in its order. Measured before plural matching: with that weight off (`MUISTIO_TITLE_BOOST=1`) the preference questions go from 0.733 to 0.833 and recall_any@5 from 0.955 to 0.960, but recall_all@10 drops from 0.921 to 0.911, and on our own evaluation sets, where titles are written as titles, recall drops clearly. The default stays. Two other suspects were measured and ruled out: matching long words by their first six characters (whole words only: recall_all@5 0.838, preference 0.700, so worse) and dropping request words such as "help" or "use" from queries (keeping them: no change here, and more wrong injections on our own sets).
- LongMemEval is English chat, not coding-agent memory. It is used because it is public, labelled and reproducible.
