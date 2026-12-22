use clap::ValueEnum;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use super::error::{Result, other};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Text,
    Table,
}

pub struct Response {
    pub value: Value,
    pub text: Option<String>,
}

pub fn render(title: &str, response: Response, format: OutputFormat) -> Result<String> {
    Ok(match format {
        OutputFormat::Json => {
            let mut out = serde_json::to_string_pretty(&response.value)
                .map_err(|error| other(error.to_string()))?;
            out.push('\n');
            out
        }
        OutputFormat::Text => match response.text {
            Some(text) => text,
            None => {
                let mut out = String::new();
                text(&response.value, None, &mut out);
                out
            }
        },
        OutputFormat::Table => {
            let mut out = String::new();
            table(title, &response.value, &mut out);
            out
        }
    })
}

/// Strips ANSI CSI/OSC/Fe escape sequences from `input`.
pub fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '\u{001b}' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('\u{0040}'..='\u{007e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{0007}' {
                        break;
                    }
                    if next == '\u{001b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(next) if ('\u{0040}'..='\u{005f}').contains(&next) => {
                chars.next();
            }
            _ => {}
        }
    }
    out
}

/// Sanitizes a single line for terminal display (replacing tabs with 4 spaces and removing
/// remaining C0/C1 control characters).
pub fn sanitize_inline(input: &str) -> String {
    let stripped = strip_ansi_escapes(input);
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if ch == '\t' {
            out.push_str("    ");
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn sanitize_tsv_field(input: &str) -> String {
    let stripped = strip_ansi_escapes(input);
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if matches!(ch, '\t' | '\n' | '\r') {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn raw_scalar(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(string) => string.clone(),
        other => other.to_string(),
    }
}

fn text_scalar(value: &Value) -> String {
    sanitize_tsv_field(&raw_scalar(value))
}

fn is_scalar(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn is_non_empty_scalar_array(value: &Value) -> bool {
    matches!(value, Value::Array(items) if !items.is_empty() && items.iter().all(is_scalar))
}

fn line(label: Option<&str>, values: Vec<String>, out: &mut String) {
    let mut fields = Vec::new();
    if let Some(label) = label {
        fields.push(sanitize_tsv_field(label).to_uppercase());
    }
    fields.extend(values);
    out.push_str(&fields.join("\t"));
    out.push('\n');
}

fn text(value: &Value, label: Option<&str>, out: &mut String) {
    match value {
        Value::Object(map) => {
            let scalars: Vec<String> = map
                .values()
                .filter(|value| is_scalar(value))
                .map(text_scalar)
                .collect();
            if !scalars.is_empty() {
                line(label, scalars, out);
            }
            for (key, value) in map.iter().filter(|(_, value)| !is_scalar(value)) {
                text(value, Some(key), out);
            }
        }
        Value::Array(items) if items.is_empty() => {}
        Value::Array(items) if items.iter().all(is_scalar) => {
            line(label, items.iter().map(text_scalar).collect(), out);
        }
        Value::Array(items) => {
            for item in items {
                text(item, label, out);
            }
        }
        value => line(label, vec![text_scalar(value)], out),
    }
}

fn cell_lines(value: &Value) -> Vec<String> {
    let rendered = match value {
        Value::Array(items) => items.iter().map(raw_scalar).collect::<Vec<_>>().join("\n"),
        value => raw_scalar(value),
    };
    let stripped = strip_ansi_escapes(&rendered).replace("\r\n", "\n");
    let lines: Vec<String> = stripped
        .split('\n')
        .map(|part| {
            let mut clean = String::with_capacity(part.len());
            for ch in part.chars() {
                if ch == '\t' {
                    clean.push_str("    ");
                } else if !ch.is_control() {
                    clean.push(ch);
                }
            }
            clean
        })
        .collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

/// Measures the effective display width of `s` when preceded by an ASCII space.
/// Measuring `" {s}"` directly guarantees exact alignment even if `s` starts with a Unicode
/// combining mark, variation selector, or joiner.
fn width_after_space(s: &str) -> usize {
    let mut probe = String::with_capacity(s.len() + 1);
    probe.push(' ');
    probe.push_str(s);
    UnicodeWidthStr::width(probe.as_str()).saturating_sub(1)
}

fn pad_after_space(value: &str, width: usize) -> String {
    let actual = width_after_space(value);
    format!("{value}{}", " ".repeat(width.saturating_sub(actual)))
}

enum TableBlock {
    Empty {
        title: String,
    },
    KeyValue {
        title: String,
        rows: Vec<(String, Vec<String>)>,
        key_width: usize,
        min_value_width: usize,
    },
    Scalar {
        title: String,
        lines: Vec<String>,
        min_width: usize,
    },
}

impl TableBlock {
    fn min_inner_width(&self) -> usize {
        match self {
            Self::Empty { title } => width_after_space(title) + 2,
            Self::KeyValue {
                title,
                key_width,
                min_value_width,
                ..
            } => (*key_width + *min_value_width + 5).max(width_after_space(title) + 2),
            Self::Scalar {
                title, min_width, ..
            } => (*min_width + 2).max(width_after_space(title) + 2),
        }
    }

    fn render_with_inner(&self, inner: usize, out: &mut String) {
        let title = match self {
            Self::Empty { title } | Self::KeyValue { title, .. } | Self::Scalar { title, .. } => {
                title.as_str()
            }
        };
        let title_w = width_after_space(title);
        out.push_str(&format!("{}\n", "-".repeat(inner + 2)));
        let left = (inner - title_w) / 2;
        let right = inner - title_w - left;
        out.push_str(&format!(
            "|{}{}{}|\n",
            " ".repeat(left),
            title,
            " ".repeat(right)
        ));

        match self {
            Self::Empty { .. } => {
                out.push_str(&format!("{}\n", "-".repeat(inner + 2)));
            }
            Self::KeyValue {
                rows, key_width, ..
            } => {
                let value_width = inner - *key_width - 5;
                let border = format!(
                    "+{}+{}+\n",
                    "-".repeat(*key_width + 2),
                    "-".repeat(value_width + 2)
                );
                out.push_str(&border);
                for (key, lines) in rows {
                    for (index, line) in lines.iter().enumerate() {
                        let key_cell = if index == 0 { key.as_str() } else { "" };
                        out.push_str(&format!(
                            "| {} | {} |\n",
                            pad_after_space(key_cell, *key_width),
                            pad_after_space(line, value_width)
                        ));
                    }
                }
                out.push_str(&border);
            }
            Self::Scalar { lines, .. } => {
                let cell_width = inner - 2;
                let border = format!("+{}+\n", "-".repeat(cell_width + 2));
                out.push_str(&border);
                for line in lines {
                    out.push_str(&format!("| {} |\n", pad_after_space(line, cell_width)));
                }
                out.push_str(&border);
            }
        }
    }
}

fn collect_table_blocks(raw_title: &str, value: &Value, blocks: &mut Vec<TableBlock>) {
    let title = sanitize_inline(raw_title);
    match value {
        Value::Object(map) => {
            let rows: Vec<(String, Vec<String>)> = map
                .iter()
                .filter(|(_, value)| is_scalar(value) || is_non_empty_scalar_array(value))
                .map(|(key, value)| (sanitize_inline(key), cell_lines(value)))
                .collect();

            if rows.is_empty() {
                blocks.push(TableBlock::Empty { title });
            } else {
                let key_width = rows
                    .iter()
                    .map(|(key, _)| width_after_space(key))
                    .max()
                    .unwrap_or(0);
                let min_value_width = rows
                    .iter()
                    .flat_map(|(_, lines)| lines.iter().map(|l| width_after_space(l)))
                    .max()
                    .unwrap_or(0);
                blocks.push(TableBlock::KeyValue {
                    title,
                    rows,
                    key_width,
                    min_value_width,
                });
            }

            for (key, child) in map.iter().filter(|(_, child)| match child {
                Value::Object(_) => true,
                Value::Array(items) => !items.is_empty() && !items.iter().all(is_scalar),
                _ => false,
            }) {
                collect_table_blocks(key, child, blocks);
            }
        }
        Value::Array(items) if items.is_empty() => {
            blocks.push(TableBlock::Empty { title });
        }
        Value::Array(items) if !items.iter().all(is_scalar) => {
            for item in items {
                collect_table_blocks(&title, item, blocks);
            }
        }
        value => {
            let lines = cell_lines(value);
            let min_width = lines
                .iter()
                .map(|l| width_after_space(l))
                .max()
                .unwrap_or(0);
            blocks.push(TableBlock::Scalar {
                title,
                lines,
                min_width,
            });
        }
    }
}

fn table(title: &str, value: &Value, out: &mut String) {
    let mut blocks = Vec::new();
    collect_table_blocks(title, value, &mut blocks);
    let global_inner = blocks
        .iter()
        .map(TableBlock::min_inner_width)
        .max()
        .unwrap_or(2);
    for block in &blocks {
        block.render_with_inner(global_inner, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    #[test]
    fn text_puts_scalars_on_one_line_and_lists_under_their_key() {
        let value = json!({
            "Channel": "email",
            "Sealed": false,
            "Attachments": [{"Path": "a.pdf", "Bytes": 3}],
            "To": ["a@example.com", "b@example.com"],
        });
        let mut out = String::new();
        text(&value, None, &mut out);
        assert_eq!(
            out,
            "email\tFalse\nATTACHMENTS\ta.pdf\t3\nTO\ta@example.com\tb@example.com\n"
        );
    }

    #[test]
    fn table_aligns_wide_characters() {
        let mut out = String::new();
        table("Review", &json!({"Body": "本文\nab"}), &mut out);
        let widths: Vec<usize> = out.lines().map(UnicodeWidthStr::width).collect();
        assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{out}");
    }

    #[test]
    fn empty_array_does_not_render_spurious_blank_scalar_row() {
        let rendered = render(
            "ListSessions",
            Response {
                value: json!({ "Sessions": [] }),
                text: None,
            },
            OutputFormat::Table,
        )
        .expect("render");
        assert!(
            !rendered.contains("| Sessions"),
            "empty array key must not appear as blank scalar row:\n{rendered}"
        );
        let widths: Vec<usize> = rendered.lines().map(UnicodeWidthStr::width).collect();
        assert_eq!(widths.len(), 3);
        assert!(widths.windows(2).all(|w| w[0] == w[1]), "{rendered}");

        let text_rendered = render(
            "ListSessions",
            Response {
                value: json!({ "Sessions": [] }),
                text: None,
            },
            OutputFormat::Text,
        )
        .expect("render text");
        assert!(text_rendered.is_empty());
    }

    #[test]
    fn table_sanitizes_ansi_escapes_and_control_characters() {
        let rendered = render(
            "Inspect\u{001b}[31mSession\u{001b}[0m",
            Response {
                value: json!({
                    "Cwd": "/tmp/\u{001b}[2Jevil\r\nnext\tcol\u{0007}\u{0085}",
                    "Status": "Running\rspoof",
                }),
                text: None,
            },
            OutputFormat::Table,
        )
        .expect("render");

        assert!(!rendered.contains('\u{001b}'));
        assert!(!rendered.contains('\r'));
        assert!(!rendered.contains('\u{0007}'));
        assert!(!rendered.contains('\u{0085}'));
        let widths: Vec<usize> = rendered.lines().map(UnicodeWidthStr::width).collect();
        assert!(widths.windows(2).all(|w| w[0] == w[1]), "{rendered}");
    }

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    fn gen_tricky_string(rng: &mut SplitMix64, max_tokens: usize) -> String {
        const TOKENS: &[&str] = &[
            "a",
            "Z",
            " ",
            "\t",
            "\n",
            "\r\n",
            "\r",
            "\u{0007}",
            "\u{001b}[31m",
            "\u{001b}[0m",
            "\u{001b}]0;title\u{0007}",
            "\u{0085}",
            "漢字",
            "かな",
            "🚀",
            "e\u{0301}",
            "\u{fe0f}",
            "-42:8",
        ];
        let count = rng.gen_range(max_tokens + 1);
        let mut s = String::new();
        for _ in 0..count {
            s.push_str(TOKENS[rng.gen_range(TOKENS.len())]);
        }
        s
    }

    fn gen_json_value(rng: &mut SplitMix64, depth: usize) -> Value {
        let choice = if depth == 0 {
            rng.gen_range(5)
        } else {
            rng.gen_range(9)
        };
        match choice {
            0 => Value::Null,
            1 => Value::Bool(rng.gen_range(2) == 0),
            2 => json!(rng.next_u64() as i64),
            3 | 4 => Value::String(gen_tricky_string(rng, 10)),
            5 => Value::Array(vec![]),
            6 => {
                let len = 1 + rng.gen_range(4);
                let items = (0..len)
                    .map(|_| Value::String(gen_tricky_string(rng, 6)))
                    .collect();
                Value::Array(items)
            }
            7 => {
                let len = 1 + rng.gen_range(3);
                let items = (0..len).map(|_| gen_json_value(rng, depth - 1)).collect();
                Value::Array(items)
            }
            _ => {
                let fields = rng.gen_range(5);
                let mut map = Map::new();
                for i in 0..fields {
                    let key = format!("K{i}_{}", gen_tricky_string(rng, 3));
                    map.insert(key, gen_json_value(rng, depth - 1));
                }
                Value::Object(map)
            }
        }
    }

    #[test]
    fn pbt_table_renderer_uniform_line_widths_and_control_sanitization() {
        let mut rng = SplitMix64(0x2026_1223_c0de_cafe);
        for case_idx in 0..500 {
            let title = format!("T_{}", gen_tricky_string(&mut rng, 4));
            let value = gen_json_value(&mut rng, 3);
            let rendered = render(
                &title,
                Response {
                    value: value.clone(),
                    text: None,
                },
                OutputFormat::Table,
            )
            .expect("table render must succeed");

            assert!(!rendered.is_empty(), "case {case_idx}: empty output");
            assert!(
                rendered.chars().all(|ch| ch == '\n' || !ch.is_control()),
                "case {case_idx}: control character leaked in output for {value:?}"
            );

            let widths: Vec<usize> = rendered.lines().map(UnicodeWidthStr::width).collect();
            assert!(
                widths.windows(2).all(|pair| pair[0] == pair[1]),
                "case {case_idx}: mismatched line widths {widths:?} for value={value:?}\n{rendered}"
            );
        }
    }
}
