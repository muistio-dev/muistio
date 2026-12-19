//! Ranking memories.
//!
//! `score = relevance × kind weight × recency × validity`
//!
//! * **relevance**: BM25 with term frequency taken as 1, summed over the
//!   distinct query terms a memory contains:
//!   `idf × (k1 + 1) / (1 + k1 × (1 - b + b × len / avg_len))`, with
//!   `idf = ln(1 + N / df)`, `k1 = 1.2`, `b = 0.75`, and `len` the memory's
//!   length in characters, a Han character counting 3.5 and a kana 1.5
//!   (`cjk::ranking_len`). A term found in the title or an alias counts at
//!   least `idf` (no length penalty). SQLite FTS5 does the matching
//!   (diacritic folding, prefix matching for terms of 4+ characters), two
//!   lookups per term (any column; title and aliases).
//!
//!   A term longer than [`STEM_CHARS`] is matched by its first
//!   [`STEM_CHARS`] characters, a crude stemmer that helps Finnish and
//!   Turkish, where one word carries many endings (`faturanın`, `laskuja`).
//!   A term that belongs to a [`crate::lexicon`] group also matches the
//!   group's other members, so English, Finnish and Turkish words for the
//!   same concept find each other; the group counts as one term. Our own IDF instead of FTS5's `bm25()` keeps the
//!   number meaningful in tiny databases, where FTS5's IDF clamps to ~0, so a
//!   fixed relevance threshold works from the first memory on. The length
//!   factor stops very long notes from matching every query: a note 20× the
//!   average length scores ~0.11 per body-only term. Roughly: a distinctive
//!   term in an average-length memory is worth 2-7, a term found everywhere 0.7.
//!
//!   This relevance is what the injection thresholds compare. The order of
//!   results uses the same sum with each term counted as often as it occurs
//!   (`tf × (k1 + 1) / (tf + k1 × (…))`, read from the FTS index), so a long
//!   memory that keeps returning to a word ranks above one that mentions it
//!   once; counting once lost that signal on long documents. Counting reads
//!   at most [`TF_BUDGET`] occurrences per query, rarest terms first. A
//!   title or alias hit counts [`TITLE_BOOST`] times in the order.
//! * **kind weight**: rule 1.0, decision 0.85, fact 0.7, event 0.5.
//! * **recency**: `0.5 + 0.5 × 2^(-age_days / 90)`, age since last update.
//!   Old memories lose at most half their score.
//! * **validity**: active 1.0, suspect 0.5; retired memories are never returned.
//!
//! Ties are broken by id (older first), so results are fully deterministic.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use rusqlite::params_from_iter;
use rusqlite::types::Value;

use crate::lexicon;
use crate::model::{Kind, Scope, Status};
use crate::store::{Store, scope_sql};

/// Query terms longer than this are matched by this many leading characters.
/// Chosen on the eval sets: 6 helped the private (mostly Turkish) set and
/// changed nothing on the synthetic one; 5 cost precision, 7 gained less.
pub const STEM_CHARS: usize = 6;

/// Most distinct terms taken from a query; long prompts are cut here.
pub const MAX_TERMS: usize = 24;

/// How much more a query concept found in a memory's title or an alias
/// counts **for ranking** than the same concept in the body. The note's own
/// name says what it is about; a body mentions many things. Chosen on the
/// eval sets: 2 to 4 helped a real note store a lot and left the synthetic
/// set unchanged; 3 takes most of the gain. The relevance that the
/// injection threshold compares is not boosted, so a title hit is ordered
/// first but is not let in more easily. `MUISTIO_TITLE_BOOST` overrides it.
pub const TITLE_BOOST: f64 = 3.0;

fn title_boost() -> f64 {
    std::env::var("MUISTIO_TITLE_BOOST")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(TITLE_BOOST)
}

/// BM25 saturation and length-normalization constants (the usual values).
pub const BM25_K1: f64 = 1.2;
pub const BM25_B: f64 = 0.75;

/// BM25 term-frequency part with tf = 1: 1.0 for an average-length memory,
/// above 1 for shorter ones, toward 0 for much longer ones.
pub fn length_factor(len: f64, avg_len: f64) -> f64 {
    tf_factor(1.0, len, avg_len)
}

/// BM25 term-frequency part for a term found `tf` times: saturates toward
/// `k1 + 1`, so repetition helps a long memory more than a short one.
pub fn tf_factor(tf: f64, len: f64, avg_len: f64) -> f64 {
    let ratio = if avg_len > 0.0 { len / avg_len } else { 1.0 };
    tf * (BM25_K1 + 1.0) / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * ratio))
}

/// Whether ordering counts how often a term occurs (default). With
/// `MUISTIO_TF=off` it counts a term once per memory, as relevance does.
pub fn tf_enabled() -> bool {
    !matches!(
        std::env::var("MUISTIO_TF").as_deref(),
        Ok("off" | "0" | "false")
    )
}

/// Most occurrences, summed over a query's terms, that ordering reads to
/// count terms. Reading costs about 0.4 ms per 1,000 occurrences, so this
/// keeps the count to a few milliseconds in a large store. Terms are counted
/// rarest first: a rare term says the most about a memory and costs the
/// least. A term past the budget is counted once, as relevance counts it.
/// A store of a few hundred notes never reaches it.
pub const TF_BUDGET: u64 = 10_000;

const VOCAB_TABLES: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS temp.memory_vocab \
     USING fts5vocab(main, memory_fts, instance); \
     CREATE VIRTUAL TABLE IF NOT EXISTS temp.memory_vocab_rows \
     USING fts5vocab(main, memory_fts, row); \
     CREATE VIRTUAL TABLE IF NOT EXISTS temp.muistio_fold \
     USING fts5(x, tokenize='unicode61 remove_diacritics 2'); \
     CREATE VIRTUAL TABLE IF NOT EXISTS temp.muistio_fold_terms \
     USING fts5vocab(temp, muistio_fold, row);";

/// A word as the index spells it, folded by SQLite's own tokenizer (the
/// one `memory_fts` uses): written to a scratch full-text table in the
/// temporary schema and read back. Lookups in the index must spell words
/// exactly as it does, in every script. Atoms are folded by
/// [`lexicon::fold_fts`] already, which copies SQLite's table for Latin,
/// Greek and Cyrillic, and Chinese and Japanese letters fold to themselves:
/// those are returned as they are, without the round trip (a test holds
/// the two in step). A word the tokenizer would split is returned as it
/// is.
fn index_spelling(conn: &rusqlite::Connection, word: &str) -> Result<String> {
    let folded_already = word.chars().all(|c| {
        c.is_ascii()
            || matches!(c as u32, 0xC0..=0x2FF | 0x370..=0x52F | 0x1E00..=0x1EFF)
            || crate::cjk::is_cjk(c)
    });
    if folded_already {
        return Ok(word.to_string());
    }
    sqlite_spelling(conn, word)
}

/// A word as SQLite's tokenizer spells it, always asking SQLite.
fn sqlite_spelling(conn: &rusqlite::Connection, word: &str) -> Result<String> {
    conn.prepare_cached("DELETE FROM temp.muistio_fold")?
        .execute([])?;
    conn.prepare_cached("INSERT INTO temp.muistio_fold(x) VALUES (?1)")?
        .execute([word])?;
    let terms: Vec<String> = conn
        .prepare_cached("SELECT term FROM temp.muistio_fold_terms")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(match terms.as_slice() {
        [one] => one.clone(),
        _ => word.to_string(),
    })
}

/// A prefix atom matches every token that starts with it: the tokens from
/// the atom up to (not including) the atom followed by the highest code
/// point.
fn vocab_filter(atom: &Atom) -> &'static str {
    if atom.exact {
        "term = ?1"
    } else {
        "term >= ?1 AND term < ?1 || char(1114111)"
    }
}

/// How many times the atoms occur in the whole store: one index lookup per
/// distinct indexed word, not per occurrence.
pub fn occurrences(store: &Store, atoms: &[Atom]) -> Result<u64> {
    Ok(atom_occurrences(store, atoms, &HashMap::new())?
        .iter()
        .sum())
}

/// Occurrences of atoms read already in this search ([`index_compounds`]
/// reads them while it looks for compounds), so no atom is looked up twice.
pub type Known = HashMap<Atom, u64>;

/// [`occurrences`] of each atom.
fn atom_occurrences(store: &Store, atoms: &[Atom], known: &Known) -> Result<Vec<u64>> {
    let conn = store.connection();
    conn.execute_batch(VOCAB_TABLES)?;
    let mut out = Vec::with_capacity(atoms.len());
    for atom in atoms {
        if let Some(&n) = known.get(atom) {
            out.push(n);
            continue;
        }
        let sql = format!(
            "SELECT coalesce(sum(cnt), 0) FROM temp.memory_vocab_rows WHERE {}",
            vocab_filter(atom)
        );
        let text = index_spelling(conn, &atom.text)?;
        out.push(
            conn.prepare_cached(&sql)?
                .query_row([&text], |r| r.get::<_, i64>(0))? as u64,
        );
    }
    Ok(out)
}

