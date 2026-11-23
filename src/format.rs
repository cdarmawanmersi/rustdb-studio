//! SQL formatter: uppercase keywords, one clause per line, list items and AND/OR indented.
//! Strings, quoted names and comments are kept exactly as written.

pub const KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "IN", "IS", "NULL", "AS", "ON", "JOIN", "LEFT", "RIGHT", "INNER",
    "OUTER", "FULL", "CROSS", "NATURAL", "GROUP", "BY", "ORDER", "HAVING", "LIMIT", "OFFSET", "INSERT", "INTO",
    "VALUES", "UPDATE", "SET", "DELETE", "CREATE", "TABLE", "VIEW", "INDEX", "DROP", "ALTER", "ADD", "COLUMN",
    "PRIMARY", "KEY", "FOREIGN", "REFERENCES", "UNIQUE", "DEFAULT", "DISTINCT", "UNION", "ALL", "EXCEPT",
    "INTERSECT", "CASE", "WHEN", "THEN", "ELSE", "END", "ASC", "DESC", "LIKE", "ILIKE", "BETWEEN", "EXISTS", "WITH",
    "BEGIN", "COMMIT", "ROLLBACK", "IF", "INTEGER", "TEXT", "REAL", "VARCHAR", "INT", "BOOLEAN", "DATE",
    "TIMESTAMP", "COUNT", "SUM", "AVG", "MIN", "MAX", "ROUND", "COALESCE", "CAST", "TRUE", "FALSE", "RETURNING",
    "EXPLAIN", "ANALYZE", "SHOW", "USE", "DATABASE", "USING", "OVER", "PARTITION", "FILTER", "WINDOW", "NULLS",
    "FIRST", "LAST", "CONFLICT", "DO", "NOTHING", "RECURSIVE", "LATERAL", "TRUNCATE",
];

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    /// Strings, quoted identifiers, numbers: printed as is.
    Lit(String),
    Comment(String),
    Op(String),
    Comma,
    Semi,
    Open,
    Close,
    Dot,
}

