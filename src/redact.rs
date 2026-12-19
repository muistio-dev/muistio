//! Keeping secrets and private text out of the database.
//!
//! Every write goes through [`crate::gate`], and the gate passes title, body
//! and aliases through [`scrub`] first, so nothing below can be stored by any
//! path (CLI, MCP, import, approved suggestion):
//!
//! * `<private>…</private>` blocks are removed with their content. Tags must
//!   be paired; an unclosed `<private>` removes everything after it, so a
//!   missing closing tag fails safe (claude-mem keeps such text literally).
//! * Credentials with a recognisable shape are replaced by
//!   `[REDACTED:<kind>]`: provider tokens by prefix (Anthropic, OpenAI,
//!   GitHub, GitLab, Slack, Stripe, Google, AWS access key ids), `Bearer`
//!   credentials, JWTs, PEM private keys, passwords in URLs
//!   (`scheme://user:pass@host`), and values assigned to a secret-named key
//!   (`password=…`, `api_key: …`).
//!
//! It is always on: a memory store is read back into every future session,
//! so a leaked key would be repeated indefinitely. No regex dependency: the
//! patterns are fixed and scanned by hand.

/// Provider token prefixes, the shortest acceptable rest after the prefix,
/// and the label used in the placeholder. Longer prefixes first.
const PREFIXES: &[(&str, usize, &str)] = &[
    ("sk-ant-", 20, "anthropic-key"),
    ("github_pat_", 20, "github-token"),
    ("sk-proj-", 20, "openai-key"),
    ("sk_live_", 16, "stripe-key"),
    ("rk_live_", 16, "stripe-key"),
    ("sk_test_", 16, "stripe-key"),
    ("whsec_", 16, "webhook-secret"),
    ("glpat-", 16, "gitlab-token"),
    ("ghp_", 30, "github-token"),
    ("gho_", 30, "github-token"),
    ("ghs_", 30, "github-token"),
    ("ghu_", 30, "github-token"),
    ("ghr_", 30, "github-token"),
    ("xoxb-", 16, "slack-token"),
    ("xoxp-", 16, "slack-token"),
    ("xoxa-", 16, "slack-token"),
    ("xoxs-", 16, "slack-token"),
    ("AIza", 30, "google-key"),
    ("AKIA", 16, "aws-key-id"),
    ("ASIA", 16, "aws-key-id"),
    ("sk-", 32, "api-key"),
];

/// Key names whose assigned value is a secret (compared lowercase, with `-`
/// read as `_`), in English and in the languages notes are written in:
/// Turkish (şifre, parola), Finnish (salasana), Swedish (lösenord), Danish
/// and Norwegian (adgangskode, passord), German (Passwort, Kennwort), Dutch
/// (wachtwoord), French (mot de passe) and Spanish (contraseña).
const SECRET_KEYS: &[&str] = &[
    "şifre",
    "sifre",
    "parola",
    "salasana",
    "lösenord",
    "losenord",
    "adgangskode",
    "passord",
    "passwort",
    "kennwort",
    "wachtwoord",
    "mot_de_passe",
    "contraseña",
    "password",
    "passwd",
    "pwd",
    "secret",
    "client_secret",
    "api_key",
    "apikey",
    "access_token",
    "auth_token",
    "refresh_token",
    "private_key",
    "secret_key",
    "access_key",
];

/// The result of [`scrub`]: the cleaned text and what was removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scrubbed {
    pub text: String,
    pub private_blocks: usize,
    pub secrets: usize,
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Remove `<private>…</private>` blocks (case-insensitive tags).
fn strip_private(text: &str) -> (String, usize) {
    const OPEN: &str = "<private>";
    const CLOSE: &str = "</private>";
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut n = 0;
    while let Some(start) = lower[pos..].find(OPEN).map(|i| pos + i) {
        out.push_str(&text[pos..start]);
        n += 1;
        match lower[start + OPEN.len()..].find(CLOSE) {
            Some(end) => pos = start + OPEN.len() + end + CLOSE.len(),
            None => {
                pos = text.len();
                break;
            }
        }
    }
    out.push_str(&text[pos..]);
    (out, n)
}

