//! Zero-dependency CSV/TSV numeric column extractor for paper source-data deposits.

use crate::paper_review::rng::infer_decimals;

/// One extracted numeric column from a tabular source-data deposit.
#[derive(Clone, Debug, PartialEq)]
pub struct NumericColumn {
    pub name: String,
    pub values: Vec<f64>,
    pub decimals: u32,
}

fn detect_delimiter(first_line: &str) -> char {
    let tabs = first_line.matches('\t').count();
    let commas = first_line.matches(',').count();
    let semis = first_line.matches(';').count();
    if tabs >= commas && tabs >= semis && tabs > 0 {
        '\t'
    } else if semis > commas {
        ';'
    } else {
        ','
    }
}

fn split_record(line: &str, delim: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == delim {
            fields.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    fields.push(cur.trim().to_owned());
    fields
}

/// True when `values` is a trivial sequential index (`0,1,2,...` or `1,2,3,...`
/// or constant arithmetic ramp) that should not be scanned as measured data.
fn is_trivial_arithmetic_ramp(values: &[f64]) -> bool {
    if values.len() < 3 {
        return true;
    }
    let step = values[1] - values[0];
    values
        .windows(2)
        .all(|w| ((w[1] - w[0]) - step).abs() <= 1e-9 * (step.abs() + 1.0))
}

/// Extract non-trivial numeric columns from CSV/TSV text.
pub fn extract_numeric_columns(text: &str) -> Vec<NumericColumn> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let delim = detect_delimiter(lines[0]);
    let rows: Vec<Vec<String>> = lines.iter().map(|l| split_record(l, delim)).collect();
    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if ncols == 0 {
        return Vec::new();
    }

    // Treat row 0 as header if any cell fails to parse as f64.
    let has_header = rows[0].iter().any(|c| c.parse::<f64>().is_err());
    let (headers, data_rows): (Vec<String>, &[Vec<String>]) = if has_header {
        let mut h = rows[0].clone();
        while h.len() < ncols {
            h.push(format!("col_{}", h.len()));
        }
        (h, &rows[1..])
    } else {
        ((0..ncols).map(|i| format!("col_{i}")).collect(), &rows[..])
    };

    let mut out = Vec::new();
    for col in 0..ncols {
        let mut raw_tokens = Vec::new();
        let mut values = Vec::new();
        for row in data_rows {
            if let Some(cell) = row.get(col) {
                let s = cell.trim();
                if let Ok(v) = s.parse::<f64>() {
                    if v.is_finite() {
                        raw_tokens.push(s);
                        values.push(v);
                    }
                }
            }
        }
        if values.len() < 4 || is_trivial_arithmetic_ramp(&values) {
            continue;
        }
        let decimals = infer_decimals(&raw_tokens);
        let name = if headers[col].is_empty() {
            format!("col_{col}")
        } else {
            headers[col].clone()
        };
        out.push(NumericColumn {
            name,
            values,
            decimals,
        });
    }
    out
}