/// Term counts for each concept of a query, within `budget` occurrences,
/// rarest concept first ([`TF_BUDGET`]). A concept past the budget gets no
/// counts, which ordering takes as once.
pub fn budgeted_counts(
    store: &Store,
    concepts: &[&[Atom]],
    budget: u64,
    known: &Known,
) -> Result<Vec<HashMap<i64, u32>>> {
    // Only the atoms that occur at all are counted: a lexicon group has a
    // word in every language, most of them absent from any one store, and
    // each count is an index lookup.
    let mut cost = Vec::with_capacity(concepts.len());
    for (i, atoms) in concepts.iter().enumerate() {
        let each = atom_occurrences(store, atoms, known)?;
        let present: Vec<Atom> = atoms
            .iter()
            .zip(&each)
            .filter(|(_, n)| **n > 0)
            .map(|(a, _)| a.clone())
            .collect();
        cost.push((each.iter().sum::<u64>(), i, present));
    }
    cost.sort();
    let mut counts = vec![HashMap::new(); concepts.len()];
    let mut spent = 0;
    for (occ, i, present) in cost {
        if spent + occ > budget {
            break;
        }
        spent += occ;
        counts[i] = term_counts(store, &present)?;
    }
    Ok(counts)
}

/// How often each memory contains a word the atoms match, in any column,
/// read from the full-text index itself (an `fts5vocab` instance table), so
/// it counts exactly the tokens that `MATCH` matched and no text is read or
/// folded. The tables are temporary ones: nothing is added to the database.
pub fn term_counts(store: &Store, atoms: &[Atom]) -> Result<HashMap<i64, u32>> {
    let conn = store.connection();
    conn.execute_batch(VOCAB_TABLES)?;
    let mut counts: HashMap<i64, u32> = HashMap::new();
    for atom in atoms {
        let sql = format!(
            "SELECT doc, count(*) FROM temp.memory_vocab WHERE {} GROUP BY doc",
            vocab_filter(atom)
        );
        let text = index_spelling(conn, &atom.text)?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query([&text])?;
        while let Some(r) = rows.next()? {
            *counts.entry(r.get(0)?).or_default() += r.get::<_, u32>(1)?;
        }
    }
    Ok(counts)
}

/// Half-life of the recency factor, in days.
pub const RECENCY_HALF_LIFE_DAYS: f64 = 90.0;

const STOPWORDS: &[&str] = &[
    // English
    "about",
    "after",
    "again",
    "all",
    "also",
    "and",
    "any",
    "are",
    "because",
    "been",
    "before",
    "being",
    "both",
    "but",
    "can",
    "could",
    "did",
    "does",
    "doing",
    "each",
    "few",
    "for",
    "from",
    "had",
    "has",
    "have",
    "her",
    "here",
    "him",
    "his",
    "how",
    "into",
    "its",
    "just",
    "let",
    "like",
    "may",
    "might",
    "more",
    "most",
    "must",
    "not",
    "now",
    "only",
    "other",
    "our",
    "out",
    "over",
    "own",
    "please",
    "same",
    "she",
    "should",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "them",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "too",
    "under",
    "very",
    "was",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
    "yours", // Turkish
    "ama",
    "bana",
    "bir",
    "bunu",
    "daha",
    "değil",
    "gibi",
    "hem",
    "için",
    "ile",
    "kadar",
    "nasıl",
    "neden",
    "olan",
    "olarak",
    "sonra",
    "şimdi",
    "şunu",
    "var",
    "veya",
    "yani",
    "yok",
    // Finnish
    "ei",
    "että",
    "joka",
    "kun",
    "mutta",
    "niin",
    "oli",
    "ole",
    "tai",
    "tämä",
    "vain",
    // German
    "aber",
    "alle",
    "als",
    "auch",
    "auf",
    "aus",
    "bei",
    "bis",
    "das",
    "dass",
    "dem",
    "den",
    "der",
    "des",
    "die",
    "dies",
    "diese",
    "dieser",
    "doch",
    "durch",
    "ein",
    "eine",
    "einem",
    "einen",
    "einer",
    "für",
    "hat",
    "ich",
    "ihr",
    "ist",
    "kann",
    "mit",
    "nach",
    "nicht",
    "noch",
    "nur",
    "oder",
    "sich",
    "sie",
    "sind",
    "soll",
    "über",
    "und",
    "uns",
    "unter",
    "vom",
    "von",
    "vor",
    "was",
    "wenn",
    "wie",
    "wir",
    "wird",
    "zum",
    "zur",
    // French
    "les",
    "des",
    "une",
    "est",
    "pour",
    "dans",
    "par",
    "sur",
    "pas",
    "que",
    "qui",
    "avec",
    "ses",
    "aux",
    "mais",
    "nous",
    "vous",
    "ils",
    "elle",
    "elles",
    "cette",
    "ces",
    "sont",
    "été",
    "être",
    "comme",
    "plus",
    "tout",
    "tous",
    "leur",
    "quel",
    "quelle",
    "quand",
    "comment",
    "pourquoi",
    "faut",
    "peut",
    // Spanish (not "para", "son": Turkish words)
    "los",
    "las",
    "del",
    "una",
    "uno",
    "por",
    "con",
    "que",
    "como",
    "pero",
    "más",
    "este",
    "esta",
    "estos",
    "esto",
    "ese",
    "esa",
    "hay",
    "sus",
    "nos",
    "fue",
    "ser",
    "está",
    "están",
    "cuando",
    "donde",
    "porque",
    "cómo",
    "qué",
    "cual",
    "cuál",
    "todo",
    "todos",
    "muy",
    "sin",
    "sobre",
    "entre",
    "también",
    // Portuguese
    "não",
    "com",
    "dos",
    "das",
    "nas",
    "mas",
    "mais",
    "isso",
    "isto",
    "esse",
    "essa",
    "ele",
    "ela",
    "eles",
    "elas",
    "são",
    "foi",
    "tem",
    "quando",
    "onde",
    "qual",
    "sem",
    "pelo",
    "pela",
    // Italian
    "che",
    "non",
    "per",
    "della",
    "dei",
    "delle",
    "gli",
    "sono",
    "anche",
    "questo",
    "questa",
    "quello",
    "quella",
    "nel",
    "nella",
    "alla",
    "dal",
    "dalla",
    "più",
    "perché",
    "dove",
    "cosa",
    "essere",
    "stato",
    "tutto",
    "molto",
    "sul",
    "sulla",
    // Russian
    "что",
    "как",
    "это",
    "для",
    "или",
    "так",
    "все",
    "его",
    "она",
    "они",
    "был",
    "была",
    "было",
    "быть",
    "есть",
    "если",
    "уже",
    "только",
    "чтобы",
    "при",
    "про",
    "над",
    "под",
    "нет",
    "мне",
    "меня",
    "вот",
    "тоже",
    "где",
    "когда",
    "почему",
    "какой",
    "какие",
    "этот",
    "эта",
    "эти",
    "там",
    "тут",
    "можно",
    // Chinese (character pairs, see `cjk`)
    "什么",
    "怎么",
    "如何",
    "我们",
    "你们",
    "他们",
    "这个",
    "那个",
    "一个",
    "可以",
    "是否",
    "没有",
    "因为",
    "所以",
    "但是",
    "如果",
    "已经",
    "还是",
    "就是",
    "不是",
    "这些",
    "那些",
    "一些",
    "请问",
    "一下",
    "时候",
    // Japanese (character pairs)
    "これ",
    "それ",
    "あれ",
    "この",
    "その",
    "あの",
    "こと",
    "もの",
    "する",
    "して",
    "した",
    "ます",
    "です",
    "ない",
    "ある",
    "いる",
    "てい",
    "から",
    "まで",
    "など",
    "ので",
    "ため",
    "よう",
    "どう",
    "どの",
    "どこ",
    "いつ",
    "なぜ",
];

