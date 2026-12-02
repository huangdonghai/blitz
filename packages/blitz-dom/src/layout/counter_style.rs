//! CSS Counter Styles Level 3 for list markers.
//!
//! Stylo parses `@counter-style` rules and computes `list-style-type`; this
//! module turns a resolved style plus a counter value into the marker text.
//! Predefined styles are defined here because the Servo Stylo build carries
//! only their names, not their symbol tables.

use std::collections::HashSet;

use style::Atom;
use style::counter_style::{
    AdditiveSymbols, CounterBound, CounterRanges, CounterStyleRule, Pad, Symbol, Symbols,
    SymbolsType, System,
};
use style::servo_arc::Arc;
use style::shared_lock::{Locked, SharedRwLockReadGuard};

use crate::BaseDocument;

/// A resolved counter style: descriptors plus the inherited fallback chain.
#[derive(Clone, Debug)]
pub(super) struct ResolvedCounterStyle {
    system: CounterSystem,
    symbols: Vec<String>,
    additive: Vec<(i64, String)>,
    prefix: String,
    suffix: String,
    negative: (String, Option<String>),
    range: Option<Vec<(Option<i64>, Option<i64>)>>,
    pad: Option<(usize, String)>,
    fallback: Option<Box<ResolvedCounterStyle>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CounterSystem {
    Cyclic,
    Numeric,
    Alphabetic,
    Symbolic,
    Fixed { first: i64 },
    Additive,
}

/// Resolve a `list-style-type` name against custom `@counter-style` rules and
/// the predefined styles this engine implements.
pub(super) fn resolve(doc: &BaseDocument, name: &str) -> Option<ResolvedCounterStyle> {
    let guard = doc.guard.read();
    let mut visiting = HashSet::new();
    resolve_name(doc, &Atom::from(name), &guard, &mut visiting)
}

/// A decimal style, used whenever an unknown or cyclic fallback resolves.
pub(super) fn decimal_style() -> ResolvedCounterStyle {
    ResolvedCounterStyle {
        system: CounterSystem::Numeric,
        symbols: ('0'..='9').map(|digit| digit.to_string()).collect(),
        additive: Vec::new(),
        prefix: String::new(),
        suffix: ". ".to_string(),
        negative: ("-".to_string(), None),
        range: None,
        pad: None,
        fallback: None,
    }
}

/// Build the style described by `list-style-type: symbols(...)`.
pub(super) fn symbols_style(ty: SymbolsType, symbols: &Symbols) -> ResolvedCounterStyle {
    ResolvedCounterStyle {
        system: match ty {
            SymbolsType::Cyclic => CounterSystem::Cyclic,
            SymbolsType::Numeric => CounterSystem::Numeric,
            SymbolsType::Alphabetic => CounterSystem::Alphabetic,
            SymbolsType::Symbolic => CounterSystem::Symbolic,
            SymbolsType::Fixed => CounterSystem::Fixed { first: 1 },
        },
        symbols: symbols.0.iter().map(symbol_text).collect(),
        additive: Vec::new(),
        prefix: String::new(),
        // The `symbols()` function has a single-space suffix, unlike an
        // `@counter-style` rule, whose initial suffix is ". ".
        suffix: " ".to_string(),
        negative: ("-".to_string(), None),
        range: None,
        pad: None,
        fallback: None,
    }
}

/// The marker text for `value`, including the style's prefix and suffix.
pub(super) fn marker_text(style: &ResolvedCounterStyle, value: i64) -> String {
    let body = generate_body(style, value, 0);
    format!("{}{}{}", style.prefix, body, style.suffix)
}

fn resolve_name(
    doc: &BaseDocument,
    name: &Atom,
    guard: &SharedRwLockReadGuard,
    visiting: &mut HashSet<Atom>,
) -> Option<ResolvedCounterStyle> {
    if !visiting.insert(name.clone()) {
        return None;
    }
    let resolved = match custom_rule(doc, name) {
        Some(rule) => {
            let rule = rule.read_with(guard);
            resolve_rule(doc, &rule, guard, visiting)
        }
        None => builtin(name),
    };
    visiting.remove(name);
    resolved
}

fn custom_rule(doc: &BaseDocument, name: &Atom) -> Option<Arc<Locked<CounterStyleRule>>> {
    for (data, _) in doc.stylist.iter_extra_data_origins_rev() {
        if let Some(rule) = data.counter_styles.get(name) {
            return Some(rule.clone());
        }
    }
    None
}

fn resolve_rule(
    doc: &BaseDocument,
    rule: &CounterStyleRule,
    guard: &SharedRwLockReadGuard,
    visiting: &mut HashSet<Atom>,
) -> Option<ResolvedCounterStyle> {
    let descriptors = rule.descriptors();
    let extends = matches!(descriptors.system, Some(System::Extends(_)));
    let mut style = match descriptors.system {
        Some(System::Extends(ref base)) => {
            resolve_name(doc, &base.0, guard, visiting).unwrap_or_else(decimal_style)
        }
        _ => ResolvedCounterStyle {
            system: match descriptors.system {
                Some(System::Cyclic) => CounterSystem::Cyclic,
                Some(System::Alphabetic) => CounterSystem::Alphabetic,
                Some(System::Symbolic) | None => CounterSystem::Symbolic,
                Some(System::Fixed {
                    ref first_symbol_value,
                }) => CounterSystem::Fixed {
                    first: first_symbol_value
                        .as_ref()
                        .and_then(|value| value.resolve())
                        .map(i64::from)
                        .unwrap_or(1),
                },
                Some(System::Additive) => CounterSystem::Additive,
                Some(System::Numeric) => CounterSystem::Numeric,
                Some(System::Extends(_)) => unreachable!(),
            },
            symbols: descriptors
                .symbols
                .as_ref()
                .map(|symbols| symbols.0.iter().map(symbol_text).collect())
                .unwrap_or_default(),
            additive: descriptors
                .additive_symbols
                .as_ref()
                .map(additive_symbols)
                .unwrap_or_default(),
            prefix: String::new(),
            suffix: ". ".to_string(),
            negative: ("-".to_string(), None),
            range: None,
            pad: None,
            fallback: None,
        },
    };

    if let Some(prefix) = &descriptors.prefix {
        style.prefix = symbol_text(prefix);
    }
    if let Some(suffix) = &descriptors.suffix {
        style.suffix = symbol_text(suffix);
    }
    if let Some(negative) = &descriptors.negative {
        style.negative = (
            symbol_text(&negative.0),
            negative.1.as_ref().map(symbol_text),
        );
    }
    if let Some(range) = &descriptors.range {
        style.range = convert_range(range);
    }
    if let Some(pad) = &descriptors.pad {
        style.pad = Some(convert_pad(pad));
    }
    if let Some(fallback) = &descriptors.fallback {
        style.fallback = resolve_name(doc, &fallback.0.0, guard, visiting).map(Box::new);
    }
    if !extends {
        if let Some(symbols) = &descriptors.symbols {
            style.symbols = symbols.0.iter().map(symbol_text).collect();
        }
        if let Some(additive) = &descriptors.additive_symbols {
            style.additive = additive_symbols(additive);
        }
    }

    Some(style)
}

fn symbol_text(symbol: &Symbol) -> String {
    match symbol {
        Symbol::String(string) => string.clone().into_string(),
        Symbol::Ident(ident) => ident.0.to_string(),
    }
}

fn additive_symbols(symbols: &AdditiveSymbols) -> Vec<(i64, String)> {
    symbols
        .0
        .iter()
        .map(|tuple| {
            (
                tuple.weight.resolve().map(i64::from).unwrap_or(0),
                symbol_text(&tuple.symbol),
            )
        })
        .collect()
}

fn convert_range(ranges: &CounterRanges) -> Option<Vec<(Option<i64>, Option<i64>)>> {
    if ranges.0.is_empty() {
        return None;
    }
    Some(
        ranges
            .0
            .iter()
            .map(|range| (convert_bound(&range.start), convert_bound(&range.end)))
            .collect(),
    )
}

fn convert_bound(bound: &CounterBound) -> Option<i64> {
    match bound {
        CounterBound::Integer(integer) => integer.resolve().map(i64::from),
        CounterBound::Infinite => None,
    }
}

fn convert_pad(pad: &Pad) -> (usize, String) {
    (
        pad.0.resolve().unwrap_or(0).max(0) as usize,
        symbol_text(&pad.1),
    )
}

fn in_range(style: &ResolvedCounterStyle, value: i64) -> bool {
    if let Some(ranges) = &style.range {
        return ranges.iter().any(|(start, end)| {
            start.is_none_or(|start| value >= start) && end.is_none_or(|end| value <= end)
        });
    }
    match style.system {
        CounterSystem::Alphabetic | CounterSystem::Symbolic => value >= 1,
        CounterSystem::Additive => value >= 0,
        _ => true,
    }
}

fn generate_body(style: &ResolvedCounterStyle, value: i64, depth: u32) -> String {
    if depth > 16 {
        return value.to_string();
    }
    if !in_range(style, value) {
        return fallback_body(style, value, depth);
    }

    let (body, negative) = match style.system {
        CounterSystem::Cyclic => {
            let Some(symbol) = cyclic_symbol(style, value) else {
                return fallback_body(style, value, depth);
            };
            (symbol, None)
        }
        CounterSystem::Fixed { first } => {
            let index = value - first;
            if index >= 0 && (index as usize) < style.symbols.len() {
                (style.symbols[index as usize].clone(), None)
            } else {
                return fallback_body(style, value, depth);
            }
        }
        CounterSystem::Numeric
        | CounterSystem::Alphabetic
        | CounterSystem::Symbolic
        | CounterSystem::Additive => {
            let negative = value < 0;
            let magnitude = if negative {
                value.checked_abs().unwrap_or(i64::MAX)
            } else {
                value
            };
            let Some(body) = system_body(style, magnitude) else {
                return fallback_body(style, value, depth);
            };
            (body, negative.then_some(&style.negative))
        }
    };

    let mut body = body;
    if let Some((min_length, padding)) = &style.pad {
        let length = body.chars().count();
        if length < *min_length {
            body = padding.repeat(*min_length - length) + &body;
        }
    }

    match negative {
        Some((prefix, suffix)) => {
            let suffix = suffix.as_deref().unwrap_or("");
            format!("{prefix}{body}{suffix}")
        }
        None => body,
    }
}

fn cyclic_symbol(style: &ResolvedCounterStyle, value: i64) -> Option<String> {
    if style.symbols.is_empty() {
        return None;
    }
    let index = (value - 1).rem_euclid(style.symbols.len() as i64) as usize;
    Some(style.symbols[index].clone())
}

fn system_body(style: &ResolvedCounterStyle, value: i64) -> Option<String> {
    match style.system {
        CounterSystem::Numeric => numeric_body(&style.symbols, value),
        CounterSystem::Alphabetic => alphabetic_body(&style.symbols, value),
        CounterSystem::Symbolic => symbolic_body(&style.symbols, value),
        CounterSystem::Additive => additive_body(&style.additive, value),
        _ => None,
    }
}

fn numeric_body(symbols: &[String], mut value: i64) -> Option<String> {
    if symbols.is_empty() {
        return None;
    }
    if value == 0 {
        return Some(symbols[0].clone());
    }
    let base = symbols.len() as i64;
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(symbols[(value % base) as usize].clone());
        value /= base;
    }
    digits.reverse();
    Some(digits.concat())
}

