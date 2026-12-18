//! Chinese and Japanese text in the full-text index.
//!
//! These scripts are written without spaces, so SQLite's `unicode61`
//! tokenizer sees a whole sentence as one word and a search for one word in
//! it finds nothing. The usual remedy (as in Lucene's CJK analyzer) is to
//! index overlapping pairs of characters: `数据库迁移` is indexed as
//! `数据 据库 库迁 迁移`, and a query is split the same way, so `数据库`
//! becomes `数据` and `据库`, both of which the note contains.
//!
//! [`index_text`] does this for the index (the triggers call it as the SQL
//! function `muistio_index_text`, registered on every connection), and
//! [`query_words`] for queries. Text in other scripts passes through
//! unchanged, so nothing changes for it. Korean is written with spaces and
//! is left alone.

use std::borrow::Cow;

/// A text's length for ranking, in characters of alphabetic text: a Han
/// character counts 3.5 and a kana 1.5, every other character 1.
///
/// Search scales a term's weight by a memory's length against the average
/// (BM25), and a sentence in Chinese has about a third as many characters
/// as the same sentence in English, so by plain character count a Chinese
/// or Japanese note looked short and ranked above an equal one in another
/// language. The weights come from eight short sentences written in
/// English, Chinese and Japanese, where they bring both to within a few
/// percent of the English length; they are an estimate, not a measurement
/// of any corpus. The triggers call this as the SQL function
/// `muistio_size`.
pub fn ranking_len(text: &str) -> i64 {
    let halves: i64 = text
        .chars()
        .map(|c| match c as u32 {
            0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F => 7,
            c if is_cjk(char::from_u32(c).unwrap_or(' ')) => 3,
            _ => 2,
        })
        .sum();
    (halves + 1) / 2
}

/// Whether a character belongs to a script written without spaces between
/// words: Han ideographs, Hiragana, Katakana (with the prolonged sound mark),
/// and half-width Katakana.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF     // Hiragana, Katakana
        | 0x31F0..=0x31FF   // Katakana phonetic extensions
        | 0x3400..=0x4DBF   // Han extension A
        | 0x4E00..=0x9FFF   // Han
        | 0xF900..=0xFAFF   // Han compatibility
        | 0xFF66..=0xFF9F   // half-width Katakana
        | 0x20000..=0x2FA1F // Han extensions B and later, compatibility supplement
    )
}

/// Katakana, which writes loanwords: a katakana word ends where the
/// katakana ends, so `ログ` (log) is not a word inside `プログラム`.
fn is_katakana(c: char) -> bool {
    matches!(c as u32, 0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F)
}

/// The query words of a piece of a CJK run that holds no lexicon word: a
/// katakana word whole (it ends where the katakana ends; searched as the
/// phrase of its pairs, so `プログラム` does not become `ログ`, "log"), other
/// text as overlapping pairs. A lone character is dropped.
fn query_part(part: &[char], out: &mut Vec<String>) {
    for piece in part.chunk_by(|a, b| is_katakana(*a) == is_katakana(*b)) {
        if piece.len() < 2 {
            continue;
        }
        if is_katakana(piece[0]) {
            out.push(piece.iter().collect());
        } else {
            out.extend(pairs(piece));
        }
    }
}

/// Overlapping pairs of a run of CJK characters; a run of one character is
/// kept as it is.
fn pairs(run: &[char]) -> Vec<String> {
    if run.len() < 2 {
        return run.iter().map(char::to_string).collect();
    }
    run.windows(2).map(|w| w.iter().collect()).collect()
}