/// Words of a request that say what to do or how the user feels, not what
/// about: "fix", "thanks", "düzelt", "kiitos". Notes are full of them, so a
/// prompt made of them alone would match notes by chance. Dropped from
/// queries only; notes are indexed as written. Compared folded.
const CHAT_WORDS: &[&str] = &[
    // English
    "add",
    "check",
    "continue",
    "explain",
    "fix",
    "go",
    "great",
    "help",
    "look",
    "make",
    "nice",
    "now",
    "okay",
    "ok",
    "start",
    "thanks",
    "thank",
    "try",
    "write", // Turkish
    "bak",
    "bakalım",
    "bakar",
    "başla",
    "devam",
    "ekle",
    "ekleyelim",
    "eklemesini",
    "eklemeyi",
    "evet",
    "gereksiz",
    "güzel",
    "hadi",
    "hayır",
    "lütfen",
    "olmuş",
    "olsun",
    "sağol",
    "tamam",
    "teşekkürler",
    "teşekkür",
    "yap",
    "yapalım",
    "yapar",
    "düzelt",
    "düzeltelim",
    "düzeltir",
    "düzeltin",
    "düzeltmesini", // Finnish
    "hyvä",
    "jatka",
    "kiitos",
    "korjaa",
    "lisää",
    "selvä",
    "tee",
    // Generic verb forms ("how is it done", "may I use") that say nothing
    // about the topic.
    "use",
    "handle",
    "apply",
    "yapılır",
    "yapılmalı",
    "yapmak",
    "yaparım",
    "yapabilir",
    "kullanabilir",
    "kullanayım",
    "kullanmalı",
    "kullanılır",
    "olmalı",
    "nedir",
    "neler",
    "edilir",
    "etmeli",
    "etmeliyim",
    "miyim",
    "mıyım",
    "dikkat",
    // German
    "bitte",
    "danke",
    "mach",
    "mache",
    "füge",
    "hinzu",
    "prüfe",
    "erkläre",
    "weiter",
    "korrigiere",
    "behebe",
    "schreibe",
    "hilf",
    // French
    "merci",
    "corrige",
    "ajoute",
    "vérifie",
    "explique",
    "fais",
    "aide",
    "écris",
    "regarde",
    "essaie",
    "commence",
    // Spanish
    "gracias",
    "añade",
    "agrega",
    "revisa",
    "explica",
    "continúa",
    "haz",
    "ayuda",
    "escribe",
    "mira",
    "prueba",
    "empieza",
    "favor",
    // Portuguese
    "obrigado",
    "obrigada",
    "corrija",
    "adicione",
    "verifique",
    "faça",
    "ajude",
    "escreva",
    "olhe",
    "tente",
    "comece",
    // Italian
    "grazie",
    "correggi",
    "aggiungi",
    "controlla",
    "spiega",
    "fai",
    "aiuta",
    "scrivi",
    "guarda",
    "prova",
    "inizia",
    "favore",
    // Russian
    "спасибо",
    "исправь",
    "добавь",
    "проверь",
    "объясни",
    "продолжай",
    "продолжи",
    "сделай",
    "помоги",
    "напиши",
    "посмотри",
    "попробуй",
    "начни",
    "пожалуйста",
    // Chinese (character pairs)
    "谢谢",
    "修复",
    "添加",
    "检查",
    "解释",
    "继续",
    "帮我",
    "看看",
    "试试",
    "开始",
    // Japanese (character pairs)
    "修正",
    "追加",
    "確認",
    "説明",
    "続け",
    "お願",
    "願い",
    "くだ",
    "ださ",
    "さい",
];

/// Whether a lowercase query word is one of [`CHAT_WORDS`].
pub fn is_chat_word(word: &str) -> bool {
    static FOLDED: std::sync::OnceLock<BTreeSet<String>> = std::sync::OnceLock::new();
    FOLDED
        .get_or_init(|| CHAT_WORDS.iter().map(|c| lexicon::fold(c)).collect())
        .contains(&lexicon::fold(word))
}

/// Distinct [`CHAT_WORDS`] in a text.
pub fn chat_word_count(text: &str) -> u32 {
    let mut seen = BTreeSet::new();
    let words = text
        .split(|c: char| !c.is_alphanumeric())
        .flat_map(crate::cjk::query_words);
    for word in words {
        let w = word.to_lowercase();
        if is_chat_word(&w) {
            seen.insert(lexicon::fold(&w));
        }
    }
    seen.len() as u32
}

/// Whether a folded (and possibly stemmed) word is a stopword.
pub fn is_stopword(word: &str) -> bool {
    // Folded once: `doctor` asks for every word of every note, and folding
    // the whole list per call took minutes on a store of 6,000 notes.
    static FOLDED: std::sync::LazyLock<HashSet<String>> = std::sync::LazyLock::new(|| {
        STOPWORDS
            .iter()
            .flat_map(|s| {
                let f = lexicon::fold(s);
                let stem: String = f.chars().take(STEM_CHARS).collect();
                [f, stem]
            })
            .collect()
    });
    FOLDED.contains(word)
}

/// Split text into distinct lowercase search terms, in first-seen order.
/// Words shorter than 3 characters are dropped unless they contain a digit;
/// Chinese and Japanese text becomes pairs of characters ([`crate::cjk`]),
/// which are kept.
pub fn terms(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let words = text.split(|c: char| !c.is_alphanumeric()).flat_map(|w| {
        crate::cjk::query_words_except(
            w,
            |pair| STOPWORDS.contains(&pair) || is_chat_word(pair),
            lexicon::cjk_words(),
        )
    });
    for word in words {
        let w = word.to_lowercase();
        let len = w.chars().count();
        let has_digit = w.chars().any(|c| c.is_ascii_digit());
        let pair = w.chars().any(crate::cjk::is_cjk);
        if (len < 3 && !pair && !(has_digit && len >= 2)) || len > 64 {
            continue;
        }
        if STOPWORDS.contains(&w.as_str()) || is_chat_word(&w) || !seen.insert(w.clone()) {
            continue;
        }
        out.push(w);
        if out.len() == MAX_TERMS {
            break;
        }
    }
    out
}

/// Whether cross-language expansion is on (default). `MUISTIO_LEXICON=off`
/// turns it off.
pub fn lexicon_enabled() -> bool {
    !matches!(
        std::env::var("MUISTIO_LEXICON").as_deref(),
        Ok("off" | "0" | "false")
    )
}

/// One word a query term matches: folded text, and whether only the whole
/// word matches (else any word starting with it).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Atom {
    pub text: String,
    pub exact: bool,
}

impl Atom {
    /// Words shorter than 4 characters match whole only; longer ones match
    /// as a prefix. A query word (`stem`) is cut to [`STEM_CHARS`] first;
    /// lexicon members are stems already.
    fn new(word: &str, exact: bool, stem: bool) -> Self {
        let folded = lexicon::fold_fts(word).replace('"', "");
        // Chinese and Japanese words are matched whole: the index holds
        // their pairs, and a prefix of a pair means nothing.
        let exact = exact || folded.chars().count() < 4 || folded.chars().any(crate::cjk::is_cjk);
        let text = if exact || !stem {
            folded
        } else {
            folded.chars().take(STEM_CHARS).collect()
        };
        Self { text, exact }
    }

    fn fts(&self) -> String {
        if self.text.chars().any(crate::cjk::is_cjk) {
            // `数据库` is indexed as `数据 据库`: search that phrase.
            format!("\"{}\"", crate::cjk::index_text(&self.text).trim())
        } else if self.exact {
            format!("\"{}\"", self.text)
        } else {
            format!("\"{}\"*", self.text)
        }
    }

    /// Whether a folded word is matched, as FTS5 would match it.
    pub fn matches(&self, word: &str) -> bool {
        if self.exact {
            word == self.text
        } else {
            word.starts_with(&self.text)
        }
    }
}

/// The English singular of a short plural query word, matched whole:
/// `dashes` also finds `dash`, `logs` finds `log`, `categories` finds
/// `category`. Only words that are not cut to [`STEM_CHARS`] need it; a
/// longer one is matched by its stem already (`invoices` -> `invoic*`), and
/// a singular query already finds the plural as a prefix. Whole word, never
/// a prefix: `dash*` would find `dashboard`. Words ending in `ss` (`class`)
/// and singulars under 3 characters are left alone.
pub fn singular(folded: &str) -> Option<String> {
    let n = folded.chars().count();
    if !(4..=STEM_CHARS).contains(&n) || !folded.ends_with('s') || folded.ends_with("ss") {
        return None;
    }
    let one = if let Some(stem) = folded.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = folded
        .strip_suffix("es")
        .filter(|s| ["s", "x", "z", "ch", "sh"].iter().any(|e| s.ends_with(e)))
    {
        stem.to_string()
    } else {
        folded[..folded.len() - 1].to_string()
    };
    (one.chars().count() >= 3).then_some(one)
}

/// What a query term matches: itself (stemmed), plus every member of its
/// lexicon groups. Sorted and deduplicated, so equal terms compare equal.
pub fn term_atoms(term: &str, groups: &[usize]) -> Vec<Atom> {
    let mut atoms = vec![Atom::new(term, false, true)];
    if let Some(one) = singular(&lexicon::fold_fts(term)) {
        atoms.push(Atom::new(&one, true, false));
    }
    for m in lexicon::members(groups) {
        atoms.push(Atom::new(m.text, m.exact, false));
    }
    atoms.sort();
    atoms.dedup();
    // A prefix atom already covers longer ones that start with it.
    let prefixes: Vec<String> = atoms
        .iter()
        .filter(|a| !a.exact)
        .map(|a| a.text.clone())
        .collect();
    atoms.retain(|a| {
        !prefixes
            .iter()
            .any(|p| a.text.starts_with(p) && *p != a.text)
    });
    atoms
}

/// The FTS5 expression for a set of atoms.
pub fn fts_pattern(atoms: &[Atom]) -> String {
    let parts: Vec<String> = atoms.iter().map(Atom::fts).collect();
    if parts.len() == 1 {
        parts[0].clone()
    } else {
        format!("({})", parts.join(" OR "))
    }
}

/// Folded words of a text, split as FTS5's tokenizer splits them.
pub fn folded_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(lexicon::fold_fts)
        .collect()
}

/// Recency factor for a memory last updated `age_days` ago.
pub fn recency(age_days: f64) -> f64 {
    0.5 + 0.5 * (-age_days.max(0.0) / RECENCY_HALF_LIFE_DAYS).exp2()
}

