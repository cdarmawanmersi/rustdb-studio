//! SQL autocomplete: what is being typed at the cursor, and which tables the query uses.

const TABLE_WORDS: &[&str] = &["FROM", "JOIN", "UPDATE", "INTO", "TABLE"];
const NOT_ALIAS: &[&str] = &[
    "WHERE", "ON", "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "FULL", "CROSS", "GROUP", "ORDER", "LIMIT", "SET",
    "VALUES", "USING", "HAVING", "UNION", "AS", "NATURAL", "OFFSET", "RETURNING",
];

pub struct Context {
    /// Byte where the word being typed starts (the part that gets replaced).
    pub start: usize,
    pub prefix: String,
    /// `c` in `c.na|`.
    pub qualifier: Option<String>,
    /// The previous word is FROM / JOIN / … so a table name is expected.
    pub wants_table: bool,
}

fn ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'"' || b == b'`' || b >= 0x80
}

fn unquote(s: &str) -> String {
    s.trim_matches(|c| c == '"' || c == '`').to_string()
}

pub fn context(text: &str, cursor: usize) -> Context {
    let b = text.as_bytes();
    let cursor = cursor.min(b.len());
    let mut start = cursor;
    while start > 0 && ident(b[start - 1]) {
        start -= 1;
    }
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let prefix = unquote(&text[start..cursor]);
    let mut qualifier = None;
    let mut before = start;
    if start > 0 && b[start - 1] == b'.' {
        let mut q = start - 1;
        while q > 0 && ident(b[q - 1]) {
            q -= 1;
        }
        while !text.is_char_boundary(q) {
            q += 1;
        }
        qualifier = Some(unquote(&text[q..start - 1]));
        before = q;
    }
    let prev = text[..before].split(|c: char| !(c.is_alphanumeric() || c == '_')).rev().find(|w| !w.is_empty());
    let wants_table = qualifier.is_none() && prev.is_some_and(|w| TABLE_WORDS.contains(&w.to_ascii_uppercase().as_str()));
    Context { start, prefix, qualifier, wants_table }
}

/// Tables named after FROM / JOIN / UPDATE / INTO, with their alias if any.
pub fn table_refs(text: &str) -> Vec<(String, Option<String>)> {
    let mut toks: Vec<String> = vec![];
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '"' | '`') {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                toks.push(std::mem::take(&mut cur));
            }
            if ch == ',' || ch == ';' || ch == '(' || ch == ')' {
                toks.push(ch.to_string());
            }
        }
    }
    if !cur.is_empty() {
        toks.push(cur);
    }
    let up = |s: &str| s.to_ascii_uppercase();
    let mut out = vec![];
    let mut i = 0;
    while i < toks.len() {
        let mut in_list = TABLE_WORDS.contains(&up(&toks[i]).as_str());
        while in_list && i + 1 < toks.len() && toks[i + 1].chars().next().is_some_and(|c| c.is_alphabetic() || c == '_' || c == '"' || c == '`') {
            let name = unquote(toks[i + 1].rsplit('.').next().unwrap_or(""));
            i += 1;
            let mut alias = None;
            let mut j = i + 1;
            if j < toks.len() && up(&toks[j]) == "AS" {
                j += 1;
            }
            if j < toks.len() && !NOT_ALIAS.contains(&up(&toks[j]).as_str()) && toks[j].chars().all(|c| c.is_alphanumeric() || c == '_') {
                alias = Some(toks[j].clone());
                i = j;
            }
            out.push((name, alias));
            // `FROM a x, b y` lists more tables after a comma.
            in_list = i + 1 < toks.len() && toks[i + 1] == ",";
            if in_list {
                i += 1;
            }
        }
        i += 1;
    }
    out
}

/// Keep candidates matching the prefix: starts-with first, then contains. Case-insensitive.
pub fn rank<T: Clone>(cands: &[(String, T)], prefix: &str, limit: usize) -> Vec<(String, T)> {
    let p = prefix.to_lowercase();
    let mut seen = std::collections::HashSet::new();
    let mut first = vec![];
    let mut later = vec![];
    for (s, k) in cands {
        let l = s.to_lowercase();
        if !seen.insert(l.clone()) {
            continue;
        }
        if l.starts_with(&p) {
            first.push((s.clone(), k.clone()));
        } else if !p.is_empty() && l.contains(&p) {
            later.push((s.clone(), k.clone()));
        }
    }
    first.extend(later);
    first.truncate(limit);
    // Nothing to offer if the word is already complete.
    if first.len() == 1 && first[0].0.to_lowercase() == p {
        first.clear();
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_context_and_tables() {
        let sql = "SELECT c.na FROM customers c, products p JOIN orders AS o ON o.id = c.id WHERE pr";
        let c = context(sql, 11);
        assert_eq!((c.start, c.prefix.as_str(), c.qualifier.as_deref(), c.wants_table), (9, "na", Some("c"), false));
        assert!(context("select * from cu", 16).wants_table);
        assert_eq!(
            table_refs(sql),
            vec![
                ("customers".into(), Some("c".into())),
                ("products".into(), Some("p".into())),
                ("orders".into(), Some("o".into()))
            ]
        );
        assert_eq!(table_refs("update public.t set a=1"), vec![("t".into(), None)]);
        let r = rank(&[("price".to_string(), 0), ("product_id".into(), 0), ("PRIMARY".into(), 1), ("id".into(), 0)], "pr", 10);
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["price", "product_id", "PRIMARY"]);
        assert!(rank(&[("id".to_string(), 0)], "id", 10).is_empty());
    }
}