/// The text as it is indexed: every run of CJK characters replaced by its
/// overlapping pairs, set off by spaces (so `API接口` indexes `API` and
/// `接口` apart). Text without CJK characters is returned as it is.
pub fn index_text(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_cjk) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() * 2);
    let mut run: Vec<char> = Vec::new();
    let flush = |run: &mut Vec<char>, out: &mut String| {
        if !run.is_empty() {
            out.push(' ');
            out.push_str(&pairs(run).join(" "));
            out.push(' ');
            run.clear();
        }
    };
    for c in text.chars() {
        if is_cjk(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    Cow::Owned(out)
}

/// The searchable words of one query word (a run of letters and digits):
/// its non-CJK parts as they are, its CJK runs as overlapping pairs. A lone
/// CJK character is dropped: alone it matches too much to mean anything.
pub fn query_words(word: &str) -> Vec<String> {
    query_words_except(word, |_| false, &[])
}

/// Like [`query_words`], but a pair `skip` accepts (a stopword such as
/// `怎么`) is cut out of its run before the rest is paired, so it leaves no
/// pairs that straddle it either: `请问数据库怎么迁移` gives `数据 据库 迁移`.
/// A word of `whole` (longest first) found in a run is kept as one word and
/// cut out the same way, so a lexicon word such as `数据库` stays whole and
/// can name its group; it is searched as the phrase of its pairs. A word in
/// katakana counts only where the katakana around it ends (`ログ` in
/// `ログを見る`, not in `プログラム`). Han words have no such boundary:
/// `客户` is found inside `客户端` ("client").
pub fn query_words_except(
    word: &str,
    skip: impl Fn(&str) -> bool,
    whole: &[String],
) -> Vec<String> {
    if !word.chars().any(is_cjk) {
        return vec![word.to_string()];
    }
    let mut out = Vec::new();
    let mut run: Vec<char> = Vec::new();
    let mut other = String::new();
    let flush_run = |run: &mut Vec<char>, out: &mut Vec<String>| {
        let mut cut = vec![false; run.len()];
        for i in 0..run.len().saturating_sub(1) {
            if skip(&run[i..i + 2].iter().collect::<String>()) {
                cut[i] = true;
                cut[i + 1] = true;
            }
        }
        let mut part: Vec<char> = Vec::new();
        let mut i = 0;
        while i < run.len() {
            let found = whole.iter().find(|w| {
                let w: Vec<char> = w.chars().collect();
                let end = i + w.len();
                if !run[i..].starts_with(&w) || cut[i..end].contains(&true) {
                    return false;
                }
                !w.iter().all(|&c| is_katakana(c))
                    || ((i == 0 || !is_katakana(run[i - 1]))
                        && (end == run.len() || !is_katakana(run[end])))
            });
            if cut[i] || found.is_some() {
                query_part(&part, out);
                part.clear();
            }
            match found {
                Some(w) => {
                    out.push(w.clone());
                    i += w.chars().count();
                }
                None => {
                    if !cut[i] {
                        part.push(run[i]);
                    }
                    i += 1;
                }
            }
        }
        query_part(&part, out);
        run.clear();
    };
    for c in word.chars() {
        if is_cjk(c) {
            if !other.is_empty() {
                out.push(std::mem::take(&mut other));
            }
            run.push(c);
        } else {
            flush_run(&mut run, &mut out);
            other.push(c);
        }
    }
    flush_run(&mut run, &mut out);
    if !other.is_empty() {
        out.push(other);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sentence_is_about_as_long_in_every_script() {
        let en = "Database migrations must be backward compatible";
        for other in [
            "数据库迁移必须向后兼容",
            "データベースの移行は後方互換でなければならない",
        ] {
            let ratio = ranking_len(other) as f64 / ranking_len(en) as f64;
            assert!((0.75..=1.3).contains(&ratio), "{other}: {ratio:.2}");
        }
        assert_eq!(ranking_len("Freight VAT"), 11);
        assert_eq!(ranking_len("Päiväsulku ёж"), 13);
        assert_eq!(ranking_len("数据"), 7);
        assert_eq!(ranking_len("データ"), 5);
    }

    #[test]
    fn cjk_runs_become_overlapping_pairs_and_other_text_is_untouched() {
        assert_eq!(index_text("数据库迁移"), " 数据 据库 库迁 迁移 ");
        assert_eq!(index_text("API接口 v2"), "API 接口  v2");
        assert_eq!(index_text("データベース"), " デー ータ タベ ベー ース ");
        assert_eq!(index_text("仕"), " 仕 ");
        for plain in [
            "Datenbank",
            "Миграции базы",
            "fatura ödemesi",
            "데이터베이스",
            "",
        ] {
            assert!(matches!(index_text(plain), Cow::Borrowed(_)), "{plain}");
        }
        assert_eq!(query_words("数据库"), vec!["数据", "据库"]);
        assert_eq!(query_words("API接口"), vec!["API", "接口"]);
        assert_eq!(query_words("v2版本号"), vec!["v2", "版本", "本号"]);
        assert_eq!(query_words("的"), Vec::<String>::new());
        assert_eq!(query_words("invoice"), vec!["invoice"]);
        let stop = |p: &str| p == "请问" || p == "怎么";
        assert_eq!(
            query_words_except("请问数据库怎么迁移", stop, &[]),
            vec!["数据", "据库", "迁移"]
        );
        let whole = ["数据库".to_string(), "迁移".to_string()];
        assert_eq!(
            query_words_except("请问数据库表怎么迁移", stop, &whole),
            vec!["数据库", "迁移"],
            "a lone character left between them is dropped"
        );
        assert_eq!(
            query_words_except("新数据库版本", stop, &whole),
            vec!["数据库", "版本"]
        );
        let kana = ["ログ".to_string(), "コード".to_string()];
        assert_eq!(query_words_except("ログを見る", stop, &kana)[0], "ログ");
        assert_eq!(query_words_except("コード", stop, &kana), vec!["コード"]);
        for inside in ["プログラム", "レコード", "ダイアログ"] {
            assert_eq!(query_words_except(inside, stop, &kana), vec![inside]);
        }
        assert_eq!(query_words("テスト環境"), vec!["テスト", "環境"]);
    }
}
