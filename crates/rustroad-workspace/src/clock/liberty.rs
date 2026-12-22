// SPDX-License-Identifier: Apache-2.0
//! Bounded Liberty subset for automatic clock-root discovery.
#![deny(unsafe_code)]

use super::{Result, fail};

/// Accept only an input literal with parentheses and unary negations. A
/// compound function, unknown symbol or constant is not evidence of a buffer.
fn polarity(mut expr: &str, input: &str) -> Option<bool> {
    let mut inverted = false;
    let mut depth = 0usize;
    loop {
        expr = expr.trim_start();
        if let Some(tail) = expr.strip_prefix(['!', '~']) {
            inverted = !inverted;
            expr = tail;
        } else if let Some(tail) = expr.strip_prefix('(') {
            depth += 1;
            expr = tail;
        } else {
            break;
        }
    }
    for ch in expr.strip_prefix(input)?.chars() {
        match ch {
            ')' => depth = depth.checked_sub(1)?,
            '\'' => inverted = !inverted,
            c if c.is_ascii_whitespace() => {}
            _ => return None,
        }
    }
    (depth == 0).then_some(inverted)
}

fn argument<'a>(header: &'a str, kind: &str) -> Option<&'a str> {
    let (name, args) = header.split_once('(')?;
    if name.trim() != kind {
        return None;
    }
    Some(args.trim().strip_suffix(')')?.trim().trim_matches('"'))
}

/// Scan statements without interpreting delimiters inside comments or strings.
/// Keep only the selected cell's two signal pins, never unrelated timing tables.
pub(super) fn root_inverted(text: &str, cell: &str, input: &str, output: &str) -> Result<bool> {
    let invalid = || {
        fail(&format!(
            "cannot verify Liberty clock root {cell} ({input} -> {output}) as a buffer or inverter"
        ))
    };
    let mut chars = text.chars().peekable();
    let mut depth = 0usize;
    let mut target = None;
    let mut pin = None;
    let mut seen_cell = false;
    let mut in_ok = false;
    let mut out_ok = false;
    let mut result = None;
    let mut statement = String::new();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        if statement.len() > 1 << 20 {
            return Err(invalid());
        }
        if quoted {
            statement.push(c);
            if c == '\\' {
                statement.push(chars.next().ok_or_else(invalid)?);
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        match c {
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                loop {
                    if chars.next().ok_or_else(invalid)? == '*' && chars.next_if_eq(&'/').is_some()
                    {
                        break;
                    }
                }
                statement.push(' ');
            }
            '/' if chars.peek() == Some(&'/') => {
                chars.by_ref().find(|&c| c == '\n');
                statement.push(' ');
            }
            '{' => {
                let header = statement.trim();
                if argument(header, "cell") == Some(cell) {
                    if seen_cell {
                        return Err(invalid());
                    }
                    seen_cell = true;
                    target = Some(depth + 1);
                } else if target == Some(depth) {
                    if let Some(name) = argument(header, "pin") {
                        if name != input && name != output {
                            return Err(invalid());
                        }
                        pin = Some(name == output);
                    } else if ["ff", "latch", "statetable", "bus", "ff_bank", "latch_bank"]
                        .iter()
                        .any(|kind| argument(header, kind).is_some())
                    {
                        return Err(invalid());
                    }
                }
                depth += 1;
                if depth > 64 {
                    return Err(invalid());
                }
                statement.clear();
            }
            '}' => {
                if target == Some(depth) {
                    target = None;
                }
                depth = depth.checked_sub(1).ok_or_else(invalid)?;
                if target == Some(depth) {
                    pin = None;
                }
                statement.clear();
            }
            ';' => {
                if let (Some(level), Some(is_output), Some((key, raw))) =
                    (target, pin, statement.split_once(':'))
                {
                    let value = raw.trim().trim_matches('"');
                    match key.trim() {
                        "timing_sense" if value == "non_unate" => return Err(invalid()),
                        "three_state" => return Err(invalid()),
                        "direction" if depth == level + 1 => match (is_output, value) {
                            (true, "output") if !out_ok => out_ok = true,
                            (false, "input") if !in_ok => in_ok = true,
                            _ => return Err(invalid()),
                        },
                        "function" if is_output && depth == level + 1 => {
                            if result.is_some() {
                                return Err(invalid());
                            }
                            result = Some(polarity(value, input).ok_or_else(invalid)?);
                        }
                        _ => {}
                    }
                }
                statement.clear();
            }
            _ => {
                quoted = c == '"';
                statement.push(c);
            }
        }
    }
    if depth != 0 || quoted || !in_ok || !out_ok {
        return Err(invalid());
    }
    result.ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_proven_clock_literal_is_accepted() {
        let classify = |attributes: &str| {
            root_inverted(
                &format!(
                    r#"library (lib) {{ /* cell (U) {{ }} */ cell ("U") {{
                pin(A) {{ direction : "input"; }}
                pin(Y) {{ direction : output; {attributes} }}
            }} }}"#
                ),
                "U",
                "A",
                "Y",
            )
        };
        assert!(!classify(r#"function : "(A)";"#).unwrap());
        assert!(classify(r#"function : "!(A)";"#).unwrap());
        assert!(classify(r#"function : "A'";"#).unwrap());
        for expr in ["0", "1", "B", "A ^ A", "A & !A", "A)", "(A", ""] {
            assert!(classify(&format!("function : \"{expr}\";")).is_err());
        }
        assert!(classify("/* function: A; */").is_err());
        assert!(classify("function:A; three_state:!A;").is_err());
        assert!(classify("function:A; timing() { timing_sense: non_unate; }").is_err());
    }
}
