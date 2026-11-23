//! Query plans from EXPLAIN, read into one tree for every engine.

use crate::db::{Kind, QueryResult};
use serde_json::Value;

#[derive(Debug, Default, Clone)]
pub struct PlanNode {
    /// "Seq Scan on orders", "Nested loop", "SCAN customers"…
    pub label: String,
    /// Conditions, index used, join type…
    pub detail: Vec<String>,
    /// Estimated cost (engine units) — PostgreSQL total cost, MySQL prefix cost.
    pub cost: Option<f64>,
    pub rows: Option<f64>,
    /// Actual time in ms (EXPLAIN ANALYZE only).
    pub time_ms: Option<f64>,
    pub children: Vec<PlanNode>,
}

impl PlanNode {
    pub fn max_cost(&self) -> f64 {
        self.children.iter().map(PlanNode::max_cost).fold(self.cost.unwrap_or(0.0), f64::max)
    }
    pub fn max_time(&self) -> f64 {
        self.children.iter().map(PlanNode::max_time).fold(self.time_ms.unwrap_or(0.0), f64::max)
    }
}

/// The EXPLAIN statement for this engine. `analyze` really runs the query (only offered for reads).
pub fn explain_sql(kind: Kind, sql: &str, analyze: bool) -> String {
    let body = sql.trim().trim_end_matches(';');
    match (kind, analyze) {
        (Kind::Postgres, false) => format!("EXPLAIN (FORMAT JSON) {body}"),
        (Kind::Postgres, true) => format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {body}"),
        (Kind::MySql, false) => format!("EXPLAIN FORMAT=JSON {body}"),
        (Kind::MySql, true) => format!("EXPLAIN ANALYZE {body}"),
        (Kind::Sqlite, _) => format!("EXPLAIN QUERY PLAN {body}"),
    }
}

/// Read the EXPLAIN result into a tree.
pub fn parse(kind: Kind, r: &QueryResult) -> Result<PlanNode, String> {
    let cell = |row: usize, col: usize| r.rows.get(row).and_then(|x| x.get(col)).cloned().flatten();
    match kind {
        Kind::Sqlite => {
            // Rows: id, parent, notused, detail.
            let items: Vec<(i64, i64, String)> = r
                .rows
                .iter()
                .map(|x| {
                    let n = |i: usize| x.get(i).cloned().flatten().and_then(|s| s.parse().ok()).unwrap_or(0);
                    (n(0), n(1), x.get(3).cloned().flatten().unwrap_or_default())
                })
                .collect();
            fn build(parent: i64, items: &[(i64, i64, String)]) -> Vec<PlanNode> {
                items
                    .iter()
                    .filter(|i| i.1 == parent)
                    .map(|(id, _, d)| PlanNode { label: d.clone(), children: build(*id, items), ..Default::default() })
                    .collect()
            }
            Ok(PlanNode { label: "Query plan".into(), children: build(0, &items), ..Default::default() })
        }
        Kind::Postgres => {
            let text = (0..r.rows.len()).filter_map(|i| cell(i, 0)).collect::<Vec<_>>().join("\n");
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("Unexpected EXPLAIN output: {e}"))?;
            let plan = v.get(0).and_then(|p| p.get("Plan")).ok_or("No plan in the EXPLAIN output.")?;
            let mut root = pg_node(plan);
            if let Some(t) = v.get(0).and_then(|p| p.get("Execution Time")).and_then(Value::as_f64) {
                root.detail.insert(0, format!("Execution time: {t:.2} ms"));
            }
            Ok(root)
        }
        Kind::MySql => {
            let text = cell(0, 0).unwrap_or_default();
            match serde_json::from_str::<Value>(&text) {
                Ok(v) => Ok(my_node("query_block", v.get("query_block").unwrap_or(&v))),
                // EXPLAIN ANALYZE gives an indented text tree.
                Err(_) => Ok(text_tree(&text)),
            }
        }
    }
}