/// Replace PEM private key blocks.
fn strip_pem(text: &str, count: &mut usize) -> String {
    const BEGIN: &str = "-----BEGIN ";
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(start) = text[pos..].find(BEGIN).map(|i| pos + i) {
        let header_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
        if !text[start..header_end].contains("PRIVATE KEY") {
            out.push_str(&text[pos..start + BEGIN.len()]);
            pos = start + BEGIN.len();
            continue;
        }
        out.push_str(&text[pos..start]);
        out.push_str("[REDACTED:private-key]");
        *count += 1;
        pos = match text[start..].find("-----END ") {
            Some(i) => {
                let after = start + i + "-----END ".len();
                text[after..]
                    .find("-----")
                    .map_or(text.len(), |j| after + j + 5)
            }
            None => text.len(),
        };
    }
    out.push_str(&text[pos..]);
    out
}

/// What a secret starting at byte `i` of `text` is: its label and length in
/// bytes. `i` is at a token boundary.
fn secret_at(text: &str, i: usize) -> Option<(&'static str, usize)> {
    let rest = &text[i..];
    let token_len = rest
        .char_indices()
        .find(|&(_, c)| !(is_token_char(c) || c == '.'))
        .map_or(rest.len(), |(j, _)| j);
    let token = rest[..token_len].trim_end_matches('.');
    for &(prefix, min_rest, label) in PREFIXES {
        if let Some(tail) = token.strip_prefix(prefix) {
            let tail_len = tail.chars().take_while(|&c| is_token_char(c)).count();
            let tail = &tail[..tail_len];
            // A digit tells a token from a long identifier in prose. An AWS
            // key id needs none: its exact shape (16 upper-case base32
            // characters) is already one no word has.
            let shaped = label == "aws-key-id"
                && tail_len == 16
                && tail
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || ('2'..='7').contains(&c));
            if tail_len >= min_rest && (shaped || tail.chars().any(|c| c.is_ascii_digit())) {
                return Some((label, prefix.len() + tail_len));
            }
        }
    }
    // JWT: three base64url parts, the first two starting with `eyJ`.
    if token.starts_with("eyJ") {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 3 && parts[1].starts_with("eyJ") && parts.iter().all(|p| p.len() >= 8) {
            return Some(("jwt", token.len()));
        }
    }
    None
}

/// Replace provider tokens and JWTs.
fn strip_tokens(text: &str, count: &mut usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut iter = text.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        let at_boundary = prev.is_none_or(|p| !is_token_char(p) && p != '.');
        if at_boundary
            && is_token_char(c)
            && let Some((label, len)) = secret_at(text, i)
        {
            out.push_str("[REDACTED:");
            out.push_str(label);
            out.push(']');
            *count += 1;
            while iter.peek().is_some_and(|&(j, _)| j < i + len) {
                iter.next();
            }
            prev = text[..i + len].chars().next_back();
            continue;
        }
        out.push(c);
        prev = Some(c);
    }
    out
}