pub fn score(relevance: f64, kind: Kind, status: Status, age_days: f64) -> f64 {
    relevance * kind.weight() * recency(age_days) * status.weight()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ranked {
    pub id: i64,
    pub kind: Kind,
    pub status: Status,
    pub relevance: f64,
    pub score: f64,
    /// Distinct query concepts this memory matched (a lexicon group or a
    /// stemmed word counts once). 0 when ranked without a query.
    pub matched: u32,
    /// Of those, how many hit the memory's title or an alias.
    pub matched_in_title: u32,
    /// Distinct concepts in the query, matched or not. 0 when ranked
    /// without a query.
    pub query_concepts: u32,
}

fn sort(ranked: &mut [Ranked]) {
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
}

type Meta = (Kind, Status, f64, f64);

/// Kind, status, age in days and length in characters of the given memories.
fn meta(store: &Store, ids: &[i64], now: f64) -> Result<BTreeMap<i64, Meta>> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT id, kind, status, ?1 - julianday(coalesce(updated_at, created_at)), size \
         FROM memory INDEXED BY memory_hot WHERE id IN ({list})"
    );
    let mut stmt = store.connection().prepare(&sql)?;
    let rows = stmt.query_map([now], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, f64>(4)?),
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Searchable memories in `scope` whose FTS row matches `pattern`, with the
/// metadata of those not in `known` yet, and which of them match it in the
/// title or aliases. The title check is a second FTS query restricted to
/// those columns: the tokenizer decides, as it does for the match itself,
/// and no title text is read or folded per matching row (that cost grew
/// with every row a common word matched).
fn matching(
    store: &Store,
    pattern: &str,
    scope: &Scope,
    now: f64,
    known: &mut HashMap<i64, Meta>,
) -> Result<(Vec<i64>, HashSet<i64>)> {
    let mut params = vec![Value::Text(pattern.to_string()), Value::Real(now)];
    let sql = format!(
        "SELECT m.id, m.kind, m.status, ?2 - julianday(coalesce(m.updated_at, m.created_at)), \
         m.size \
         FROM memory_fts JOIN memory m INDEXED BY memory_hot ON m.id = memory_fts.rowid \
         WHERE memory_fts MATCH ?1 AND m.status != 'retired'{}",
        scope_sql(scope, &mut params)
    );
    let mut stmt = store.connection().prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut ids = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        if let Entry::Vacant(slot) = known.entry(id) {
            slot.insert((r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, f64>(4)?));
        }
        ids.push(id);
    }
    let mut in_title = HashSet::new();
    if !ids.is_empty() {
        let mut stmt = store
            .connection()
            .prepare_cached("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?1")?;
        let mut rows = stmt.query([format!("{{title aliases}} : {pattern}")])?;
        while let Some(r) = rows.next()? {
            in_title.insert(r.get::<_, i64>(0)?);
        }
    }
    Ok((ids, in_title))
}

/// Most index words tried as compounds under one stem. The index is read
/// in word order, so under a wide prefix in a store of code identifiers
/// (`config*`) words past the cap are not tried; a compound there is simply
/// not found, as before. The cap is per stem, not per query, and there is
/// no time limit: which notes match depends neither on the order of the
/// query's words nor on how busy the machine is.
pub const COMPOUND_SCAN_ROWS: usize = 64;

/// Separate words also find a closed compound in the index: for "database
/// migration", the indexed word `datenbankmigrationen` is matched by the
/// database concept (`datenb*`) only, as the index holds it whole. When a
/// query names two or more lexicon concepts, the indexed words that start
/// with one concept's stem are read as compounds ([`lexicon::split_compound`]),
/// and a word whose head names that concept and whose tail names another
/// concept of the query joins the other concept as a whole word. The index
/// itself does not change: it holds the text as written.
///
/// Each stem's words are read once, with their counts: ordering needs the
/// same counts later ([`budgeted_counts`]), so the scan reads little that
/// would not be read anyway. Returns the counts it read.
fn index_compounds(store: &Store, concepts: &mut [(Vec<usize>, Vec<Atom>)]) -> Result<Known> {
    let mut known = Known::new();
    let named: Vec<usize> = (0..concepts.len())
        .filter(|&i| !concepts[i].0.is_empty())
        .collect();
    if named.len() < 2 {
        return Ok(known);
    }
    let stems: Vec<Vec<Atom>> = concepts
        .iter()
        .map(|(_, atoms)| {
            atoms
                .iter()
                .filter(|a| !a.exact && a.text.chars().count() >= 4)
                .cloned()
                .collect()
        })
        .collect();
    let conn = store.connection();
    conn.execute_batch(VOCAB_TABLES)?;
    let mut found: Vec<(usize, String)> = Vec::new();
    let mut stmt = conn.prepare_cached(
        "SELECT term, cnt FROM temp.memory_vocab_rows \
         WHERE term >= ?1 AND term < ?1 || char(1114111)",
    )?;
    for &a in &named {
        for stem in &stems[a] {
            let prefix = index_spelling(conn, &stem.text)?;
            let mut rows = stmt.query([&prefix])?;
            let mut total = 0;
            let mut checked = 0;
            while let Some(r) = rows.next()? {
                total += r.get::<_, i64>(1)? as u64;
                if checked == COMPOUND_SCAN_ROWS {
                    continue;
                }
                checked += 1;
                let word: String = r.get(0)?;
                // What follows the stem must hold another concept's stem,
                // 4 letters or more: a cheap test before reading it whole.
                let Some(rest) = word.get(prefix.len()..).filter(|r| r.chars().count() >= 4) else {
                    continue;
                };
                for &b in named.iter().filter(|&&b| b != a) {
                    // A word one of b's own prefixes covers is matched
                    // already; adding it would count it twice.
                    if found.iter().any(|(fb, w)| *fb == b && *w == word)
                        || stems[b].iter().any(|s| word.starts_with(s.text.as_str()))
                        || !stems[b].iter().any(|s| rest.contains(s.text.as_str()))
                    {
                        continue;
                    }
                    let Some((head, tail)) = lexicon::split_compound(&word) else {
                        continue;
                    };
                    let shares = |part: &str, i: usize| {
                        lexicon::groups_of(part)
                            .iter()
                            .any(|g| concepts[i].0.contains(g))
                    };
                    if shares(&head, a) && shares(&tail, b) {
                        found.push((b, word.clone()));
                    }
                }
            }
            known.insert(stem.clone(), total);
        }
    }
    for (b, word) in found {
        let atoms = &mut concepts[b].1;
        atoms.push(Atom {
            text: word,
            exact: true,
        });
        atoms.sort();
        atoms.dedup();
    }
    Ok(known)
}

/// The fewest memories IDF assumes a store holds (see [`search`]).
pub const MIN_CORPUS: f64 = 30.0;

/// Rank memories in `scope` against free text. Returns at most `limit`
/// memories with relevance > 0, best first.
pub fn search(
    store: &Store,
    text: &str,
    scope: &Scope,
    now: f64,
    limit: usize,
) -> Result<Vec<Ranked>> {
    let terms = terms(text);
    if terms.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let (n, avg_len) = store.searchable_stats(scope)?;
    // IDF reads a small store as one of at least `MIN_CORPUS` memories. In a
    // store of five, a word only one note has is as telling as in a store of
    // five hundred, but ln(1 + 5/1) is far below the prompt threshold, so a
    // new user's notes would almost never be injected.
    let n = (n as f64).max(MIN_CORPUS);
    let expand = lexicon_enabled();
    // Per distinct term: what it matches, and the memories matching it. One
    // FTS query per term; title and alias hits are checked here, on the
    // short title text, instead of with a second query.
    let mut hits: Vec<(Vec<Atom>, Vec<i64>, HashSet<i64>)> = Vec::new();
    let mut seen_groups: BTreeSet<Vec<usize>> = BTreeSet::new();
    let mut seen_atoms: BTreeSet<Vec<Atom>> = BTreeSet::new();
    let mut meta: HashMap<i64, Meta> = HashMap::new();
    // Chat words are not searched but still make the request longer: in
    // "explain this regex" one matched word is half the request, not all.
    let mut query_concepts = chat_word_count(text);
    // A closed compound of two lexicon words also asks for its tail as a
    // concept of its own: "Datenbankmigration" is about databases and about
    // migrations. The compound itself, as a prefix, is one of the tail's
    // atoms, so a note written with the same compound matches both.
    // Keyed by the tail's groups, so the atom joins that concept whichever
    // word names it first ("Migration ... Datenbankmigration").
    let mut work: Vec<String> = terms.clone();
    let mut compounds: HashMap<Vec<usize>, Vec<Atom>> = HashMap::new();
    if expand {
        for term in &terms {
            if let Some((_, tail)) = lexicon::split_compound(term) {
                compounds
                    .entry(lexicon::groups_of(&tail))
                    .or_default()
                    .push(Atom::new(term, false, false));
                work.push(tail);
            }
        }
    }
    let mut concepts: Vec<(Vec<usize>, Vec<Atom>)> = Vec::new();
    let mut known = Known::new();
    for term in &work {
        let groups = if expand {
            lexicon::groups_of(term)
        } else {
            Vec::new()
        };
        // "invoice lasku" is one concept, not two.
        if !groups.is_empty() && !seen_groups.insert(groups.clone()) {
            continue;
        }
        let mut atoms = term_atoms(term, &groups);
        if let Some(whole) = compounds.get(&groups).filter(|_| !groups.is_empty()) {
            atoms.extend(whole.iter().cloned());
            atoms.sort();
            atoms.dedup();
        }
        // "invoices invoiced" stem to the same atoms: count them once.
        if !seen_atoms.insert(atoms.clone()) {
            continue;
        }
        query_concepts += 1;
        concepts.push((groups, atoms));
    }
    if expand {
        known = index_compounds(store, &mut concepts)?;
    }
    for (_, atoms) in concepts {
        let (all, in_title) = matching(store, &fts_pattern(&atoms), scope, now, &mut meta)?;
        if !all.is_empty() {
            hits.push((atoms, all, in_title));
        }
    }
    let mut relevance: BTreeMap<i64, f64> = BTreeMap::new();
    // What orders the results: relevance with each term counted as often as
    // it occurs, and a title or alias hit counted `title_boost` times. The
    // injection thresholds compare `relevance`, which counts a term once.
    let mut order: HashMap<i64, f64> = HashMap::new();
    let title_boost = title_boost();
    let tf_counts = if tf_enabled() {
        let concepts: Vec<&[Atom]> = hits.iter().map(|(a, _, _)| a.as_slice()).collect();
        budgeted_counts(store, &concepts, TF_BUDGET, &known)?
    } else {
        vec![HashMap::new(); hits.len()]
    };
    let mut matched: HashMap<i64, u32> = HashMap::new();
    let mut matched_in_title: HashMap<i64, u32> = HashMap::new();
    for ((_, all, titled), counts) in hits.iter().zip(&tf_counts) {
        let idf = (1.0 + n / all.len() as f64).ln();
        for id in all {
            let Some((_, _, _, len)) = meta.get(id) else {
                continue;
            };
            let lf = length_factor(*len, avg_len);
            let tf = f64::from(counts.get(id).copied().unwrap_or(1).max(1));
            let tff = tf_factor(tf, *len, avg_len);
            let in_title = titled.contains(id);
            let (weight, ordered) = if in_title {
                (lf.max(1.0), tff.max(1.0) * title_boost)
            } else {
                (lf, tff)
            };
            *relevance.entry(*id).or_default() += idf * weight;
            *order.entry(*id).or_default() += idf * ordered;
            *matched.entry(*id).or_default() += 1;
            if in_title {
                *matched_in_title.entry(*id).or_default() += 1;
            }
        }
    }
    let mut ranked: Vec<Ranked> = relevance
        .into_iter()
        .filter_map(|(id, rel)| {
            let (kind, status, age, _) = *meta.get(&id)?;
            Some(Ranked {
                id,
                kind,
                status,
                relevance: rel,
                score: score(order.get(&id).copied().unwrap_or(rel), kind, status, age),
                matched: matched.get(&id).copied().unwrap_or(0),
                matched_in_title: matched_in_title.get(&id).copied().unwrap_or(0),
                query_concepts,
            })
        })
        .collect();
    sort(&mut ranked);
    ranked.truncate(limit);
    Ok(ranked)
}

