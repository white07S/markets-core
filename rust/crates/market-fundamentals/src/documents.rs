//! The documents of a filing: which there are, and the rows of their tables.
//!
//! An earnings release is a page a company lays out as it likes. What is read here is only what
//! every layout has: rows, each a text and the numbers after it, under the rows of text above it.
#![expect(
    clippy::float_arithmetic,
    reason = "only turns the sign of a number and rounds none"
)]

use html5gum::{Token, Tokenizer};

/// A number of a row, with the decimals it is written with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Number {
    /// Its value.
    pub value: f64,
    /// Its decimals as written; 0 for a dash, which stands for zero.
    pub decimals: u8,
}

/// A row of a table that states amounts to the cent.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The text before its numbers.
    pub label: String,
    /// The rows of text above it, the nearest last.
    pub above: Vec<String>,
    /// Its numbers with two decimals or more, and its dashes, in order.
    pub numbers: Vec<Number>,
}

/// How many rows of text above a row are kept with it.
const ABOVE: usize = 3;

/// The tables' rows in cells and, outside them, the text: markup is read by a tokenizer of the
/// HTML standard, which takes any page.
fn cells(page: &str) -> (Vec<Vec<String>>, String) {
    let (mut rows, mut text) = (Vec::new(), String::new());
    let (mut row, mut cell): (Option<Vec<String>>, Option<String>) = (None, None);
    let mut hidden = false;
    let close_cell = |row: &mut Option<Vec<String>>, cell: &mut Option<String>| {
        if let (Some(row), Some(cell)) = (row.as_mut(), cell.take()) {
            row.push(cell.split_whitespace().collect::<Vec<_>>().join(" "));
        }
    };
    for token in Tokenizer::new(page) {
        let Ok(token) = token;
        match token {
            Token::StartTag(tag) => match tag.name.as_slice() {
                b"tr" => {
                    close_cell(&mut row, &mut cell);
                    rows.extend(row.replace(Vec::new()));
                }
                b"td" | b"th" => {
                    close_cell(&mut row, &mut cell);
                    cell = Some(String::new());
                }
                b"script" | b"style" => hidden = true,
                b"br" | b"p" | b"div" | b"li" => cell.as_mut().unwrap_or(&mut text).push('\n'),
                _ => {}
            },
            Token::EndTag(tag) => match tag.name.as_slice() {
                b"td" | b"th" => close_cell(&mut row, &mut cell),
                b"tr" | b"table" => {
                    close_cell(&mut row, &mut cell);
                    rows.extend(row.take());
                }
                b"script" | b"style" => hidden = false,
                _ => {}
            },
            Token::String(part) if !hidden => {
                let part = String::from_utf8_lossy(&part);
                cell.as_mut().unwrap_or(&mut text).push_str(&part);
            }
            Token::String(_)
            | Token::Comment(_)
            | Token::ProcessingInstruction(_)
            | Token::Doctype(_)
            | Token::Error(_) => {}
        }
    }
    close_cell(&mut row, &mut cell);
    rows.extend(row);
    (rows, text)
}

/// The documents a filing's index page lists: the type and the file name of each.
#[must_use]
pub fn listed(index: &str) -> Vec<(String, String)> {
    // Sequence, description, document (its name, and a note such as "iXBRL"), type, size.
    cells(index)
        .0
        .into_iter()
        .filter_map(|row| {
            let name = row.get(2)?.split(' ').next()?.to_owned();
            let kind = row.get(3)?.clone();
            let plain = name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
            (plain && !name.starts_with('.') && name.contains('.')).then_some((kind, name))
        })
        .collect()
}

/// The rows of a document that state amounts to the cent: of its tables, or in a document without
/// any, of its lines, whose columns stand apart by spaces.
#[must_use]
pub fn rows(page: &[u8]) -> Vec<Row> {
    let page = String::from_utf8_lossy(page);
    let (mut table, text) = cells(&page);
    if table.iter().all(Vec::is_empty) {
        table = text.lines().map(columns).collect();
    }
    let mut above: Vec<String> = Vec::new();
    let mut found = Vec::new();
    for cells in table {
        let (label, numbers) = read(&cells);
        if numbers.iter().any(|n| n.decimals >= 2) {
            let from = above.len().saturating_sub(ABOVE);
            found.push(Row {
                label,
                above: above.get(from..).unwrap_or_default().to_vec(),
                numbers,
            });
        } else if cells.iter().any(|cell| !cell.is_empty()) {
            above.push(cells.join(" "));
        }
    }
    found
}