/// Replace the credential after `Bearer ` (an `Authorization` header, a
/// curl line): a token of 16 or more characters with a digit, or with both
/// cases and a symbol such as `-` or `/`, so "bearer instruments" and a
/// name from code in prose stay.
fn strip_bearer(text: &str, count: &mut usize) -> String {
    const WORD: &str = "bearer ";
    let is_cred = |c: char| is_token_char(c) || matches!(c, '.' | '~' | '+' | '/' | '=');
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    let mut from = 0;
    while let Some(k) = lower[from..].find(WORD) {
        let at = from + k;
        from = at + WORD.len();
        let starts_word = text[..at]
            .chars()
            .next_back()
            .is_none_or(|p| !p.is_alphanumeric());
        let rest = &text[from..];
        let skip = rest.len() - rest.trim_start_matches(' ').len();
        let cred = &rest[skip..];
        let len = cred.find(|c: char| !is_cred(c)).unwrap_or(cred.len());
        // A full stop after the token ends the sentence; a token never
        // ends with one.
        let len = cred[..len].trim_end_matches('.').len();
        let token = &cred[..len];
        // A credential has a digit, or mixes cases with a symbol no name
        // in code has; "Bearer TokenValidationParameters" or
        // "Bearer JwtBearerDefaults.AuthenticationScheme" is code.
        let mixed = token.chars().any(|c| c.is_ascii_uppercase())
            && token.chars().any(|c| c.is_ascii_lowercase());
        let symbol = token.contains(['-', '~', '+', '/', '=']);
        if !starts_word
            || len < 16
            || token.starts_with("[REDACTED")
            || !(token.chars().any(|c| c.is_ascii_digit()) || (mixed && symbol))
        {
            continue;
        }
        let start = from + skip;
        out.push_str(&text[done..start]);
        out.push_str("[REDACTED:bearer-token]");
        *count += 1;
        done = start + len;
        from = done;
    }
    out.push_str(&text[done..]);
    out
}

/// Replace the password in `scheme://user:password@host`.
fn strip_url_passwords(text: &str, count: &mut usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(s) = text[pos..].find("://").map(|i| pos + i + 3) {
        let end = text[s..]
            .find(|c: char| c.is_whitespace() || c == '/' || c == '"' || c == '\'' || c == '>')
            .map_or(text.len(), |i| s + i);
        let authority = &text[s..end];
        match (authority.rfind('@'), authority.find(':')) {
            (Some(at), Some(colon))
                if colon < at
                    && at > colon + 1
                    && &authority[colon + 1..at] != "[REDACTED:password]" =>
            {
                out.push_str(&text[pos..s + colon + 1]);
                out.push_str("[REDACTED:password]");
                *count += 1;
                pos = s + at;
            }
            _ => {
                out.push_str(&text[pos..s]);
                pos = s;
            }
        }
    }
    out.push_str(&text[pos..]);
    out
}

/// Replace values assigned to secret-named keys: `password=…`,
/// `"api_key": "…"`, `SECRET_KEY: …`. The value must be one unbroken word
/// of at least 6 characters; prose such as "password is required" is kept.
fn strip_assignments(text: &str, count: &mut usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !(bytes[i] == b'=' || bytes[i] == b':') {
            i += 1;
            continue;
        }
        // The key: token characters (and quotes) right before the operator.
        let key_end = text[..i].trim_end_matches(['"', '\'', ' ']).len();
        // Read three ways: as letters of any script (`şifre`, `lösenord`);
        // as ASCII token characters only, so a key written right after text
        // in another script (`DBのpassword`) is still found; and with the
        // spaces of a key of several words (`mot de passe`). Lowercasing
        // `İ` leaves a combining dot, which is dropped (`ŞİFRE`).
        let key_of = |part_of_key: &dyn Fn(char) -> bool| {
            let start = text[..key_end]
                .char_indices()
                .rfind(|&(_, c)| !part_of_key(c))
                .map_or(0, |(j, c)| j + c.len_utf8());
            text[start..key_end]
                .to_lowercase()
                .replace('\u{307}', "")
                .replace(['-', ' '], "_")
        };
        let is_secret = |key: &str| {
            !key.is_empty()
                && SECRET_KEYS
                    .iter()
                    .any(|k| key == *k || key.ends_with(&format!("_{k}")))
        };
        let is_secret_key = is_secret(&key_of(&|c| is_token_char(c) || c.is_alphabetic()))
            || is_secret(&key_of(&is_token_char))
            || is_secret(&key_of(&|c| {
                is_token_char(c) || c.is_alphabetic() || c == ' '
            }));
        if !is_secret_key {
            i += 1;
            continue;
        }
        let mut v = i + 1;
        while v < bytes.len() && (bytes[v] == b' ' || bytes[v] == b'"' || bytes[v] == b'\'') {
            v += 1;
        }
        let quoted = text[i + 1..v].contains(['"', '\'']);
        let spaced_assignment = bytes[i] == b'=' && i > 0 && bytes[i - 1] == b' ';
        let v_end = text[v..]
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | ',' | ';' | '`' | ')' | ']' | '}' | '<' | '>'
                    )
            })
            .map_or(text.len(), |j| v + j);
        let value = &text[v..v_end];
        let looks_secret = value.chars().count() >= 6
            && !value.starts_with("[REDACTED")
            && !value.starts_with('$')
            && !value.starts_with("process.env")
            && !value.starts_with("env(")
            // `apiKey = cred.apiKey` is code, `KEY = Acme's` is prose:
            // with spaces around `=` only a quoted value counts.
            && (!spaced_assignment || quoted)
            && (quoted || looks_like_secret_value(value));
        if looks_secret {
            out.push_str(&text[pos..v]);
            out.push_str("[REDACTED:secret]");
            *count += 1;
            pos = v_end;
            i = v_end;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[pos..]);
    out
}