/// Rank the given memories with caller-provided relevance (e.g. "anchored to
/// the file being edited"). Retired memories are dropped.
pub fn rank_ids(store: &Store, ids: &[(i64, f64)], now: f64) -> Result<Vec<Ranked>> {
    let plain: Vec<i64> = ids.iter().map(|(id, _)| *id).collect();
    let meta = meta(store, &plain, now)?;
    let mut ranked: Vec<Ranked> = ids
        .iter()
        .filter_map(|&(id, rel)| {
            let (kind, status, age, _) = *meta.get(&id)?;
            (status != Status::Retired).then(|| Ranked {
                id,
                kind,
                status,
                relevance: rel,
                score: score(rel, kind, status, age),
                matched: 0,
                matched_in_title: 0,
                query_concepts: 0,
            })
        })
        .collect();
    sort(&mut ranked);
    Ok(ranked)
}

/// Rank memories for the start of a session, when there is no query yet.
/// Relevance comes from scope: 2.0 for a memory of this project, 1.0 for a
/// global one. Events are left out, and so are facts the owner did not put
/// in the index: both are found by searching.
///
/// The owner's order decides: a memory linked from the auto-memory index
/// (`index_pos`) weighs [`owner_order`] of its place there, 1.0 at the top
/// down to 0.5 at the bottom. That is the order the owner keeps their rules
/// in, and the one Claude Code itself loads. A memory not in the index
/// weighs by its age instead ([`recency`], 1.0 when new, toward 0.5), so a
/// freshly remembered rule is near the top and an old one drifts down.
/// Kind weights apply on top. Past usage (sessions a memory was used in) only breaks
/// ties: a few incidental "used" marks must not push a note past one the
/// owner put above it. Then the id. Same database, same order.
pub fn session_candidates(
    store: &Store,
    project: &str,
    now: f64,
    limit: usize,
) -> Result<Vec<Ranked>> {
    let mut stmt = store.connection().prepare_cached(
        "SELECT id, kind, status, ?1 - julianday(coalesce(updated_at, created_at)), project, \
         index_pos FROM memory INDEXED BY memory_hot WHERE status != 'retired' \
         AND kind != 'event' AND (project IS NULL OR project = ?2)",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![now, project], |r| {
            let project: Option<String> = r.get(4)?;
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Kind>(1)?,
                r.get::<_, Status>(2)?,
                r.get::<_, f64>(3)?,
                project.is_some(),
                r.get::<_, Option<i64>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let last = rows.iter().filter_map(|r| r.5).max().unwrap_or(0);
    let usage = store.usage_counts()?;
    let mut ranked = Vec::new();
    let mut used_by: HashMap<i64, u32> = HashMap::new();
    for (id, kind, status, age, own, pos) in rows {
        // A fact is reference material, found by searching; at session start
        // only the facts the owner put in the index come along.
        if kind == Kind::Fact && pos.is_none() {
            continue;
        }
        let rel = if own { 2.0 } else { 1.0 };
        let order = match pos {
            Some(p) => owner_order(p, last),
            None => recency(age.floor()),
        };
        used_by.insert(id, usage.get(&id).copied().unwrap_or(0));
        ranked.push(Ranked {
            id,
            kind,
            status,
            relevance: rel,
            score: rel * kind.weight() * order * status.weight(),
            matched: 0,
            matched_in_title: 0,
            query_concepts: 0,
        });
    }
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(used_by[&b.id].cmp(&used_by[&a.id]))
            .then(a.id.cmp(&b.id))
    });
    ranked.truncate(limit);
    Ok(ranked)
}

