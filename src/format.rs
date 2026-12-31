//! Formatting, display-width, and civil-date helpers.

use std::time::Duration;

use unicode_width::UnicodeWidthStr;

/// Coarse relative age, matching the fleet-view idiom: `3s` / `4m` / `2h` / `5d`.
/// One unit, no decimals. This is a glanceable column, not a stopwatch.
pub fn rel_time(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86_400)
    }
}

/// Format a byte count in binary units for compact status notices.
///
/// An exact multiple of the unit prints whole. Any other size prints one decimal, rounded
/// up: a size over a limit must not read as the limit.
pub fn bytes(n: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;
    if n < KIB {
        return format!("{n} B");
    }
    let tenths = |unit: usize| n / unit * 10 + (n % unit * 10).div_ceil(unit);
    // Choose the unit by the rounded value: the last 102 bytes below 1 MiB round to
    // 1024.0 KiB.
    let (unit, name) = if tenths(KIB) < 1024 * 10 {
        (KIB, "KiB")
    } else {
        (MIB, "MiB")
    };
    if n.is_multiple_of(unit) {
        format!("{} {name}", n / unit)
    } else {
        format!("{}.{} {name}", tenths(unit) / 10, tenths(unit) % 10)
    }
}

/// Truncate to at most `max` display columns, appending `…` when cut.
///
/// Control characters become spaces. Columns are the `str` width of the whole
/// result, as in [`pad`] and the rows built from it. The result may under-fill but
/// never overflow. Truncation operates on scalar values, so it can split a
/// multi-character grapheme.
pub fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut clean: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.width() <= max {
        return clean;
    }
    // Reserve one column for the ellipsis. `…` joins no sequence, so it adds exactly
    // one column to any prefix.
    let kept = fitting_prefix(&clean, max - 1).len();
    clean.truncate(kept);
    clean.push('…');
    clean
}

/// Characters to search past a cut for a longer prefix that fits: the length of the
/// longest emoji sequence in Unicode's list, a kiss with two skin tones.
const LOOKAHEAD: usize = 10;

/// Return the longest prefix of `s` at most `budget` columns wide.
///
/// Measure each candidate whole. A sequence is not as wide as the sum of its
/// characters: U+FE0F widens ⚠ from one column to two, and U+FE0E narrows ⌚ from two
/// to one. A running total is wrong in both directions, and a prefix over budget does
/// not rule out a longer one that fits.
///
/// Limit the number of measurements, because agents control the text and one sequence
/// can run for thousands of zero-width characters. Within a sequence longer than
/// `LOOKAHEAD`, the result can be shorter than the longest fit, never wider.
fn fitting_prefix(s: &str, budget: usize) -> &str {
    let ends: Vec<usize> = s.char_indices().map(|(i, _)| i).chain([s.len()]).collect();
    let fits = |k: usize| s[..ends[k]].width() <= budget;
    // Bisect to an edge: `fit` characters fit and one more does not. The empty prefix
    // fits, and `fit` moves only to a prefix measured within budget.
    let (mut fit, mut over) = (0, ends.len());
    while over - fit > 1 {
        let mid = fit.midpoint(over);
        if fits(mid) {
            fit = mid;
        } else {
            over = mid;
        }
    }
    // A sequence can cross the budget and come back: 👨, U+200D, ⚕, U+FE0F measure 2, 2,
    // 3, then 2 columns as they are appended. Take the last fit within reach.
    let far = ends.len().min(fit + 1 + LOOKAHEAD);
    let end = (fit + 1..far).rev().find(|&k| fits(k)).unwrap_or(fit);
    &s[..ends[end]]
}

/// Truncate then right-pad with spaces to exactly `width` display columns.
pub fn pad(s: &str, width: usize) -> String {
    let mut t = truncate(s, width);
    // A dropped wide character can leave the truncated value short.
    let w = t.width();
    if w < width {
        t.extend(std::iter::repeat_n(' ', width - w));
    }
    t
}