fn tokens(sql: &str) -> Vec<Tok> {
    let c: Vec<char> = sql.chars().collect();
    let mut out = vec![];
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        let start = i;
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        let tok = if ch == '-' && c.get(i + 1) == Some(&'-') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            Tok::Comment(c[start..i].iter().collect())
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < c.len() && !(c[i] == '*' && c[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(c.len());
            Tok::Comment(c[start..i].iter().collect())
        } else if matches!(ch, '\'' | '"' | '`') {
            i += 1;
            while i < c.len() {
                if c[i] == ch {
                    // A doubled quote is an escaped quote inside the string.
                    if c.get(i + 1) == Some(&ch) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i = (i + 1).min(c.len());
            Tok::Lit(c[start..i].iter().collect())
        } else if ch.is_ascii_digit() {
            while i < c.len() && (c[i].is_ascii_alphanumeric() || c[i] == '.') {
                i += 1;
            }
            Tok::Lit(c[start..i].iter().collect())
        } else if ch.is_alphabetic() || ch == '_' || ch == '$' || ch == '@' {
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$' || c[i] == '@') {
                i += 1;
            }
            Tok::Word(c[start..i].iter().collect())
        } else {
            i += 1;
            match ch {
                ',' => Tok::Comma,
                ';' => Tok::Semi,
                '(' => Tok::Open,
                ')' => Tok::Close,
                '.' => Tok::Dot,
                _ => {
                    while i < c.len() && "<>=!|:+-*/%&^~".contains(c[i]) && !(c[i] == '-' && c.get(i + 1) == Some(&'-')) {
                        i += 1;
                    }
                    Tok::Op(c[start..i].iter().collect())
                }
            }
        };
        out.push(tok);
    }
    out
}

const CLAUSES: &[&str] = &[
    "SELECT", "FROM", "WHERE", "HAVING", "LIMIT", "OFFSET", "UNION", "EXCEPT", "INTERSECT", "VALUES", "SET",
    "RETURNING", "INSERT", "UPDATE", "DELETE", "WITH", "WINDOW",
];
const JOIN_MODS: &[&str] = &["LEFT", "RIGHT", "INNER", "FULL", "CROSS", "NATURAL"];

struct Level {
    /// Indent of this level's clauses.
    base: usize,
    /// Inside a list clause (SELECT / SET / GROUP BY / ORDER BY): commas break lines.
    list: bool,
    /// Inside WHERE / ON / HAVING: AND / OR break lines.
    cond: bool,
    /// This bracket holds a subquery.
    sub: bool,
}

pub fn format_sql(sql: &str) -> String {
    let toks = tokens(sql);
    let up = |t: &Tok| match t {
        Tok::Word(w) => w.to_ascii_uppercase(),
        _ => String::new(),
    };
    let mut out = String::new();
    let mut levels = vec![Level { base: 0, list: false, cond: false, sub: true }];
    let mut prev: Option<Tok> = None;
    let mut after_select = false;
    let mut between = false;
    let newline = |out: &mut String, n: usize| {
        while out.ends_with(' ') {
            out.pop();
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&"    ".repeat(n));
    };
    for (k, t) in toks.iter().enumerate() {
        let w = up(t);
        let next_w = toks.get(k + 1).map(up).unwrap_or_default();
        let lvl = levels.len() - 1;
        let base = levels[lvl].base;
        // Where does this token start?
        let mut broke = false;
        if let Tok::Word(_) = t {
            let is_clause = CLAUSES.contains(&w.as_str())
                || ((w == "GROUP" || w == "ORDER" || w == "PARTITION") && next_w == "BY" && levels[lvl].sub)
                || (JOIN_MODS.contains(&w.as_str()) && (next_w == "JOIN" || next_w == "OUTER"))
                || (w == "JOIN" && !prev.as_ref().map(up).is_some_and(|p| JOIN_MODS.contains(&p.as_str()) || p == "OUTER"))
                || (w == "ON" && next_w != "CONFLICT" && levels[lvl].sub && !matches!(prev.as_ref().map(up).as_deref(), Some("DO")));
            // "UNION ALL", "INSERT INTO", "DELETE FROM": the second word stays on the line.
            let glued = matches!(prev.as_ref().map(up).as_deref(), Some("UNION" | "INSERT" | "DELETE"))
                && matches!(w.as_str(), "ALL" | "INTO" | "FROM");
            if is_clause && levels[lvl].sub && !glued {
                newline(&mut out, base);
                broke = true;
                levels[lvl].list = matches!(w.as_str(), "SELECT" | "SET" | "GROUP" | "ORDER");
                levels[lvl].cond = matches!(w.as_str(), "WHERE" | "ON" | "HAVING");
                after_select = w == "SELECT";
            } else if (w == "AND" || w == "OR") && levels[lvl].cond {
                if w == "AND" && between {
                    between = false;
                } else {
                    newline(&mut out, base + 1);
                    broke = true;
                }
            } else if after_select && !matches!(w.as_str(), "DISTINCT" | "ALL" | "TOP") {
                newline(&mut out, base + 1);
                broke = true;
                after_select = false;
            }
            if w == "BETWEEN" {
                between = true;
            }
        } else if after_select && !matches!(t, Tok::Comment(_)) {
            newline(&mut out, base + 1);
            broke = true;
            after_select = false;
        }
        // Spacing before the token.
        if !broke && !out.is_empty() && !out.ends_with('\n') && !out.ends_with(' ') {
            let tight_before = matches!(t, Tok::Comma | Tok::Semi | Tok::Close | Tok::Dot)
                || matches!(t, Tok::Op(o) if o == "::")
                || matches!(prev, Some(Tok::Open | Tok::Dot))
                || matches!(&prev, Some(Tok::Op(o)) if o == "::")
                // Function call: name directly followed by "(".
                || (matches!(t, Tok::Open)
                    && matches!(&prev, Some(Tok::Word(p)) if !KEYWORDS.contains(&p.to_ascii_uppercase().as_str())
                        || ["COUNT", "SUM", "AVG", "MIN", "MAX", "ROUND", "COALESCE", "CAST", "EXISTS", "OVER", "FILTER"]
                            .contains(&p.to_ascii_uppercase().as_str())));
            if !tight_before {
                out.push(' ');
            }
        }
        // The token itself.
        match t {
            Tok::Word(s) => out.push_str(if KEYWORDS.contains(&w.as_str()) { &w } else { s }),
            Tok::Lit(s) | Tok::Op(s) => out.push_str(s),
            Tok::Comment(s) => {
                out.push_str(s);
                if s.starts_with("--") {
                    newline(&mut out, base + usize::from(levels[lvl].list || levels[lvl].cond));
                }
            }
            Tok::Comma => {
                out.push(',');
                if levels[lvl].list {
                    newline(&mut out, base + 1);
                }
            }
            Tok::Semi => {
                out.push_str(";\n\n");
                levels.truncate(1);
                levels[0] = Level { base: 0, list: false, cond: false, sub: true };
                after_select = false;
            }
            Tok::Open => {
                out.push('(');
                let sub = matches!(next_w.as_str(), "SELECT" | "WITH");
                let inner = if sub { base + 1 + usize::from(levels[lvl].list || levels[lvl].cond) } else { base };
                levels.push(Level { base: inner, list: false, cond: false, sub });
            }
            Tok::Close => {
                if levels.len() > 1 {
                    let l = levels.pop().unwrap();
                    if l.sub {
                        let outer = levels.last().unwrap();
                        newline(&mut out, outer.base + usize::from(outer.list || outer.cond));
                    }
                }
                out.push(')');
            }
            Tok::Dot => out.push('.'),
        }
        prev = Some(t.clone());
    }
    let mut s = out.trim_end().to_string();
    s = s.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_common_queries() {
        assert_eq!(
            format_sql("select a,b from t where x=1 and y between 1 and 5 order by a desc"),
            "SELECT\n    a,\n    b\nFROM t\nWHERE x = 1\n    AND y BETWEEN 1 AND 5\nORDER BY a DESC\n"
        );
        assert_eq!(
            format_sql("select c.name, count(*) from customers c left join orders o on o.cid=c.id group by c.name;"),
            "SELECT\n    c.name,\n    COUNT(*)\nFROM customers c\nLEFT JOIN orders o\nON o.cid = c.id\nGROUP BY c.name;\n"
        );
        // Strings and comments are untouched; subqueries are indented.
        let f = format_sql("select 'it''s, fine' as s -- note\nfrom t where id in (select id from u)");
        assert!(f.contains("'it''s, fine' AS s -- note"), "{f}");
        assert!(f.contains("IN (\n        SELECT\n            id\n        FROM u\n    )"), "{f}");
        assert_eq!(format_sql("update t set a=1,b='x' where id=2"), "UPDATE t\nSET a = 1,\n    b = 'x'\nWHERE id = 2\n");
        assert_eq!(format_sql("select x::int from t"), "SELECT\n    x::INT\nFROM t\n");
    }
}