/// A line of text as cells: columns stand two spaces apart, a dollar sign starts one, and so does
/// a number after another. Leaders (`....`) and rules (`----`) are gaps.
fn columns(line: &str) -> Vec<String> {
    let line = line.replace('\u{a0}', " ").replace(". .", "...");
    let mut cells: Vec<String> = vec![String::new()];
    let (mut before, mut spaces) = (' ', 0_usize);
    let mut rest = line.trim().chars().peekable();
    while let Some(c) = rest.next() {
        if matches!(c, '.' | '_' | '=' | '-') && rest.peek() == Some(&c) {
            let mut run = 1_usize;
            while rest.next_if_eq(&c).is_some() {
                run = run.saturating_add(1);
            }
            if run == 2 && c == '-' {
                // Two dashes stand for zero.
                cells.push("--".to_owned());
            }
            cells.push(String::new());
            spaces = 0;
            continue;
        }
        if c.is_whitespace() {
            spaces = spaces.saturating_add(1);
            continue;
        }
        let after_number = spaces > 0
            && (before.is_ascii_digit() || before == ')')
            && (c.is_ascii_digit() || matches!(c, '(' | '.' | '-'));
        if c == '$' || spaces >= 2 || after_number {
            cells.push(String::new());
        } else if spaces == 1
            && let Some(cell) = cells.last_mut()
            && !cell.is_empty()
        {
            cell.push(' ');
        }
        if c != '$'
            && let Some(cell) = cells.last_mut()
        {
            cell.push(c);
        }
        (before, spaces) = (c, 0);
    }
    cells
}

/// The text before a row's numbers, and its numbers with two decimals or more and its dashes. A
/// percentage is none, and a bracket in a cell of its own belongs to the number after it.
fn read(cells: &[String]) -> (String, Vec<Number>) {
    let (mut label, mut numbers): (Vec<&str>, Vec<Number>) = (Vec::new(), Vec::new());
    let mut minus = false;
    for cell in cells.iter().map(|cell| cell.trim()) {
        if cell.contains('(') && cell.chars().all(|c| matches!(c, '$' | '(' | ' ')) {
            minus = true;
            continue;
        }
        if cell.ends_with('%') {
            if cell.chars().all(|c| matches!(c, '%' | ')' | ' ')) {
                numbers.pop();
            }
            continue;
        }
        if cell.chars().all(|c| matches!(c, '$' | ')' | '*' | ' ')) {
            continue;
        }
        let Some(mut number) = number(cell) else {
            if numbers.is_empty() {
                label.push(cell);
                // "Diluted ($" before "0.04)".
                let open = cell.trim_end_matches(['$', ' ']);
                minus = open.ends_with('(');
            }
            continue;
        };
        if minus && number.value > 0.0 {
            number.value = -number.value;
        }
        minus = false;
        if number.decimals >= 2 || number.value == 0.0 {
            numbers.push(number);
        }
    }
    (label.join(" "), numbers)
}

fn is_dash(c: char) -> bool {
    // The last is what a byte outside UTF-8 becomes: in an old page, its dash.
    matches!(c, '-' | '\u{2012}'..='\u{2015}' | '\u{2212}' | '\u{fffd}')
}

/// The number a cell holds: `1.24`, `$(0.12)`, `1,204.50 (a)`, or a dash for zero.
fn number(cell: &str) -> Option<Number> {
    let start = cell.find(|c: char| !(matches!(c, '$' | '(' | ' ') || is_dash(c)));
    let Some(start) = start else {
        let dashes = cell.chars().filter(|&c| is_dash(c)).count();
        return (1..=3).contains(&dashes).then_some(Number {
            value: 0.0,
            decimals: 0,
        });
    };
    let (sign, rest) = cell.split_at_checked(start)?;
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, ',' | '.')))
        .unwrap_or(rest.len());
    let (digits, note) = rest.split_at_checked(end)?;
    let (whole, decimals) = digits.split_once('.').unwrap_or((digits, ""));
    let grouped = whole.split(',').skip(1).all(|group| group.len() == 3);
    if digits.is_empty() || !grouped || decimals.contains(['.', ',']) || whole.len() > 15 {
        return None;
    }
    // After it a closing bracket, and a note's mark: "(a)", "*".
    let note = note.trim_start_matches([')', ' ']);
    let mark = note.trim_matches(['(', ')', '*', ' ']);
    if mark.chars().count() > 1 || (!mark.is_empty() && !note.contains(')')) {
        return None;
    }
    let value: f64 = format!("{}.{decimals}0", whole.replace(',', "")).parse().ok()?;
    let negative = sign.chars().any(|c| c == '(' || is_dash(c));
    Some(Number {
        value: if negative { -value } else { value },
        decimals: u8::try_from(decimals.len()).ok()?,
    })
}