fn alphabetic_body(symbols: &[String], mut value: i64) -> Option<String> {
    if symbols.is_empty() || value <= 0 {
        return None;
    }
    let base = symbols.len() as i64;
    let mut digits = Vec::new();
    while value > 0 {
        value -= 1;
        digits.push(symbols[(value % base) as usize].clone());
        value /= base;
    }
    digits.reverse();
    Some(digits.concat())
}

fn symbolic_body(symbols: &[String], value: i64) -> Option<String> {
    if symbols.is_empty() || value <= 0 {
        return None;
    }
    let length = symbols.len() as i64;
    let index = (value - 1).rem_euclid(length) as usize;
    let repeats = (value + length - 1) / length;
    Some(symbols[index].repeat(repeats as usize))
}

fn additive_body(symbols: &[(i64, String)], mut value: i64) -> Option<String> {
    if value == 0 {
        return symbols
            .iter()
            .find(|(weight, _)| *weight == 0)
            .map(|(_, symbol)| symbol.clone());
    }
    let mut out = String::new();
    for (weight, symbol) in symbols {
        if *weight == 0 || *weight > value {
            continue;
        }
        let count = value / weight;
        out.push_str(&symbol.repeat(count as usize));
        value -= count * weight;
        if value == 0 {
            return Some(out);
        }
    }
    None
}

