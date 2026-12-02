//! Pure instant calculator built on pinned `fend-core`.
//!
//! Enforces a 200-character input cap and a 10 ms interrupt deadline with optional
//! external cancellation, zero I/O, zero external code, and zero online exchange rates.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fend_core::{Context, Interrupt};

/// Hard cap on input length (in Unicode scalar values) accepted by the calculator.
pub const MAX_INPUT_CHARS: usize = 200;

/// Hard per-evaluation CPU time budget enforced via `fend_core::Interrupt`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(10);

const DISPLAY_DECIMALS: usize = 4;

/// Category of an instant calculator answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerKind {
    /// Pure arithmetic or numeric expression.
    Math,
    /// Unit conversion or quantity with units.
    Units,
}

/// Numeral base for an alternate spelling of an exact integer answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlternateKind {
    /// Hexadecimal (`0x...`).
    Hex,
    /// Grouped 4-bit binary nibbles.
    Binary,
}

/// One alternate representation of an exact integer answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alternate {
    /// Base/format kind (localized by the UI layer).
    pub kind: AlternateKind,
    /// Pre-formatted literal text.
    pub value: String,
}

/// Formatted instant answer displayed above search results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// Whether the answer is plain math or a unit expression.
    pub kind: AnswerKind,
    /// The trimmed expression that produced this answer.
    pub input: String,
    /// Human-readable display string with thousands grouping and approximation prefix.
    pub result: String,
    /// Exact ungrouped text copied when the user presses Enter.
    pub copy: String,
    /// Alternate representations (hex, binary) for exact whole integers.
    pub alternates: Vec<Alternate>,
}

/// Detailed result of evaluating an expression with bounds and cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalOutcome {
    /// Expression evaluated cleanly into a formatted answer.
    Answer(Answer),
    /// Expression exceeded `MAX_INPUT_CHARS` and was rejected before parsing.
    InputTooLong,
    /// Evaluation hit the 10 ms deadline or external cancellation flag.
    Interrupted,
    /// Input was blank, did not look like math, or yielded no single-line value.
    Ignored,
}

impl EvalOutcome {
    /// Extract the formatted answer when evaluation succeeded.
    #[must_use]
    pub fn into_answer(self) -> Option<Answer> {
        match self {
            Self::Answer(answer) => Some(answer),
            Self::InputTooLong | Self::Interrupted | Self::Ignored => None,
        }
    }
}

struct DeadlineInterrupt<'a> {
    deadline: Instant,
    cancelled: Option<&'a AtomicBool>,
    triggered: AtomicBool,
}

impl<'a> DeadlineInterrupt<'a> {
    fn new(timeout: Duration, cancelled: Option<&'a AtomicBool>) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            cancelled,
            triggered: AtomicBool::new(false),
        }
    }

    fn was_triggered(&self) -> bool {
        self.triggered.load(Ordering::Relaxed)
    }
}

impl Interrupt for DeadlineInterrupt<'_> {
    fn should_interrupt(&self) -> bool {
        let hit = self
            .cancelled
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
            || Instant::now() >= self.deadline;
        if hit {
            self.triggered.store(true, Ordering::Relaxed);
        }
        hit
    }
}

/// Evaluate `expression` with the default 10 ms deadline.
///
/// When `explicit` is `false`, only text that clearly reads as arithmetic or a unit
/// conversion is evaluated so filenames like `2026-11-30` stay untouched.
#[must_use]
pub fn evaluate(expression: &str, explicit: bool) -> Option<Answer> {
    evaluate_with_budget(expression, explicit, DEFAULT_TIMEOUT, None).into_answer()
}

/// Evaluate `expression` with the default 10 ms deadline and an external cancel flag.
#[must_use]
pub fn evaluate_cancellable(
    expression: &str,
    explicit: bool,
    cancelled: &AtomicBool,
) -> EvalOutcome {
    evaluate_with_budget(expression, explicit, DEFAULT_TIMEOUT, Some(cancelled))
}

/// Evaluate an explicit (`= ...`) expression while typing, falling back to the
/// finished leading sub-expression so the answer card stays steady between keystrokes.
#[must_use]
pub fn evaluate_live(expression: &str) -> Option<Answer> {
    evaluate(expression, true).or_else(|| evaluate(finished_part(expression)?, true))
}

/// Cancellable variant of `evaluate_live` for the background calculator worker.
#[must_use]
pub fn evaluate_live_cancellable(expression: &str, cancelled: &AtomicBool) -> EvalOutcome {
    match evaluate_cancellable(expression, true, cancelled) {
        EvalOutcome::Ignored => match finished_part(expression) {
            Some(head) => evaluate_cancellable(head, true, cancelled),
            None => EvalOutcome::Ignored,
        },
        other => other,
    }
}

