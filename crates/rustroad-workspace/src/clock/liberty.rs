// SPDX-License-Identifier: Apache-2.0
//! Bounded Liberty subset for automatic clock-root discovery.
#![deny(unsafe_code)]

use super::{Result, fail, gate::Enable};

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
pub(super) fn root_inverted(
    text: &str,
    cell: &str,
    input: &str,
    output: &str,
    enable: Option<&Enable<'_>>,
) -> Result<bool> {
    if let Some(e) = enable {
        verify(text, e.latch, e.control, e.output, Role::Latch)?;
    }
    verify(
        text,
        cell,
        input,
        output,
        enable.map_or(Role::Literal, |e| Role::And(e.pin)),
    )
}

#[derive(Clone, Copy)]
enum Role<'a> {
    Literal,
    And(&'a str),
    Latch,
}

fn verify(text: &str, cell: &str, input: &str, output: &str, role: Role<'_>) -> Result<bool> {
    let mut latch = None;
    let mut enabled = false;
    let mut state = None;
    let mut other_ok = false;
    let mut function = None;
    let invalid = || {
        fail(&format!(
            "cannot verify Liberty clock root {cell} ({input} -> {output}) as a buffer or inverter or gated clock"
        ))
    };
    let mut chars = text.chars().peekable();
    let mut depth = 0usize;
    let mut target = None;
    let mut pin = None;
    let mut seen_cell = false;
    let mut in_ok = false;
    let mut out_ok = false;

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
                        pin = if name == input || name == output {
                            Some((name == output, false))
                        } else if matches!(role,Role::And(other) if name==other) {
                            Some((false, true))
                        } else if matches!(role, Role::Latch) {
                            None
                        } else {
                            return Err(invalid());
                        };
                    } else if matches!(role, Role::Latch)
                        && let Some(args) = argument(header, "latch")
                    {
                        if state.is_some() {
                            return Err(invalid());
                        }
                        latch = Some(depth + 1);
                        state = Some(
                            args.split(',')
                                .next()
                                .ok_or_else(invalid)?
                                .trim()
                                .trim_matches('"')
                                .to_owned(),
                        );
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
                if latch == Some(depth) {
                    latch = None;
                }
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
                if latch == Some(depth)
                    && let Some((key, raw)) = statement.split_once(':')
                    && key.trim() == "enable"
                {
                    if enabled || polarity(raw.trim().trim_matches('"'), input) != Some(true) {
                        return Err(invalid());
                    }
                    enabled = true;
                }
                if let (Some(level), Some((is_output, other)), Some((key, raw))) =
                    (target, pin, statement.split_once(':'))
                {
                    let value = raw.trim().trim_matches('"');
                    match key.trim() {
                        // A latch has a non-unate enable-to-Q arc. The
                        // clock port traverses the AND, never that arc.
                        "timing_sense" if value == "non_unate" && !matches!(role, Role::Latch) => {
                            return Err(invalid());
                        }
                        "three_state" => return Err(invalid()),
                        "direction" if depth == level + 1 => match (is_output, value) {
                            (true, "output") if !out_ok => out_ok = true,
                            (false, "input") if other && !other_ok => other_ok = true,
                            (false, "input") if !other && !in_ok => in_ok = true,
                            _ => return Err(invalid()),
                        },
                        "function" if is_output && depth == level + 1 => {
                            let slot = &mut function;
                            if slot.is_some() {
                                return Err(invalid());
                            }
                            *slot = Some(value.to_owned());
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
    let expression = function.ok_or_else(invalid)?;
    match role {
        Role::Literal => polarity(&expression, input).ok_or_else(invalid),
        Role::And(other) if other_ok => {
            let trimmed = expression.trim();
            let expr = trimmed
                .strip_prefix('(')
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or(trimmed);
            let (a, b) = expr.split_once(['*', '&']).ok_or_else(invalid)?;
            let pair = (a.trim(), b.trim());
            if pair == (input, other) || pair == (other, input) {
                Ok(false)
            } else {
                Err(invalid())
            }
        }
        Role::Latch if enabled && state.as_deref() == Some(expression.trim()) => Ok(false),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latch_gated_clock_needs_both_verified_functions() {
        let text = r#"library (lib) {
            cell (gate) {pin(A){direction:input;}pin(B){direction:input;}
               pin(Y){direction:output;function:"(A&B)";}}
            cell (lat) {latch("IQ","IQN"){enable:"!G";}pin(G){direction:input;}
               pin(D){direction:input;}pin(Q){direction:output;function:"IQ";timing(){timing_sense:non_unate;}}}
        }"#;
        let check = |s: &str| {
            root_inverted(
                s,
                "gate",
                "A",
                "Y",
                Some(&Enable {
                    latch: "lat",
                    control: "G",
                    pin: "B",
                    output: "Q",
                }),
            )
        };
        assert!(!check(text).unwrap());
        for (from, to) in [
            ("A&B", "A^B"),
            ("!G", "G"),
            ("!G", "!D"),
            (r#"function:"IQ""#, r#"function:"D""#),
        ] {
            assert!(check(&text.replace(from, to)).is_err())
        }
    }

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
                None,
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