fn fallback_body(style: &ResolvedCounterStyle, value: i64, depth: u32) -> String {
    if let Some(fallback) = &style.fallback {
        return generate_body(fallback, value, depth + 1);
    }
    generate_body(&decimal_style(), value, depth + 1)
}

fn builtin(name: &str) -> Option<ResolvedCounterStyle> {
    Some(match name {
        "decimal" => decimal_style(),
        "decimal-leading-zero" => ResolvedCounterStyle {
            pad: Some((2, "0".to_string())),
            ..decimal_style()
        },
        "lower-alpha" => alphabetic_style(false),
        "upper-alpha" => alphabetic_style(true),
        "lower-roman" => roman_style(false),
        "upper-roman" => roman_style(true),
        "cjk-decimal" => cjk_decimal_style(),
        "cjk-earthly-branch" => cjk_fixed_style("子丑寅卯辰巳午未申酉戌亥"),
        "cjk-heavenly-stem" => cjk_fixed_style("甲乙丙丁戊己庚辛壬癸"),
        _ => return None,
    })
}

fn alphabetic_style(upper: bool) -> ResolvedCounterStyle {
    let symbols = ('a'..='z')
        .map(|letter| {
            if upper {
                letter.to_ascii_uppercase().to_string()
            } else {
                letter.to_string()
            }
        })
        .collect();
    ResolvedCounterStyle {
        system: CounterSystem::Alphabetic,
        symbols,
        additive: Vec::new(),
        prefix: String::new(),
        suffix: ". ".to_string(),
        negative: ("-".to_string(), None),
        range: None,
        pad: None,
        fallback: None,
    }
}