fn evaluate_with_budget(
    expression: &str,
    explicit: bool,
    timeout: Duration,
    cancelled: Option<&AtomicBool>,
) -> EvalOutcome {
    let input = expression.trim();
    if input.is_empty() {
        return EvalOutcome::Ignored;
    }
    if input.chars().count() > MAX_INPUT_CHARS {
        return EvalOutcome::InputTooLong;
    }
    if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return EvalOutcome::Interrupted;
    }
    if !explicit && !looks_like_math(input) {
        return EvalOutcome::Ignored;
    }

    let normalized = normalize_operators(input);
    let mut context = Context::new();
    let interrupt = DeadlineInterrupt::new(timeout, cancelled);
    let output = match fend_core::evaluate_with_interrupt(&normalized, &mut context, &interrupt) {
        Ok(output) => output,
        Err(_) if interrupt.was_triggered() => return EvalOutcome::Interrupted,
        Err(_) => return EvalOutcome::Ignored,
    };

    let raw = output.get_main_result().trim();
    if raw.is_empty() || output.output_is_empty() || raw.contains('\n') {
        return EvalOutcome::Ignored;
    }

    let (approximate, value) = match raw.strip_prefix("approx. ") {
        Some(rest) => (true, rest.to_owned()),
        None => (false, raw.to_owned()),
    };
    if !explicit && squash(&value) == squash(&normalized) {
        return EvalOutcome::Ignored;
    }

    EvalOutcome::Answer(Answer {
        kind: classify(input, &value),
        input: input.to_owned(),
        result: format_display(&value, approximate),
        copy: value.clone(),
        alternates: integer_alternates(&value),
    })
}

fn normalize_operators(input: &str) -> String {
    input.replace('×', "*").replace('÷', "/").replace('−', "-")
}

/// Extract the completed prefix of a half-typed expression (`1920 *` -> `1920`).
fn finished_part(expression: &str) -> Option<&str> {
    let text = expression.trim_end();
    let target = [" to ", " in ", " as "]
        .iter()
        .find_map(|word| text.rsplit_once(word))
        .map(|(head, _)| head);
    let dangling = [" to", " in", " as"]
        .iter()
        .find_map(|word| text.strip_suffix(word));
    let head = target
        .or(dangling)
        .unwrap_or(text)
        .trim_end_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '+' | '-' | '*' | '/' | '^' | '×' | '÷' | '−' | '(' | '.' | ','
                )
        });
    (!head.is_empty() && head.len() < text.len()).then_some(head)
}

/// Conservative gate for implicit math so dates, versions, and filenames are ignored.
fn looks_like_math(text: &str) -> bool {
    let first = text.chars().next().unwrap_or(' ');
    let starts_like_number = first.is_ascii_digit() || matches!(first, '(' | '-' | '.');
    if !starts_like_number || text.contains('\\') || text.contains("://") {
        return false;
    }
    let has_operator = text.contains(['+', '*', '^', '×', '÷', '%'])
        || text.contains(" - ")
        || text.contains(" / ");
    let has_conversion = [" to ", " in ", " as "]
        .iter()
        .any(|word| text.contains(word));
    let has_bare_division = text.contains('/')
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '/' | '.' | '(' | ')' | ' '))
        && text.matches('/').count() == 1;
    (has_operator || has_conversion || has_bare_division)
        && text.chars().any(|c| c.is_ascii_digit())
}

fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn classify(input: &str, value: &str) -> AnswerKind {
    if [" to ", " in ", " as "]
        .iter()
        .any(|word| input.contains(word))
        || value.chars().any(char::is_alphabetic)
    {
        AnswerKind::Units
    } else {
        AnswerKind::Math
    }
}

/// Group thousands and shorten long decimals for display while `copy` keeps full precision.
fn format_display(value: &str, approximate: bool) -> String {
    let (number, unit) = value.split_once(' ').unwrap_or((value, ""));
    let rounded = round_decimals(number);
    let shortened = rounded != number;
    let mut text = group_number(&rounded);
    if !unit.is_empty() {
        text.push(' ');
        text.push_str(unit);
    }
    if approximate || shortened {
        format!("≈ {text}")
    } else {
        text
    }
}