/// An unquoted value that reads as a secret rather than a word or a code
/// reference: it has a digit or a symbol, or is long, and is not a dotted
/// identifier path such as `cred.apiKey`.
fn looks_like_secret_value(value: &str) -> bool {
    let identifier_path = value.split('.').count() > 1
        && value.split('.').all(|p| {
            p.chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    if identifier_path {
        return false;
    }
    value.chars().any(|c| c.is_ascii_digit())
        || value
            .chars()
            .any(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.' | '\''))
        || value.chars().count() >= 16
}

/// The text with every `[REDACTED:<kind>]` placeholder blanked out, for
/// indexing and for comparing words. A placeholder says a secret was there,
/// not what the note is about: indexed, "github token" in a prompt would
/// find every note that once held one, and two notes sharing nothing but
/// placeholders would look alike to `doctor`.
pub fn searchable(text: &str) -> std::borrow::Cow<'_, str> {
    const OPEN: &str = "[REDACTED:";
    if !text.contains(OPEN) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(OPEN) {
        let after = &rest[i + OPEN.len()..];
        let kind_len = after
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
            .unwrap_or(after.len());
        if kind_len > 0 && after[kind_len..].starts_with(']') {
            out.push_str(&rest[..i]);
            out.push(' ');
            rest = &after[kind_len + 1..];
        } else {
            out.push_str(&rest[..i + OPEN.len()]);
            rest = after;
        }
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Remove private blocks and replace secrets. Idempotent.
pub fn scrub(text: &str) -> Scrubbed {
    let (text, private_blocks) = strip_private(text);
    let mut secrets = 0;
    let text = strip_pem(&text, &mut secrets);
    let text = strip_tokens(&text, &mut secrets);
    let text = strip_bearer(&text, &mut secrets);
    let text = strip_url_passwords(&text, &mut secrets);
    let text = strip_assignments(&text, &mut secrets);
    Scrubbed {
        text,
        private_blocks,
        secrets,
    }
}

/// Whether [`scrub`] would change `text`. Compares the text, not the
/// counts, so a placeholder left by an earlier scrub never reads as a new
/// secret.
pub fn needs_scrub(text: &str) -> bool {
    scrub(text).text != text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_key_ids_without_digits_and_bearer_tokens_are_redacted() {
        assert_eq!(
            clean("key AKIAABCDEFGHIJKLMNOP here"),
            "key [REDACTED:aws-key-id] here"
        );
        // Not the shape of a key id: too long, or lower case.
        assert_eq!(clean("AKIAABCDEFGHIJKLMNOPQ"), "AKIAABCDEFGHIJKLMNOPQ");
        assert_eq!(clean("AKIAabcdefghijklmnop"), "AKIAabcdefghijklmnop");
        assert_eq!(
            clean("curl -H 'Authorization: Bearer abc.DEF-ghi_jkl~mno/pq=' x"),
            "curl -H 'Authorization: Bearer [REDACTED:bearer-token]' x"
        );
        assert_eq!(
            clean("authorization: bearer 0123456789abcdef"),
            "authorization: bearer [REDACTED:bearer-token]"
        );
        assert_eq!(
            clean("Bearer instrumentsandstuffeverywhere are fine"),
            "Bearer instrumentsandstuffeverywhere are fine"
        );
        assert_eq!(clean("Bearer short1"), "Bearer short1");
        assert_eq!(
            clean("Unbearer 0123456789abcdef0"),
            "Unbearer 0123456789abcdef0"
        );
        // Code in prose is not a credential, and the sentence keeps its end.
        for code in [
            "Configure Bearer TokenValidationParameters; then",
            "Use Bearer JwtBearerDefaults.AuthenticationScheme.",
            "Bearer access_token_value_here is the field",
        ] {
            assert_eq!(clean(code), code);
        }
        assert_eq!(
            clean("Send Bearer 0123456789abcdefXYZ."),
            "Send Bearer [REDACTED:bearer-token]."
        );
        let once = clean("Bearer 0123456789abcdefXYZ");
        assert_eq!(clean(&once), once, "idempotent");
    }

    #[test]
    fn placeholders_are_not_searchable_words() {
        assert_eq!(
            searchable("rotate [REDACTED:github-token] weekly"),
            "rotate   weekly"
        );
        assert_eq!(searchable("[REDACTED:secret]"), " ");
        assert_eq!(
            searchable("[REDACTED:] [REDACTED:x y]"),
            "[REDACTED:] [REDACTED:x y]"
        );
        assert!(matches!(searchable("plain"), std::borrow::Cow::Borrowed(_)));
        let scrubbed = scrub("token ghp_abcdefghijklmnopqrstuvwxyz0123456789").text;
        assert_eq!(searchable(&scrubbed).trim(), "token");
    }

    fn clean(t: &str) -> String {
        scrub(t).text
    }

    #[test]
    fn private_blocks_go_with_their_content() {
        let s = scrub("keep <private>my card 1234</private> this <PRIVATE>x</Private>.");
        assert_eq!(s.text, "keep  this .");
        assert_eq!(s.private_blocks, 2);
    }

    #[test]
    fn an_unclosed_private_tag_drops_the_rest() {
        assert_eq!(clean("public <private>secret forever"), "public ");
    }

    #[test]
    fn provider_tokens_are_replaced() {
        // Built from parts so this file holds no token-shaped literal.
        let ant = format!("sk-ant-{}", "api03-AbCdEf0123456789xyz");
        let gh = format!("ghp_{}", "0123456789abcdefghijABCDEFGHIJ0123");
        let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE1");
        let t = format!("use {ant}, then {gh}. aws={aws}");
        let s = scrub(&t);
        assert_eq!(
            s.text,
            "use [REDACTED:anthropic-key], then [REDACTED:github-token]. aws=[REDACTED:aws-key-id]"
        );
        assert_eq!(s.secrets, 3);
    }

    #[test]
    fn jwt_pem_and_url_passwords_are_replaced() {
        let jwt = format!(
            "eyJhbGciOi{}.eyJzdWIiOi{}.{}",
            "JIUzI1NiJ9", "IxMjM0In0", "dBjftJeZ4CVPmB92K27u"
        );
        assert_eq!(clean(&format!("token {jwt} ok")), "token [REDACTED:jwt] ok");
        let pem = "a\n-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----\nb";
        assert_eq!(clean(pem), "a\n[REDACTED:private-key]\nb");
        assert_eq!(
            clean("db postgres://app:hunter2pw@localhost:5432/x"),
            "db postgres://app:[REDACTED:password]@localhost:5432/x"
        );
        let cert = "-----BEGIN CERTIFICATE-----\nMIIabc\n-----END CERTIFICATE-----";
        assert_eq!(clean(cert), cert, "public certificates stay");
    }

    #[test]
    fn values_of_secret_named_keys_are_replaced() {
        assert_eq!(clean("PASSWORD=Tr0ub4dor&3"), "PASSWORD=[REDACTED:secret]");
        assert_eq!(
            clean("ä password=Tr0ub4dor ö"),
            "ä password=[REDACTED:secret] ö"
        );
        assert_eq!(
            clean(r#"{"api_key": "abc123def456", "name": "x"}"#),
            r#"{"api_key": "[REDACTED:secret]", "name": "x"}"#
        );
        assert_eq!(
            clean("STRIPE_SECRET_KEY: abcdef123"),
            "STRIPE_SECRET_KEY: [REDACTED:secret]"
        );
        // A capital dotted I, and a key of several words.
        for t in [
            "ŞİFRE: Hunter2x9",
            "Şİfre=Hunter2x9",
            "mot de passe: Hunter2x9",
        ] {
            assert!(clean(t).contains("[REDACTED:secret]"), "{t}");
        }
        // A key right after text in another script.
        for t in ["DBのpassword=Hunter2x9", "数据库password=Hunter2x9"] {
            assert!(clean(t).ends_with("password=[REDACTED:secret]"), "{t}");
        }
        // The same in the languages notes are written in.
        for key in [
            "şifre",
            "Şifre",
            "sifre",
            "parola",
            "salasana",
            "Salasana",
            "lösenord",
            "adgangskode",
            "passord",
            "Passwort",
            "Kennwort",
            "wachtwoord",
            "contraseña",
            "db_şifre",
            "veritabani-sifre",
        ] {
            for op in ["=", ": "] {
                assert_eq!(
                    clean(&format!("{key}{op}Hunter2x9 ok")),
                    format!("{key}{op}[REDACTED:secret] ok"),
                    "{key}{op}"
                );
            }
        }
    }

    #[test]
    fn ordinary_prose_and_references_are_kept() {
        for t in [
            "the password is required on login",
            "password: <set in .env>",
            "api_key=$ANTHROPIC_API_KEY",
            "secret: process.env.SECRET",
            "token budget 1500, sk-1 rule, task-notification",
            "see https://example.com/a:b@c? no",
            "skeleton-loader and ask-me-first",
            "ssh://host:22/path",
            "read it: `const apiKey = cred.apiKey`",
            "let password = read_secret2(path);",
            "API_KEY=settings.anthropic2",
            "accepts `?secret=`/`?token=` for now",
            "(prod STRIPE_SECRET_KEY = Acme's own account)",
            "MAIL_USER=MAIL_PASS=token)",
            "password=hunter",
            "Ä:n ALV: 25,5 · tämä=työ · şifre: yok",
            "salasana: vaihdettu",
            "şifre: değiştirildi",
            "token: 1500/2000",
        ] {
            assert_eq!(clean(t), t, "{t}");
        }
    }

    #[test]
    fn never_panics_on_any_prefix_of_mixed_text() {
        let t = format!(
            "ğüşıöç ä:ö=å password=äöü€ x://é:ü@ê -----BEGIN PRIVATE KEY-----ä sk-ant-{}é <private>ğ",
            "api03-ÄbCdEf0123456789xyzé"
        );
        for (i, _) in t.char_indices() {
            let _ = scrub(&t[..i]);
            let _ = scrub(&t[i..]);
        }
    }

    #[test]
    fn scrub_is_idempotent() {
        // Every kind of secret, so a placeholder that one rule would match
        // again (as the URL rule once did) is caught.
        let t = format!(
            "x ghp_{} PASSWORD=abcdef1 <private>p</private> db postgres://app:hunter2pw@h/x \
             {{\"api_key\": \"abc123def456\"}} eyJhbGciOi{}.eyJzdWIiOi{}.{} \
             -----BEGIN PRIVATE KEY-----\nMIIabc\n-----END PRIVATE KEY-----",
            "0123456789abcdefghijABCDEFGHIJ0123", "JIUzI1NiJ9", "IxMjM0In0", "dBjftJeZ4CVPmB92K27u"
        );
        let first = scrub(&t);
        assert_eq!(first.secrets, 6, "{}", first.text);
        let again = scrub(&first.text);
        assert_eq!(again.text, first.text);
        assert_eq!(
            (again.secrets, again.private_blocks),
            (0, 0),
            "{}",
            again.text
        );
        assert!(!needs_scrub(&first.text));
    }
}