fn roman_style(upper: bool) -> ResolvedCounterStyle {
    let tuples = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    ResolvedCounterStyle {
        system: CounterSystem::Additive,
        symbols: Vec::new(),
        additive: tuples
            .iter()
            .map(|(weight, symbol)| {
                let symbol = if upper {
                    symbol.to_string()
                } else {
                    symbol.to_ascii_lowercase()
                };
                (*weight, symbol)
            })
            .collect(),
        prefix: String::new(),
        suffix: ". ".to_string(),
        negative: ("-".to_string(), None),
        range: Some(vec![(Some(1), None)]),
        pad: None,
        fallback: Some(Box::new(decimal_style())),
    }
}

fn cjk_decimal_style() -> ResolvedCounterStyle {
    ResolvedCounterStyle {
        system: CounterSystem::Numeric,
        symbols: "〇一二三四五六七八九"
            .chars()
            .map(|digit| digit.to_string())
            .collect(),
        additive: Vec::new(),
        prefix: String::new(),
        suffix: "、".to_string(),
        negative: ("-".to_string(), None),
        range: Some(vec![(Some(0), None)]),
        pad: None,
        fallback: Some(Box::new(decimal_style())),
    }
}

fn cjk_fixed_style(symbols: &str) -> ResolvedCounterStyle {
    ResolvedCounterStyle {
        system: CounterSystem::Fixed { first: 1 },
        symbols: symbols.chars().map(|symbol| symbol.to_string()).collect(),
        additive: Vec::new(),
        prefix: String::new(),
        suffix: "、".to_string(),
        negative: ("-".to_string(), None),
        range: None,
        pad: None,
        fallback: Some(Box::new(cjk_decimal_style())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(name: &str, value: i64) -> String {
        marker_text(&builtin(name).expect("builtin counter style"), value)
    }

    #[test]
    fn decimal_and_alphabetic_markers() {
        assert_eq!(marker("decimal", 1), "1. ");
        assert_eq!(marker("decimal", -1), "-1. ");
        assert_eq!(marker("lower-alpha", 1), "a. ");
        assert_eq!(marker("lower-alpha", 27), "aa. ");
        assert_eq!(marker("upper-alpha", 27), "AA. ");
        assert_eq!(marker("decimal-leading-zero", 5), "05. ");
    }

    #[test]
    fn roman_markers_use_additive_symbols() {
        assert_eq!(marker("lower-roman", 4), "iv. ");
        assert_eq!(marker("lower-roman", 9), "ix. ");
        assert_eq!(marker("lower-roman", 1994), "mcmxciv. ");
        assert_eq!(marker("upper-roman", 4), "IV. ");
    }

    #[test]
    fn cjk_decimal_uses_han_digits_and_ideographic_comma() {
        assert_eq!(marker("cjk-decimal", 0), "〇、");
        assert_eq!(marker("cjk-decimal", 1), "一、");
        assert_eq!(marker("cjk-decimal", 10), "一〇、");
        assert_eq!(marker("cjk-decimal", 100), "一〇〇、");
        // Values below the style's range fall back to decimal, but keep the
        // cjk-decimal prefix and suffix.
        assert_eq!(marker("cjk-decimal", -1), "-1、");
    }

    #[test]
    fn fixed_cjk_styles_fall_back_to_cjk_decimal() {
        assert_eq!(marker("cjk-earthly-branch", 1), "子、");
        assert_eq!(marker("cjk-earthly-branch", 12), "亥、");
        assert_eq!(marker("cjk-earthly-branch", 13), "一三、");
        assert_eq!(marker("cjk-heavenly-stem", 10), "癸、");
    }

    #[test]
    fn prefix_and_suffix_wrap_the_representation() {
        let mut style = decimal_style();
        style.prefix = "(".to_string();
        style.suffix = ")".to_string();
        assert_eq!(marker_text(&style, 7), "(7)");
    }

    #[test]
    fn zero_and_negative_values_use_the_style_range() {
        assert_eq!(marker("lower-alpha", 0), "0. ");
        assert_eq!(marker("lower-alpha", -1), "-1. ");
        assert_eq!(marker("cjk-decimal", 0), "〇、");
    }
}