/// Return the longest UTF-8 prefix no longer than `max` bytes. Unlike
/// [`truncate`], this limits bytes rather than display columns.
pub fn prefix_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sort key for human-readable names. Sort by lowercase value, then by exact value to
/// order case-distinct names deterministically without merging them.
pub fn collation_key(name: &str) -> (String, String) {
    (name.to_lowercase(), name.to_string())
}

/// Convert days since 1970-01-01 to a proleptic Gregorian date.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;

    #[test]
    fn bytes_prints_exact_multiples_whole() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(KIB - 1), "1023 B");
        assert_eq!(bytes(KIB), "1 KiB");
        assert_eq!(bytes(64 * KIB), "64 KiB");
        assert_eq!(bytes(1023 * KIB), "1023 KiB");
        assert_eq!(bytes(MIB), "1 MiB");
        assert_eq!(bytes(8 * MIB), "8 MiB");
        assert_eq!(bytes(1024 * MIB), "1024 MiB");
    }

    #[test]
    fn bytes_rounds_other_sizes_up_to_a_tenth() {
        assert_eq!(bytes(KIB + 1), "1.1 KiB");
        assert_eq!(bytes(KIB + 102), "1.1 KiB"); // 0.0996 KiB over
        assert_eq!(bytes(KIB + 103), "1.2 KiB"); // 0.1006 KiB over
        assert_eq!(bytes(3 * MIB / 2), "1.5 MiB");
        assert_eq!(bytes(2 * KIB - 1), "2.0 KiB");
        assert_eq!(bytes(8 * MIB - 1), "8.0 MiB");
        // The largest input must not overflow the arithmetic.
        assert!(bytes(usize::MAX).ends_with(".0 MiB"));
    }

    #[test]
    fn bytes_over_a_limit_never_reads_as_the_limit() {
        assert_eq!(bytes(64 * KIB + 1), "64.1 KiB");
        assert_eq!(bytes(MIB + 1), "1.1 MiB");
        assert_eq!(bytes(8 * MIB + 1), "8.1 MiB");
        for limit in [KIB, 64 * KIB, 1023 * KIB, MIB, 8 * MIB] {
            for over in 1..=KIB {
                assert_ne!(bytes(limit + over), bytes(limit), "{over} over {limit}");
            }
        }
    }

    /// Rounding up must not print 1024 of a unit that has a larger one.
    #[test]
    fn bytes_rolls_over_to_the_next_unit() {
        // 1023.9 KiB is 1,048,473.6 bytes.
        assert_eq!(bytes(1_048_473), "1023.9 KiB");
        assert_eq!(bytes(1_048_474), "1.0 MiB");
        assert_eq!(bytes(MIB - 1), "1.0 MiB");
    }

    #[test]
    fn truncate_ascii_is_unchanged() {
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("hello world", 8), "hello w…");
        assert_eq!(truncate("hi", 0), "");
    }

    #[test]
    fn truncate_flattens_control_chars() {
        assert_eq!(truncate("a\x1b[31mb\nc", 20), "a [31mb c");
        assert_eq!(truncate("x\ty", 3), "x y");
    }

    #[test]
    fn truncate_counts_cjk_as_two_columns() {
        // 7 chars × 2 columns = 14; include 日本語 (6 columns) and omit の under a 7-column
        // budget.
        let t = truncate("日本語のテスト", 8);
        assert_eq!(t, "日本語…");
        assert!(t.width() <= 8, "width {} overflows", t.width());
        assert!(t.ends_with('…'));
    }

    #[test]
    fn truncate_drops_a_straddling_wide_glyph() {
        // budget 3: "ab" uses 2; 日 needs 2 with 1 left, so dropped whole.
        let t = truncate("ab日本", 4);
        assert_eq!(t, "ab…");
        assert_eq!(t.width(), 3); // under-fills rather than overflowing
    }

    #[test]
    fn truncate_counts_emoji_as_two_columns() {
        assert_eq!(truncate("😀", 2), "😀"); // fits whole
        assert_eq!(truncate("😀😀😀", 4), "😀…"); // budget 3 fits one
    }

    #[test]
    fn truncate_counts_combining_marks_as_zero() {
        // e + combining acute is one column; it fits whole at max 1.
        assert_eq!(truncate("e\u{0301}", 1), "e\u{0301}");
    }

    #[test]
    fn pad_measures_display_width() {
        assert_eq!(pad("hi", 4), "hi  ");
        // 日本 is 4 columns, not 2 chars.
        let p = pad("日本", 5);
        assert_eq!(p, "日本 ");
        assert_eq!(p.width(), 5);
        // Straddle leaves truncate at 7 columns; pad tops up to exactly 8.
        let p = pad("日本語のテスト", 8);
        assert_eq!(p, "日本語… ");
        assert_eq!(p.width(), 8);
        // Combining mark: 1 column, so 2 spaces of padding.
        assert_eq!(pad("e\u{0301}", 3), "e\u{0301}  ");
    }

    /// Sequences whose `str` width differs from the sum of their `char` widths, or
    /// whose prefixes grow and then shrink. Add a combining mark, a flag, and a tag
    /// sequence for ordinary zero-width and multi-character input.
    const SEQUENCES: &[&str] = &[
        "\u{26A0}\u{FE0F}",  // warning sign, emoji form: 2, sum 1
        "1\u{FE0F}\u{20E3}", // keycap: 2, sum 1
        "\u{231A}\u{FE0E}",  // watch, text form: 1, sum 2
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", // family: 2, sum 6
        "\u{1F44D}\u{1F3FD}", // thumbs-up with skin tone: 2, sum 4
        "\u{0644}\u{0627}",  // lam + alef: 1, sum 2
        "\u{1F468}\u{200D}\u{2695}\u{FE0F}", // health worker: prefixes 2, 2, 3, 2
        "\u{2D31}\u{2D7F}\u{2D31}", // joined Tifinagh: prefixes 1, 2, 1
        "\u{1F469}\u{1F3FD}\u{200D}\u{2764}\u{FE0F}\u{200D}\u{1F48B}\u{200D}\u{1F468}\u{1F3FD}",
        "\u{1F3F4}\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F}",
        "\u{1F1EF}\u{1F1F5}",
        "\u{1780}\u{17D2}\u{1780}",
        "e\u{0301}",
    ];

    /// The longest prefix of `s` within `budget` columns, found by measuring all of them.
    fn longest_fit(s: &str, budget: usize) -> &str {
        s.char_indices()
            .map(|(i, _)| &s[..i])
            .chain([s])
            .rfind(|p| p.width() <= budget)
            .unwrap()
    }

    /// Every sequence repeated, then every ordered pair mixed with ASCII and CJK.
    fn awkward_texts() -> Vec<String> {
        let repeated = SEQUENCES.iter().map(|a| a.repeat(6));
        let mixed = SEQUENCES.iter().flat_map(|a| {
            SEQUENCES
                .iter()
                .map(move |b| format!("{a}{b}x{b}\u{65E5}{a} 7{b}"))
        });
        repeated.chain(mixed).collect()
    }

    #[test]
    fn truncate_keeps_the_longest_prefix_that_fits() {
        for text in awkward_texts() {
            let full = text.width();
            for max in 0..=full + 2 {
                let t = truncate(&text, max);
                assert!(
                    t.width() <= max,
                    "{} columns for a budget of {max}: {text:?} became {t:?}",
                    t.width()
                );
                if full <= max {
                    assert_eq!(t, text, "text that fits is whole at {max}");
                } else if max > 0 {
                    let want = format!("{}…", longest_fit(&text, max - 1));
                    assert_eq!(t, want, "{text:?} cut to {max}");
                }
            }
        }
    }

    #[test]
    fn pad_is_column_exact_for_every_sequence() {
        for text in awkward_texts() {
            for width in 0..=text.width() + 2 {
                let p = pad(&text, width);
                assert_eq!(p.width(), width, "{text:?} became {p:?}");
            }
        }
    }

    #[test]
    fn truncate_measures_sequences_whole() {
        // Four signs take 8 of the 9 columns left for text, and the bare fifth sign
        // takes the last. The char widths of all ten sum to 10.
        let signs = "\u{26A0}\u{FE0F}".repeat(10);
        let t = truncate(&signs, 10);
        assert_eq!(t, format!("{}\u{26A0}…", "\u{26A0}\u{FE0F}".repeat(4)));
        assert_eq!(t.width(), 10);
        // A family is 2 columns, not the 6 its members sum to.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(
            truncate(&family.repeat(3), 5),
            format!("{}…", family.repeat(2))
        );
        // The watch alone is over the 1-column budget; its text form is not.
        assert_eq!(
            truncate("\u{231A}\u{FE0E}ab", 2),
            "\u{231A}\u{FE0E}…",
            "the search ended at the first prefix over budget"
        );
    }

    /// Agents control the length of a zero-width run. Remeasuring a prefix per scalar
    /// takes minutes on these inputs.
    #[test]
    fn truncate_handles_long_zero_width_runs() {
        const RUN: usize = 50_000;
        let texts = [
            format!("a{}bc", "\u{0301}".repeat(RUN)),
            format!("\u{231A}{}bc", "\u{034F}".repeat(RUN)),
            // One emoji sequence, 2 columns wide, with a 3-column prefix at every sign.
            format!("\u{1F3F4}{}bc", "\u{200D}\u{2620}\u{FE0F}".repeat(RUN)),
            // The last consonant joins across the whole run and takes a column back.
            format!("\u{2D31}\u{2D7F}{}\u{2D31}bc", "\u{034F}".repeat(RUN)),
        ];
        for text in texts {
            for max in 0..=text.width() + 1 {
                assert!(truncate(&text, max).width() <= max, "budget {max}");
                assert_eq!(pad(&text, max).width(), max);
            }
        }
    }

    #[test]
    fn collation_key_folds_then_breaks_ties_on_exact_bytes() {
        assert_eq!(collation_key("API"), ("api".to_string(), "API".to_string()));
        // The lowercase component controls primary ordering.
        assert!(collation_key("api") < collation_key("Zebra"));
        // The exact component orders names with the same lowercase value.
        assert!(collation_key("API") < collation_key("api"));
        assert_ne!(collation_key("API"), collation_key("api"));
        // `to_lowercase` handles Unicode characters.
        assert_eq!(collation_key("ÉCOLE").0, "école");
    }

    #[test]
    fn collation_is_deterministic_regardless_of_input_order() {
        fn collate(mut v: Vec<&str>) -> Vec<&str> {
            v.sort_by_cached_key(|s| collation_key(s));
            v
        }
        let want = vec!["API", "api", "Apple", "banana", "Zebra"];
        assert_eq!(
            collate(vec!["Zebra", "api", "API", "banana", "Apple"]),
            want
        );
        assert_eq!(
            collate(vec!["API", "Apple", "banana", "api", "Zebra"]),
            want
        );
        assert_eq!(collate(want.clone()), want, "already sorted is a fixpoint");

        // Byte ordering produces a different order for mixed-case names.
        let mut bytewise = vec!["Zebra", "api", "API", "banana", "Apple"];
        bytewise.sort_unstable();
        assert_eq!(bytewise, vec!["API", "Apple", "Zebra", "api", "banana"]);
    }

    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1)); // leap year start
        assert_eq!(civil_from_days(19_782), (2024, 2, 29)); // leap day
        assert_eq!(civil_from_days(20_648), (2026, 7, 14));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }
}