/// Weight of a place in the owner's index: 1.0 for the first link, 0.5 for
/// the last, linear in between.
pub fn owner_order(pos: i64, last: i64) -> f64 {
    if last <= 0 {
        return 1.0;
    }
    1.0 - 0.5 * (pos.clamp(0, last) as f64 / last as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{Approval, write};
    use crate::model::NewMemory;

    fn add(store: &Store, kind: Kind, title: &str, body: &str, project: Option<&str>) -> i64 {
        let m = NewMemory {
            kind,
            title: title.into(),
            body: body.into(),
            project: project.map(Into::into),
            anchors: Vec::new(),
            source_key: None,
            aliases: Vec::new(),
        };
        write(store, &m, Approval::Explicit).unwrap().id()
    }

    fn now(store: &Store) -> f64 {
        store
            .connection()
            .query_row("SELECT julianday('now')", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn title_matching_agrees_with_full_text_search() {
        // The title boost is decided in Rust on folded title words; it must
        // match what FTS5 would match in the title column.
        let store = Store::open_in_memory().unwrap();
        let titles = [
            "Müşteri adresi değişti",
            "Ilık su ve ılık hava",
            "E-invoice routing for the operator",
            "FAKTURA ja päivämäärä",
            "Kanban'a taşıma kuralı",
            "Naïve café façade",
            "No dash in file names",
            "Dashboard layout",
        ];
        for t in titles {
            add(&store, Kind::Fact, t, "body", None);
        }
        for query in [
            "müşteri",
            "musteri",
            "ılık",
            "ilik",
            "invoice",
            "einvoice",
            "faktura",
            "paivam",
            "kanban",
            "kural",
            "naive",
            "cafe",
            "facade",
            "deploy",
            "adres",
            "dashes",
        ] {
            let atoms = term_atoms(query, &[]);
            let pattern = format!("{{title aliases}} : {}", fts_pattern(&atoms));
            let mut stmt = store
                .connection()
                .prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?1")
                .unwrap();
            let fts: BTreeSet<i64> = stmt
                .query_map([&pattern], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let ours: BTreeSet<i64> = titles
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    folded_words(t)
                        .iter()
                        .any(|w| atoms.iter().any(|a| a.matches(w)))
                })
                .map(|(i, _)| i as i64 + 1)
                .collect();
            assert_eq!(ours, fts, "query {query:?}");
        }
    }

    #[test]
    fn term_counts_agree_with_full_text_search() {
        // Ordering counts a term's occurrences from the index; it must count
        // in exactly the memories MATCH finds, and count every occurrence.
        let store = Store::open_in_memory().unwrap();
        let docs = [
            ("Müşteri adresi", "müşteri müşterinin MUSTERI adres"),
            ("Ilık su", "ılık ılıklık ilik"),
            // A letter past "z" right after the stem: the prefix range must
            // still reach it.
            ("Faktura", "faktura fakturat päivämäärä faktura fakturω"),
            ("Naïve café", "cafe café cafés façade"),
            ("deploy", "deployment deployed redeploy"),
            ("Dash", "dash dashes dashboard"),
            // A short word matches whole only: "su" is not "suomi".
            ("other", "nothing here at all suomi"),
        ];
        for (t, b) in docs {
            add(&store, Kind::Fact, t, b, None);
        }
        let mut stmt = store
            .connection()
            .prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?1")
            .unwrap();
        for query in [
            "müşteri",
            "musteri",
            "ılık",
            "ilik",
            "faktura",
            "paivam",
            "cafe",
            "facade",
            "deploy",
            "adres",
            "su",
            "dashes",
        ] {
            let atoms = term_atoms(query, &[]);
            let fts: BTreeSet<i64> = stmt
                .query_map([fts_pattern(&atoms)], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let counts = term_counts(&store, &atoms).unwrap();
            let ours: BTreeSet<i64> = counts.keys().copied().collect();
            assert_eq!(ours, fts, "query {query:?}");
            // The budget's cost estimate is the number of rows read.
            assert_eq!(
                occurrences(&store, &atoms).unwrap(),
                counts.values().map(|&c| u64::from(c)).sum::<u64>(),
                "query {query:?}"
            );
            // Every occurrence, title included, as the words split and fold.
            for (i, (t, b)) in docs.iter().enumerate() {
                let n = folded_words(&format!("{t} {b}"))
                    .iter()
                    .filter(|w| atoms.iter().any(|a| a.matches(w)))
                    .count() as u32;
                let id = i as i64 + 1;
                assert_eq!(
                    counts.get(&id).copied().unwrap_or(0),
                    n,
                    "{query:?} in {t:?}"
                );
            }
        }
    }

    #[test]
    fn term_counts_spell_words_as_the_index_does_in_every_script() {
        // SQLite folds letters our own folding does not know (й, č, ś,
        // Vietnamese), and leaves some it does not (Greek tonos).
        let store = Store::open_in_memory().unwrap();
        let docs = [
            "какой какой формат",
            "český překlad překlad",
            "źródła źródła",
            "định dạng định",
            "ώρα ώρα ώρα",
        ];
        for d in docs {
            add(&store, Kind::Fact, "x", d, None);
        }
        for (i, (word, n)) in [
            ("какой", 2),
            ("překlad", 2),
            ("źródła", 2),
            ("định", 2),
            ("ώρα", 3),
        ]
        .iter()
        .enumerate()
        {
            let counts = term_counts(&store, &term_atoms(word, &[])).unwrap();
            assert_eq!(counts.get(&(i as i64 + 1)), Some(n), "{word}: {counts:?}");
        }
    }

    #[test]
    fn our_folding_agrees_with_the_index_for_latin_greek_cyrillic_and_cjk() {
        let store = Store::open_in_memory().unwrap();
        let conn = store.connection();
        conn.execute_batch(VOCAB_TABLES).unwrap();
        let mut differ = Vec::new();
        let letters = [
            0xC0..0x300u32,
            0x370..0x530,
            0x1E00..0x1F00,
            0x3040..0x3100,
            0x4E00..0x5000,
        ]
        .into_iter()
        .flatten()
        .filter_map(char::from_u32)
        .filter(|c| c.is_alphabetic());
        for c in letters {
            let word = format!("q{c}q");
            let sqlite = sqlite_spelling(conn, &word).unwrap();
            // SQLite leaves a few rare capitals (Ϳ, Ԩ) uncased.
            if sqlite != sqlite.to_lowercase() {
                continue;
            }
            let ours = lexicon::fold_fts(&word);
            if ours != sqlite {
                differ.push(format!("{c}: {ours} vs {sqlite}"));
            }
        }
        assert!(differ.is_empty(), "{differ:?}");
    }

    #[test]
    fn danish_and_norwegian_words_are_found() {
        // `ø` and `æ` are letters of their own to the index, not accented
        // `o` and `a`: folding them made these words unfindable.
        let store = Store::open_in_memory().unwrap();
        add(
            &store,
            Kind::Rule,
            "Kvitteringen viser beløbet",
            "Søgning i kataloget, ærlig",
            None,
        );
        for q in ["beløbet", "søgning", "ærlig"] {
            let hits = search(&store, q, &Scope::Global, 0.0, 5).unwrap();
            assert_eq!(hits.len(), 1, "{q}");
        }
    }

    #[test]
    fn term_counting_stays_within_budget_rarest_first() {
        let store = Store::open_in_memory().unwrap();
        // "common" occurs 30 times, "rare" 2 times.
        for i in 0..10 {
            add(
                &store,
                Kind::Fact,
                &format!("n{i}"),
                "common common common",
                None,
            );
        }
        add(&store, Kind::Fact, "x", "rare rare", None);
        let common = term_atoms("common", &[]);
        let rare = term_atoms("rare", &[]);
        let concepts = [common.as_slice(), rare.as_slice()];
        let counted = |budget| -> Vec<bool> {
            budgeted_counts(&store, &concepts, budget, &HashMap::new())
                .unwrap()
                .iter()
                .map(|c| !c.is_empty())
                .collect()
        };
        assert_eq!(counted(1_000), vec![true, true]);
        // Room for one: the rare one, though asked for second.
        assert_eq!(counted(31), vec![false, true]);
        assert_eq!(counted(32), vec![true, true]);
        assert_eq!(counted(1), vec![false, false]);
    }

    #[test]
    fn repetition_orders_long_memories_but_does_not_raise_relevance() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..20 {
            add(
                &store,
                Kind::Fact,
                &format!("note {i}"),
                "kitchen printer paper",
                None,
            );
        }
        let filler = "lorem ipsum dolor sit amet ".repeat(60);
        // Same kind, same length; the first mentions the term once, written
        // first so that a tie would put it first.
        let once = add(
            &store,
            Kind::Event,
            "Session one",
            &format!("{filler} sourdough once more and again {filler}"),
            None,
        );
        let often = add(
            &store,
            Kind::Event,
            "Session two",
            &format!("{filler} sourdough sourdough sourdough {filler}"),
            None,
        );
        let now = now(&store);
        let hits = search(&store, "sourdough", &Scope::All, now, 5).unwrap();
        assert_eq!(hits[0].id, often, "{hits:?}");
        assert_eq!(hits[1].id, once);
        // The injection thresholds see the same relevance for both.
        assert!((hits[0].relevance - hits[1].relevance).abs() < 1e-9);
    }

    #[test]
    fn short_plurals_also_match_their_singular_whole() {
        let one = |w: &str| singular(w);
        assert_eq!(one("dashes").as_deref(), Some("dash"));
        assert_eq!(one("logs").as_deref(), Some("log"));
        assert_eq!(one("rates").as_deref(), Some("rate"));
        assert_eq!(one("boxes").as_deref(), Some("box"));
        assert_eq!(one("copies").as_deref(), Some("copy"));
        // Not a plural, too short, or cut to its stem anyway.
        for w in ["class", "bus", "ups", "dash", "invoices"] {
            assert_eq!(one(w), None, "{w}");
        }
        let store = Store::open_in_memory().unwrap();
        let dash = add(
            &store,
            Kind::Rule,
            "No dash in file names",
            "use an underscore",
            None,
        );
        let board = add(&store, Kind::Fact, "Dashboard layout", "two columns", None);
        add(&store, Kind::Fact, "other", "thing", None);
        let ids: Vec<i64> = search(&store, "dashes", &Scope::All, now(&store), 5)
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, vec![dash], "not {board}");
    }

    #[test]
    fn a_compound_asks_for_both_of_its_words() {
        let store = Store::open_in_memory().unwrap();
        let de = add(
            &store,
            Kind::Rule,
            "Datenbankmigrationen müssen abwärtskompatibel sein",
            "Spalten erst im nächsten Release löschen",
            None,
        );
        let en = add(
            &store,
            Kind::Rule,
            "Database migrations stay backward compatible",
            "Drop columns one release later",
            None,
        );
        let backups = add(
            &store,
            Kind::Fact,
            "Database backups run nightly",
            "Kept for 30 days",
            None,
        );
        let body_only = add(
            &store,
            Kind::Rule,
            "Release checklist",
            "Every Datenbankmigration is reviewed",
            None,
        );
        let now = now(&store);
        let matched = |q: &str| -> HashMap<i64, u32> {
            search(&store, q, &Scope::All, now, 10)
                .unwrap()
                .iter()
                .map(|h| (h.id, h.matched))
                .collect()
        };
        for q in [
            "Wie schreibe ich eine Datenbankmigration?",
            // The tail's concept is named by a separate word first.
            "Migration oder Datenbankmigration?",
        ] {
            let m = matched(q);
            assert_eq!(m.get(&de), Some(&2), "{q}: {m:?}");
            assert_eq!(m.get(&en), Some(&2), "{q}: {m:?}");
            assert_eq!(m.get(&backups), Some(&1), "{q}: {m:?}");
            // Decided: one compound in a body is about both of its words.
            assert_eq!(m.get(&body_only), Some(&2), "{q}: {m:?}");
        }
        // Separate words reach into the compound too: the indexed word is
        // read as one ([`index_compounds`]).
        assert_eq!(matched("database migration").get(&de), Some(&2));
    }

    #[test]
    fn a_compound_a_concept_already_covers_is_not_added_again() {
        let store = Store::open_in_memory().unwrap();
        add(&store, Kind::Rule, "Datenbankmigrationen", "x", None);
        let concept = |word: &str, extra: Option<Atom>| {
            let groups = lexicon::groups_of(word);
            let mut atoms = term_atoms(word, &groups);
            atoms.extend(extra);
            (groups, atoms)
        };
        // As for the query "Datenbankmigration": the migration concept holds
        // the compound as a prefix already.
        let mut concepts = vec![
            concept("database", None),
            concept(
                "migration",
                Some(Atom::new("datenbankmigration", false, false)),
            ),
        ];
        index_compounds(&store, &mut concepts).unwrap();
        assert!(
            !concepts[1]
                .1
                .iter()
                .any(|a| a.exact && a.text == "datenbankmigrationen"),
            "{:?}",
            concepts[1].1
        );
        // Without that prefix, the scan adds the indexed word.
        let mut concepts = vec![concept("database", None), concept("migration", None)];
        index_compounds(&store, &mut concepts).unwrap();
        assert!(
            concepts[1]
                .1
                .iter()
                .any(|a| a.exact && a.text == "datenbankmigrationen")
        );
    }

    #[test]
    fn separate_words_find_a_compound_in_the_index() {
        let store = Store::open_in_memory().unwrap();
        let de = add(
            &store,
            Kind::Rule,
            "Datenbankmigrationen müssen abwärtskompatibel sein",
            "Spalten erst im nächsten Release löschen",
            None,
        );
        // Tail first: `migrationsdatenbank` holds both, the other way round.
        let reversed = add(
            &store,
            Kind::Fact,
            "Die Migrationsdatenbank",
            "Liegt im Keller",
            None,
        );
        let backups = add(
            &store,
            Kind::Fact,
            "Datenbanksicherungen laufen nachts",
            "Dreißig Tage aufbewahrt",
            None,
        );
        let now = now(&store);
        let matched = |q: &str| -> HashMap<i64, u32> {
            search(&store, q, &Scope::All, now, 10)
                .unwrap()
                .iter()
                .map(|h| (h.id, h.matched))
                .collect()
        };
        for q in [
            "Rules for a database migration?",
            "Miten tietokanta migraatio kirjoitetaan?",
        ] {
            let m = matched(q);
            assert_eq!(m.get(&de), Some(&2), "{q}: {m:?}");
            assert_eq!(m.get(&reversed), Some(&2), "{q}: {m:?}");
            // A compound with a tail the query does not name stays one concept.
            assert_eq!(m.get(&backups), Some(&1), "{q}: {m:?}");
        }
        // One concept alone does not read compounds: nothing to join.
        assert_eq!(matched("migration").get(&de), None);
        // The order of the words does not matter.
        assert_eq!(matched("database migration"), matched("migration database"));
    }

    #[test]
    fn chinese_and_japanese_are_found_by_a_word_inside_a_sentence() {
        let store = Store::open_in_memory().unwrap();
        let zh = add(
            &store,
            Kind::Rule,
            "数据库迁移必须向后兼容",
            "部署前先在测试环境运行",
            None,
        );
        let ja = add(
            &store,
            Kind::Rule,
            "データベースの移行は後方互換にすること",
            "本番の前に検証する",
            None,
        );
        let api = add(&store, Kind::Fact, "API接口说明", "v2", None);
        let de = add(
            &store,
            Kind::Rule,
            "Datenbankmigrationen",
            "abwärtskompatibel",
            None,
        );
        let now = now(&store);
        let first = |q: &str| {
            search(&store, q, &Scope::All, now, 5)
                .unwrap()
                .first()
                .map(|h| h.id)
        };
        let found = |q: &str| -> Vec<i64> {
            search(&store, q, &Scope::All, now, 5)
                .unwrap()
                .iter()
                .map(|h| h.id)
                .collect()
        };
        // The Japanese note says the same in its title; neither wins on
        // looking shorter (see `cjk::ranking_len`). The German compound
        // names both concepts too ([`index_compounds`]).
        let mut top = found("数据库迁移怎么写？")[..3].to_vec();
        top.sort();
        assert_eq!(top, vec![zh, ja, de]);
        assert_eq!(first("测试环境"), Some(zh));
        // "database" in Chinese, Japanese and German is one lexicon group.
        for q in ["数据库", "データベース", "database"] {
            let mut hits = found(q);
            hits.sort();
            assert_eq!(hits, vec![zh, ja, de], "{q}");
        }
        assert_eq!(first("後方互換"), Some(ja));
        // A katakana word outside the lexicon is searched whole.
        let schema = add(&store, Kind::Fact, "スキーマ変更の手順", "x", None);
        assert_eq!(found("スキーマ"), vec![schema]);
        assert_eq!(first("接口"), Some(api));
        assert_eq!(first("api"), Some(api));
        assert!(found("Datenbankmigrationen").contains(&de));
        // The triggers keep the pairs in step through edits and deletes.
        store
            .connection()
            .execute("UPDATE memory SET title = '缓存策略' WHERE id = ?1", [zh])
            .unwrap();
        assert_eq!(first("缓存"), Some(zh));
        assert!(
            !found("数据库").contains(&zh),
            "the old title is gone from the index"
        );
        assert_eq!(first("测试环境"), Some(zh), "the body is still indexed");
        store
            .connection()
            .execute("DELETE FROM memory WHERE id = ?1", [ja])
            .unwrap();
        assert!(!found("データベース").contains(&ja));
        store
            .connection()
            .execute(
                "INSERT INTO memory_fts(memory_fts) VALUES ('integrity-check')",
                [],
            )
            .unwrap();
    }

    #[test]
    fn other_languages_keep_only_the_topic_words() {
        assert_eq!(
            terms("Wie soll ich die Datenbankmigration schreiben? Bitte prüfe das."),
            vec!["datenbankmigration", "schreiben"]
        );
        assert_eq!(
            terms("Comment faut-il versionner les migrations? Merci"),
            vec!["versionner", "migrations"]
        );
        assert_eq!(
            terms("¿Cómo se migra la base de datos?"),
            vec!["migra", "base", "datos"]
        );
        assert_eq!(
            terms("Как писать миграции для базы?"),
            vec!["писать", "миграции", "базы"]
        );
        assert_eq!(terms("请问数据库怎么迁移？谢谢"), vec!["数据库", "迁移"]);
        assert_eq!(
            terms("请问数据表怎么设计"),
            vec!["数据表", "设计"],
            "words outside the lexicon are still paired"
        );
        assert_eq!(chat_word_count("请帮我修复这个，谢谢"), 3);
        // Words other languages share with Turkish stay searchable.
        assert_eq!(
            terms("para birimi son sürüm"),
            vec!["para", "birimi", "son", "sürüm"]
        );
    }

    #[test]
    fn terms_drop_stopwords_chat_words_short_words_and_duplicates() {
        assert_eq!(
            terms("How do I fix the VAT rate, the vat RATE? id 42 ok"),
            vec!["vat", "rate", "42"]
        );
        assert_eq!(chat_word_count("Fix it, FIX it, thanks"), 2);
        assert!(terms("").is_empty());
        assert!(terms("the and of").is_empty());
    }

    #[test]
    fn terms_are_capped() {
        let text = (0..100)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(terms(&text).len(), MAX_TERMS);
    }

    #[test]
    fn recency_halves_toward_a_floor() {
        assert!((recency(0.0) - 1.0).abs() < 1e-9);
        assert!((recency(90.0) - 0.75).abs() < 1e-9);
        assert!(recency(10_000.0) >= 0.5 && recency(365.0) > 0.5);
        assert!(
            (recency(-5.0) - 1.0).abs() < 1e-9,
            "future dates count as new"
        );
    }

    #[test]
    fn search_ranks_by_kind_and_relevance_deterministically() {
        let store = Store::open_in_memory().unwrap();
        let fact = add(
            &store,
            Kind::Fact,
            "Invoice numbering",
            "invoices restart yearly",
            None,
        );
        let rule = add(
            &store,
            Kind::Rule,
            "Invoice numbering rule",
            "never reuse an invoice number",
            None,
        );
        let other = add(&store, Kind::Rule, "Deploy", "deploy to beta first", None);
        let now = now(&store);
        let hits = search(&store, "invoice numbering", &Scope::All, now, 10).unwrap();
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        assert_eq!(ids, vec![rule, fact]);
        assert!(!ids.contains(&other));
        // Same query, same answer.
        assert_eq!(
            search(&store, "invoice numbering", &Scope::All, now, 10).unwrap(),
            hits
        );
    }

    #[test]
    fn length_factor_is_one_at_average_and_penalizes_long_memories() {
        assert!((length_factor(100.0, 100.0) - 1.0).abs() < 1e-9);
        assert!(length_factor(20.0, 100.0) > 1.0);
        assert!(length_factor(2_000.0, 100.0) < 0.15);
        assert!((length_factor(5.0, 0.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_huge_note_that_mentions_everything_does_not_beat_a_focused_one() {
        let store = Store::open_in_memory().unwrap();
        let focused = add(
            &store,
            Kind::Fact,
            "Finnish holiday pay",
            "accrues 2 days a month in the first year, then 2.5",
            None,
        );
        let filler = "lorem ipsum dolor sit amet ".repeat(400);
        let huge = add(
            &store,
            Kind::Rule,
            "Fleet telematics overview",
            &format!("{filler} finnish customers, holiday rotas, pay slips {filler}"),
            None,
        );
        for i in 0..8 {
            add(
                &store,
                Kind::Fact,
                &format!("note {i}"),
                "kitchen printer paper",
                None,
            );
        }
        let now = now(&store);
        let hits = search(
            &store,
            "How does Finnish holiday pay work?",
            &Scope::All,
            now,
            5,
        )
        .unwrap();
        assert_eq!(hits[0].id, focused, "{hits:?}");
        assert!(hits.iter().any(|h| h.id == huge));
    }

    #[test]
    fn prefix_and_diacritics_match() {
        let store = Store::open_in_memory().unwrap();
        let id = add(
            &store,
            Kind::Fact,
            "Päiväsulku",
            "Z-raportit tulostetaan",
            None,
        );
        let now = now(&store);
        assert_eq!(
            search(&store, "paivasulku", &Scope::All, now, 5).unwrap()[0].id,
            id
        );
        assert_eq!(
            search(&store, "raport", &Scope::All, now, 5).unwrap()[0].id,
            id
        );
    }

    #[test]
    fn lexicon_finds_the_same_concept_in_another_language() {
        let store = Store::open_in_memory().unwrap();
        let fi = add(
            &store,
            Kind::Fact,
            "Arvonlisävero kuljetuksissa",
            "ALV lasketaan riveittäin",
            None,
        );
        let tr = add(&store, Kind::Fact, "KDV satırları", "ayrı yazılır", None);
        for i in 0..8 {
            add(
                &store,
                Kind::Fact,
                &format!("note {i}"),
                "kitchen printer",
                None,
            );
        }
        let now = now(&store);
        let ids: Vec<i64> = search(&store, "VAT rate", &Scope::All, now, 5)
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert!(ids.contains(&fi) && ids.contains(&tr), "{ids:?}");
        // One concept, one term: a note using two synonyms is not counted twice.
        let one = search(&store, "vat", &Scope::All, now, 5).unwrap();
        let two = search(&store, "vat alv kdv", &Scope::All, now, 5).unwrap();
        assert_eq!(one, two);
    }

    #[test]
    fn long_terms_match_by_their_stem() {
        let store = Store::open_in_memory().unwrap();
        let id = add(&store, Kind::Fact, "Faturanın numarası", "seri", None);
        add(&store, Kind::Fact, "other", "thing", None);
        let now = now(&store);
        let hits = search(&store, "faturalar", &Scope::All, now, 5).unwrap();
        assert_eq!(hits[0].id, id);
    }

    #[test]
    fn a_title_hit_ranks_first_but_relevance_is_not_boosted() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..30 {
            add(
                &store,
                Kind::Fact,
                &format!("note {i}"),
                "kitchen printer",
                None,
            );
        }
        // Same kind, same age; the body note is much shorter, so without the
        // boost it would rank first.
        let body = add(&store, Kind::Rule, "Ops", "deploy", None);
        let titled = add(
            &store,
            Kind::Rule,
            "Deploy order: beta first",
            "then production, both from main, after the tests pass on a clean checkout",
            None,
        );
        let now = now(&store);
        let hits = search(&store, "deploy", &Scope::All, now, 5).unwrap();
        assert_eq!(hits[0].id, titled, "{hits:?}");
        let (t, b) = (&hits[0], hits.iter().find(|h| h.id == body).unwrap());
        assert!(t.score > b.score);
        // The threshold compares unboosted relevance: the title hit's is at
        // most the same concept's idf, as without the boost.
        let idf = (1.0 + 32.0 / 2.0_f64).ln();
        assert!(t.relevance <= idf + 1e-9, "{t:?}");
    }

    #[test]
    fn aliases_are_searched_like_the_title() {
        let store = Store::open_in_memory().unwrap();
        let id = add(
            &store,
            Kind::Rule,
            "Cut-off at 14:00",
            "orders after are next day",
            None,
        );
        for i in 0..30 {
            add(
                &store,
                Kind::Fact,
                &format!("note {i}"),
                "kitchen printer",
                None,
            );
        }
        let now = now(&store);
        assert!(
            search(&store, "kellorajat", &Scope::All, now, 5)
                .unwrap()
                .is_empty()
        );
        crate::gate::edit_aliases(&store, id, &["kellorajat".into()], &[], false).unwrap();
        let hits = search(&store, "kellorajat", &Scope::All, now, 5).unwrap();
        assert_eq!(hits[0].id, id);
        assert!(
            hits[0].relevance >= 3.0,
            "an alias hit clears the prompt threshold"
        );
    }

    #[test]
    fn suspect_counts_half_and_retired_never_appears() {
        let store = Store::open_in_memory().unwrap();
        let a = add(&store, Kind::Rule, "cache keys", "cache keys", None);
        let b = add(&store, Kind::Rule, "cache keys", "cache keys", None);
        // Same age to the millisecond: written a few ms apart on a busy
        // machine, recency alone would differ by more than the tolerance.
        store
            .connection()
            .execute(
                "UPDATE memory SET created_at = (SELECT created_at FROM memory WHERE id = ?1)",
                [a],
            )
            .unwrap();
        let now = now(&store);
        store
            .set_status(a, Status::Suspect, Some("changed"))
            .unwrap();
        let hits = search(&store, "cache keys", &Scope::All, now, 5).unwrap();
        assert_eq!(hits[0].id, b);
        assert!((hits[1].score * 2.0 - hits[0].score).abs() < 1e-9);
        store.retire(b, None).unwrap();
        let hits = search(&store, "cache keys", &Scope::All, now, 5).unwrap();
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![a]);
    }

    #[test]
    fn scope_keeps_other_projects_out() {
        let store = Store::open_in_memory().unwrap();
        let mine = add(
            &store,
            Kind::Fact,
            "router",
            "router setup",
            Some("/p/mine"),
        );
        let global = add(&store, Kind::Fact, "router", "router setup", None);
        let theirs = add(
            &store,
            Kind::Fact,
            "router",
            "router setup",
            Some("/p/theirs"),
        );
        let now = now(&store);
        let ids: Vec<i64> = search(&store, "router", &Scope::Project("/p/mine".into()), now, 10)
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert!(ids.contains(&mine) && ids.contains(&global) && !ids.contains(&theirs));
    }

    #[test]
    fn session_start_follows_the_owners_index_order_not_usage_or_id() {
        let store = Store::open_in_memory().unwrap();
        let low = add(&store, Kind::Rule, "low in the index", "x", None);
        let top = add(&store, Kind::Rule, "top of the index", "y", None);
        let indexed_fact = add(&store, Kind::Fact, "a fact the owner indexed", "z", None);
        let _loose_fact = add(&store, Kind::Fact, "a fact nobody indexed", "w", None);
        let positions = [(low, 40), (top, 0), (indexed_fact, 1)]
            .into_iter()
            .map(|(id, p)| {
                store
                    .connection()
                    .execute(
                        "UPDATE memory SET source_key = ?2 WHERE id = ?1",
                        rusqlite::params![id, format!("k{id}")],
                    )
                    .unwrap();
                (format!("k{id}"), Some(p))
            })
            .collect();
        store.set_index_positions(&positions).unwrap();
        // `low` was used in many sessions; usage still only breaks ties.
        for s in 0..5 {
            let session = format!("s{s}");
            store
                .log_injection(&session, "SessionStart", &[(low, 10)])
                .unwrap();
            store.mark_used(&session, &[low]).unwrap();
        }
        let ids: Vec<i64> = session_candidates(&store, "/p", now(&store), 10)
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        // The fact second in the index (0.7 × 0.99) passes the rule last in it
        // (1.0 × 0.5); five sessions of use do not lift that rule.
        assert_eq!(
            ids,
            vec![top, indexed_fact, low],
            "unindexed fact left to search"
        );
    }

    #[test]
    fn owner_order_runs_from_one_to_a_half() {
        assert_eq!(owner_order(0, 100), 1.0);
        assert_eq!(owner_order(100, 100), 0.5);
        assert_eq!(owner_order(50, 100), 0.75);
        assert_eq!(owner_order(0, 0), 1.0);
    }

    #[test]
    fn same_day_memories_rank_by_id_not_by_milliseconds() {
        let store = Store::open_in_memory().unwrap();
        let a = add(&store, Kind::Rule, "first", "x", None);
        let b = add(&store, Kind::Rule, "second", "y", None);
        // b written a few ms later than a must not put it first.
        store
            .connection()
            .execute(
                "UPDATE memory SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 seconds') WHERE id = ?1",
                [a],
            )
            .unwrap();
        let ids: Vec<i64> = session_candidates(&store, "/p", crate::store::julian_now(), 10)
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec![a, b]);
    }

    #[test]
    fn session_candidates_prefer_own_project_and_skip_events() {
        let store = Store::open_in_memory().unwrap();
        let global_rule = add(&store, Kind::Rule, "g", "g", None);
        let own_decision = add(&store, Kind::Decision, "d", "d", Some("/p"));
        let _unindexed_fact = add(&store, Kind::Fact, "f", "f", Some("/p"));
        let _event = add(&store, Kind::Event, "e", "e", Some("/p"));
        let _other = add(&store, Kind::Rule, "o", "o", Some("/q"));
        let now = now(&store);
        let ids: Vec<i64> = session_candidates(&store, "/p", now, 10)
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        // own decision: 2.0 × 0.85 = 1.7 beats global rule: 1.0 × 1.0; a fact
        // the owner did not index is left to search.
        assert_eq!(ids, vec![own_decision, global_rule]);
    }
}