fn pg_node(p: &Value) -> PlanNode {
    let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
    let f = |k: &str| p.get(k).and_then(Value::as_f64);
    let mut label = s("Node Type").unwrap_or_else(|| "?".into());
    if let Some(j) = s("Join Type") {
        label = format!("{j} {label}");
    }
    if let Some(rel) = s("Relation Name") {
        label += &format!(" on {rel}");
        if let Some(a) = s("Alias").filter(|a| *a != rel) {
            label += &format!(" {a}");
        }
    }
    if let Some(i) = s("Index Name") {
        label += &format!(" using {i}");
    }
    let mut detail = vec![];
    for k in ["Index Cond", "Filter", "Hash Cond", "Merge Cond", "Join Filter", "Recheck Cond", "Sort Key", "Group Key"] {
        match p.get(k) {
            Some(Value::String(v)) => detail.push(format!("{k}: {v}")),
            Some(Value::Array(a)) => {
                detail.push(format!("{k}: {}", a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")))
            }
            _ => {}
        }
    }
    if let Some(n) = f("Rows Removed by Filter") {
        detail.push(format!("Rows removed by filter: {n}"));
    }
    let loops = f("Actual Loops").unwrap_or(1.0);
    PlanNode {
        label,
        detail,
        cost: f("Total Cost"),
        rows: f("Actual Rows").or(f("Plan Rows")),
        time_ms: f("Actual Total Time").map(|t| t * loops),
        children: p.get("Plans").and_then(Value::as_array).map(|a| a.iter().map(pg_node).collect()).unwrap_or_default(),
    }
}

fn my_node(key: &str, v: &Value) -> PlanNode {
    let num = |x: Option<&Value>| x.and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok())));
    let mut n = PlanNode::default();
    if let Some(t) = v.get("table_name").and_then(Value::as_str) {
        let access = v.get("access_type").and_then(Value::as_str).unwrap_or("");
        n.label = format!("{} on {t}", access_label(access));
        if let Some(k) = v.get("key").and_then(Value::as_str) {
            n.detail.push(format!("Index: {k}"));
        }
        if let Some(c) = v.get("attached_condition").and_then(Value::as_str) {
            n.detail.push(format!("Condition: {c}"));
        }
        n.rows = num(v.get("rows_produced_per_join")).or(num(v.get("rows_examined_per_scan")));
    } else {
        n.label = pretty(key);
    }
    let cost = v.get("cost_info");
    n.cost = num(cost.and_then(|c| c.get("prefix_cost"))).or(num(cost.and_then(|c| c.get("query_cost"))));
    if let Value::Object(m) = v {
        for (k, child) in m {
            match child {
                Value::Object(_) if k != "cost_info" && k != "table" => n.children.push(my_node(k, child)),
                Value::Object(_) if k == "table" => n.children.push(my_node(k, child)),
                Value::Array(a) if a.iter().any(Value::is_object) => {
                    // e.g. "nested_loop": [{"table": …}, …] becomes a "Nested loop" step with the tables under it.
                    let mut group = PlanNode { label: pretty(k), ..Default::default() };
                    for x in a {
                        let (ck, cv) = match x.as_object().and_then(|o| o.iter().next()) {
                            Some((ck, cv)) if x.as_object().map(|o| o.len()) == Some(1) => (ck.as_str(), cv),
                            _ => (k.as_str(), x),
                        };
                        if cv.is_object() {
                            group.children.push(my_node(ck, cv));
                        }
                    }
                    n.children.push(group);
                }
                _ => {}
            }
        }
    }
    // A wrapper with one table child reads better as that table.
    if n.children.len() == 1 && n.label == "Table" {
        return n.children.pop().unwrap();
    }
    n
}