fn round_decimals(number: &str) -> String {
    let is_long = number
        .split_once('.')
        .is_some_and(|(_, fraction)| fraction.len() > DISPLAY_DECIMALS);
    let Some(parsed) = number.parse::<f64>().ok().filter(|_| is_long) else {
        return number.to_owned();
    };
    let text = format!("{parsed:.DISPLAY_DECIMALS$}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Group the integer part of a plain decimal number with commas; return other text unchanged.
#[must_use]
pub fn group_number(text: &str) -> String {
    let (sign, rest) = text
        .strip_prefix('-')
        .map_or(("", text), |rest| ("-", rest));
    let (integer, fraction) = rest
        .split_once('.')
        .map_or((rest, None), |(int_part, frac)| (int_part, Some(frac)));
    let is_digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !is_digits(integer) || fraction.is_some_and(|part| !is_digits(part)) {
        return text.to_owned();
    }
    match fraction {
        Some(frac) => format!("{sign}{}.{frac}", group_digits(integer)),
        None => format!("{sign}{}", group_digits(integer)),
    }
}

fn group_digits(digits: &str) -> String {
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Hexadecimal and binary nibble spellings for whole integers within exact f64 range.
fn integer_alternates(value: &str) -> Vec<Alternate> {
    let Ok(number) = value.parse::<i64>() else {
        return Vec::new();
    };
    let magnitude = number.unsigned_abs();
    if magnitude > (1_u64 << 53) {
        return Vec::new();
    }
    let sign = if number < 0 { "-" } else { "" };
    vec![
        Alternate {
            kind: AlternateKind::Hex,
            value: format!("{sign}0x{magnitude:X}"),
        },
        Alternate {
            kind: AlternateKind::Binary,
            value: format!("{sign}{}", format_nibbles(magnitude)),
        },
    ]
}

fn format_nibbles(value: u64) -> String {
    let bits = format!("{value:b}");
    let width = bits.len().div_ceil(4) * 4;
    let padded = format!("{bits:0>width$}");
    padded
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod rank_and_calc {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use super::{
        Alternate, AlternateKind, AnswerKind, EvalOutcome, MAX_INPUT_CHARS, evaluate,
        evaluate_cancellable, evaluate_live, group_number,
    };

    #[test]
    fn exact_math_and_unit_conversions_evaluate() {
        let pixels = evaluate("1920 * 1080 / 16", false).expect("exact arithmetic answer");
        assert_eq!(pixels.kind, AnswerKind::Math);
        assert_eq!(pixels.copy, "129600");
        assert_eq!(pixels.result, "129,600");
        assert_eq!(
            pixels.alternates,
            vec![
                Alternate {
                    kind: AlternateKind::Hex,
                    value: "0x1FA40".to_owned(),
                },
                Alternate {
                    kind: AlternateKind::Binary,
                    value: "0001 1111 1010 0100 0000".to_owned(),
                },
            ]
        );

        let miles = evaluate("45 km to mi", false).expect("unit conversion answer");
        assert_eq!(miles.kind, AnswerKind::Units);
        assert!(
            miles.result.starts_with("≈ 27.96"),
            "unexpected miles display: {}",
            miles.result
        );
        assert!(
            miles.copy.ends_with(" mi"),
            "copy text should keep unit: {}",
            miles.copy
        );

        let scaled = evaluate("1920 * 1.25", true).expect("explicit multiplication");
        assert_eq!(scaled.copy, "2400");
        assert_eq!(scaled.result, "2,400");
    }

    #[test]
    fn non_math_and_online_currency_are_ignored() {
        for text in [
            "2026-11-30",
            "report 2026",
            "q4 report",
            "10",
            "v1.2.3",
            r"C:\temp\2",
            "5 files",
            "100 USD to EUR",
        ] {
            assert_eq!(evaluate(text, false), None, "unexpected answer for {text}");
        }
        assert_eq!(evaluate("100 USD to EUR", true), None);
        assert_eq!(group_number("-1234567.5"), "-1,234,567.5");
    }

    #[test]
    fn live_evaluation_keeps_finished_prefix_between_keystrokes() {
        for typed in ["1920 *", "1920 * ", "1920 * (", "1920 to"] {
            let answer = evaluate_live(typed).expect("finished prefix should evaluate");
            assert_eq!(answer.input, "1920", "for input {typed}");
            assert_eq!(answer.copy, "1920", "for input {typed}");
        }
        assert_eq!(evaluate_live("hello world"), None);
    }

    #[test]
    fn pathological_expressions_hit_length_cap_and_10ms_interrupt() {
        let cancel = AtomicBool::new(false);

        let over_cap = format!("{}1", "1+".repeat(MAX_INPUT_CHARS / 2 + 1));
        assert!(over_cap.chars().count() > MAX_INPUT_CHARS);
        assert_eq!(
            evaluate_cancellable(&over_cap, true, &cancel),
            EvalOutcome::InputTooLong
        );

        for pathological in ["9^9^9^9", "1000000!"] {
            let started = Instant::now();
            let outcome = evaluate_cancellable(pathological, true, &cancel);
            let elapsed = started.elapsed();
            assert_eq!(
                outcome,
                EvalOutcome::Interrupted,
                "expression `{pathological}` must trip the 10 ms interrupt"
            );
            assert!(
                elapsed < Duration::from_millis(500),
                "interrupt for `{pathological}` took too long: {elapsed:?}"
            );
        }

        let pre_cancelled = AtomicBool::new(true);
        assert_eq!(
            evaluate_cancellable("1920 * 1080 / 16", true, &pre_cancelled),
            EvalOutcome::Interrupted
        );
    }
}
