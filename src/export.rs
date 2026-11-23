//! Export a result as Excel, JSON or SQL INSERT statements.

use crate::db::Kind;

pub type Rows = Vec<Vec<Option<String>>>;

/// Looks like a plain number (no leading zeros like zip codes "0123").
fn numeric(s: &str) -> Option<f64> {
    let t = s.strip_prefix('-').unwrap_or(s);
    let int = t.split('.').next().unwrap_or("");
    let ok = !t.is_empty()
        && t.chars().all(|c| c.is_ascii_digit() || c == '.')
        && t.matches('.').count() <= 1
        && !int.is_empty()
        && !(int.len() > 1 && int.starts_with('0'))
        && !t.ends_with('.');
    if ok { s.parse().ok() } else { None }
}

/// `[{"col": value, …}, …]`; numbers stay numbers, NULL becomes null.
pub fn to_json(cols: &[String], rows: &Rows) -> String {
    use serde_json::{Map, Number, Value};
    let arr: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut m = Map::new();
            for (c, v) in cols.iter().zip(r) {
                let val = match v {
                    None => Value::Null,
                    Some(s) => numeric(s).and_then(Number::from_f64).map(|n| {
                        // Keep integers looking like integers.
                        if !s.contains('.') { s.parse::<i64>().map(Value::from).unwrap_or(Value::Number(n)) } else { Value::Number(n) }
                    }).unwrap_or_else(|| Value::String(s.clone())),
                };
                m.insert(c.clone(), val);
            }
            Value::Object(m)
        })
        .collect();
    serde_json::to_string_pretty(&Value::Array(arr)).unwrap_or_default()
}

/// One `INSERT INTO table (…) VALUES (…);` per row.
pub fn to_inserts(cols: &[String], rows: &Rows, kind: Kind, table: &str) -> String {
    let names = cols.iter().map(|c| kind.ident(c)).collect::<Vec<_>>().join(", ");
    rows.iter()
        .map(|r| {
            let vals = r
                .iter()
                .map(|v| match v.as_deref().and_then(numeric) {
                    Some(_) => v.clone().unwrap_or_default(),
                    None => kind.literal(v),
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("INSERT INTO {table} ({names}) VALUES ({vals});\n")
        })
        .collect()
}

/// An .xlsx workbook: bold header row, numbers as numbers, columns sized to fit.
pub fn to_xlsx(cols: &[String], rows: &Rows, path: &std::path::Path) -> Result<(), String> {
    use rust_xlsxwriter::{Format, Workbook};
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    let bold = Format::new().set_bold();
    let e = |e: rust_xlsxwriter::XlsxError| e.to_string();
    for (c, name) in cols.iter().enumerate() {
        ws.write_string_with_format(0, c as u16, name, &bold).map_err(e)?;
    }
    for (r, row) in rows.iter().enumerate() {
        let r = r as u32 + 1;
        for (c, v) in row.iter().enumerate() {
            let c = c as u16;
            match v {
                None => {}
                Some(s) => match numeric(s) {
                    Some(n) => ws.write_number(r, c, n).map(|_| ()).map_err(e)?,
                    None => ws.write_string(r, c, s).map(|_| ()).map_err(e)?,
                },
            }
        }
    }
    ws.set_freeze_panes(1, 0).map_err(e)?;
    ws.autofit();
    wb.save(path).map_err(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exports() {
        let cols = vec!["id".to_string(), "name".into(), "zip".into()];
        let rows: Rows = vec![vec![Some("1".into()), Some("O'Neil".into()), Some("0123".into())], vec![Some("2.5".into()), None, Some("9".into())]];
        let j = to_json(&cols, &rows);
        assert!(j.contains("\"id\": 1,") && j.contains("\"zip\": \"0123\"") && j.contains("\"name\": null") && j.contains("2.5"), "{j}");
        let s = to_inserts(&cols, &rows, Kind::Postgres, "\"people\"");
        assert_eq!(s.lines().next().unwrap(), "INSERT INTO \"people\" (\"id\", \"name\", \"zip\") VALUES (1, 'O''Neil', '0123');");
        assert!(s.contains("VALUES (2.5, NULL, 9);"));
        let p = std::env::temp_dir().join("rustdb-export-test.xlsx");
        to_xlsx(&cols, &rows, &p).unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() > 1000);
    }
}