/// "nested_loop" → "Nested loop".
fn pretty(key: &str) -> String {
    let s = key.replace('_', " ");
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn access_label(a: &str) -> &'static str {
    match a {
        "ALL" => "Full table scan",
        "index" => "Full index scan",
        "range" => "Index range scan",
        "ref" | "eq_ref" => "Index lookup",
        "const" | "system" => "Constant lookup",
        _ => "Access",
    }
}

/// Indented text ("-> Nested loop …") into a tree.
fn text_tree(text: &str) -> PlanNode {
    let mut root = PlanNode { label: "Query plan".into(), ..Default::default() };
    let mut stack: Vec<(usize, Vec<usize>)> = vec![]; // (indent, path)
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let indent = line.len() - line.trim_start().len();
        let label = line.trim().trim_start_matches("-> ").to_string();
        let time = label.split("actual time=").nth(1).and_then(|s| s.split("..").nth(1)).and_then(|s| s.split_whitespace().next()).and_then(|s| s.parse().ok());
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        let path = stack.last().map(|s| s.1.clone()).unwrap_or_default();
        let mut parent = &mut root;
        for &i in &path {
            parent = &mut parent.children[i];
        }
        parent.children.push(PlanNode { label, time_ms: time, ..Default::default() });
        let mut p = path;
        p.push(parent.children.len() - 1);
        stack.push((indent, p));
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    fn qr(rows: Vec<Vec<&str>>) -> QueryResult {
        QueryResult { rows: rows.into_iter().map(|r| r.into_iter().map(|s| Some(s.to_string())).collect()).collect(), ..Default::default() }
    }
    #[test]
    fn reads_plans() {
        let pg = r#"[{"Plan":{"Node Type":"Hash Join","Join Type":"Inner","Total Cost":40.5,"Plan Rows":100,"Hash Cond":"(o.cid = c.id)",
            "Plans":[{"Node Type":"Seq Scan","Relation Name":"orders","Alias":"o","Total Cost":20.0,"Plan Rows":60},
                     {"Node Type":"Hash","Total Cost":10.0,"Plans":[{"Node Type":"Index Scan","Relation Name":"customers","Index Name":"pk","Total Cost":9.0}]}]}}]"#;
        let p = parse(Kind::Postgres, &qr(vec![vec![pg]])).unwrap();
        assert_eq!(p.label, "Inner Hash Join");
        assert_eq!(p.children[0].label, "Seq Scan on orders o");
        assert_eq!(p.children[1].children[0].label, "Index Scan on customers using pk");
        assert_eq!(p.max_cost(), 40.5);

        let s = parse(Kind::Sqlite, &qr(vec![vec!["2", "0", "0", "SCAN c"], vec!["5", "0", "0", "SEARCH o USING INDEX i (cid=?)"], vec!["9", "5", "0", "USE TEMP B-TREE"]])).unwrap();
        assert_eq!((s.children.len(), s.children[1].children[0].label.as_str()), (2, "USE TEMP B-TREE"));

        let my = r#"{"query_block":{"cost_info":{"query_cost":"12.5"},"nested_loop":[{"table":{"table_name":"c","access_type":"ALL","rows_examined_per_scan":10,"cost_info":{"prefix_cost":"1.5"}}},{"table":{"table_name":"o","access_type":"ref","key":"idx","cost_info":{"prefix_cost":"12.5"}}}]}}"#;
        let m = parse(Kind::MySql, &qr(vec![vec![my]])).unwrap();
        assert_eq!(m.cost, Some(12.5));
        let leaves: Vec<_> = m.children[0].children.iter().map(|c| c.label.clone()).collect();
        assert_eq!(leaves, ["Full table scan on c", "Index lookup on o"]);

        let t = text_tree("-> Nested loop  (actual time=0.1..2.5 rows=3)\n    -> Table scan on c  (actual time=0.05..0.2 rows=3)");
        assert_eq!((t.children[0].time_ms, t.children[0].children.len()), (Some(2.5), 1));
    }
}
