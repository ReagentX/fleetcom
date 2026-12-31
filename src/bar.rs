//! Fit a bar on one line. Shorten or omit elements in priority order before
//! truncating the line from the right.

use unicode_width::UnicodeWidthStr;

use crate::format::truncate;

/// Reserve this many columns for the elastic element before shortening or
/// omitting other elements. Reserve only the actual width for shorter text.
const ELASTIC_FLOOR: usize = 12;

/// One part of a bar.
pub struct Element<K> {
    /// Key for this element in `shed` and in the output of [`fit`].
    pub key: K,
    /// Separator to draw before this element unless we draw it first. Start
    /// and end the separator with a space so we can measure adjacent strings
    /// independently and add their display widths.
    pub sep: &'static str,
    /// Alternative labels, longest first. Leave empty to omit this element.
    pub forms: Vec<String>,
}

/// Fit `elements` into at most `width` columns. Return each visible element's
/// key and text in display order. Include the separator in the text of every
/// element except the first.
///
/// To make room, take these steps in order. Stop as soon as we can draw the
/// bar within `width` columns.
///
/// 1. Shorten the `elastic` element with `…` down to `ELASTIC_FLOOR` columns.
/// 2. For each key in `shed`, use the next shorter form of that element or
///    remove it after its last form. Repeat a key for each step. Ignore keys
///    for absent elements.
/// 3. Truncate the remaining text from the right with `…`.
///
/// Give any spare columns to the elastic element. If we skipped steps or
/// restored smaller elements to fill gaps, we could hide an element as the
/// user widens the terminal.
pub fn fit<K: Copy + PartialEq>(
    mut elements: Vec<Element<K>>,
    shed: &[K],
    elastic: Option<K>,
    width: usize,
) -> Vec<(K, String)> {
    // Replace controls before measuring. We count "\r\n" as one column but
    // print two spaces for it.
    for form in elements.iter_mut().flat_map(|e| &mut e.forms) {
        *form = truncate(form, usize::MAX);
    }
    elements.retain(|e| !e.forms.is_empty());

    let mut steps = shed.iter();
    while min_width(&elements, elastic) > width
        && let Some(step) = steps.next()
    {
        if let Some(i) = elements.iter().position(|e| e.key == *step) {
            elements[i].forms.remove(0);
            if elements[i].forms.is_empty() {
                elements.remove(i);
            }
        }
    }

    let free = width.saturating_sub(min_width(&elements, elastic));
    let mut room = width;
    let mut pieces = Vec::with_capacity(elements.len());
    for (i, e) in elements.iter().enumerate() {
        let mut text = e.forms[0].clone();
        if elastic == Some(e.key) {
            text = truncate(&text, ELASTIC_FLOOR + free);
        }
        text.insert_str(0, gap(i, e));
        let whole = text.width();
        if whole > room {
            // Stop at the first cut. After dropping a wide character, we
            // may have a spare column. Leave it blank.
            pieces.push((e.key, truncate(&text, room)));
            break;
        }
        room -= whole;
        pieces.push((e.key, text));
    }
    pieces
}

/// Width of the bar with the elastic element at its narrowest.
fn min_width<K: Copy + PartialEq>(elements: &[Element<K>], elastic: Option<K>) -> usize {
    elements
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let text = e.forms[0].width();
            let floor = if elastic == Some(e.key) {
                text.min(ELASTIC_FLOOR)
            } else {
                text
            };
            gap(i, e).width() + floor
        })
        .sum()
}

/// The gap drawn before the visible element at index `i`.
fn gap<K>(i: usize, e: &Element<K>) -> &'static str {
    if i == 0 { "" } else { e.sep }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Use the first character of the longest form as the key.
    fn element(sep: &'static str, forms: &[&str]) -> Element<char> {
        Element {
            key: forms[0].chars().next().unwrap(),
            sep,
            forms: forms.iter().map(ToString::to_string).collect(),
        }
    }

    /// Fit without an elastic element and join the pieces.
    fn line(elements: Vec<Element<char>>, shed: &str, width: usize) -> String {
        let shed: Vec<char> = shed.chars().collect();
        join(&fit(elements, &shed, None, width))
    }

    fn join(pieces: &[(char, String)]) -> String {
        pieces.iter().map(|(_, text)| text.as_str()).collect()
    }

    /// Move to each shorter form in turn, then remove the element.
    #[test]
    fn a_step_moves_to_the_next_form_then_removes() {
        let bar = || {
            vec![
                element("", &["keep"]),
                element(" · ", &["hint in full", "hint short", "hint"]),
            ]
        };
        for (width, want) in [
            (19, "keep · hint in full"),
            (18, "keep · hint short"),
            (17, "keep · hint short"),
            (16, "keep · hint"),
            (11, "keep · hint"),
            (10, "keep"),
        ] {
            assert_eq!(line(bar(), "hhh", width), want, "width {width}");
        }
    }

    /// Shorten the grouping strip, drop the name, then drop the strip.
    #[test]
    fn steps_of_one_element_can_be_apart_in_the_list() {
        let bar = || {
            vec![
                element("", &["name"]),
                element("  ", &["tally"]),
                element("  ", &["strip of modes", "strip"]),
            ]
        };
        for (width, want) in [
            (27, "name  tally  strip of modes"),
            (26, "name  tally  strip"),
            (17, "tally  strip"),
            (11, "tally"),
        ] {
            assert_eq!(line(bar(), "sns", width), want, "width {width}");
        }
    }

    /// Drop `a` before `big element`, even at widths where we could keep `a`
    /// by dropping only `big element`.
    #[test]
    fn shedding_never_skips_a_step_or_restores_an_element() {
        let bar = || {
            vec![
                element("", &["keep"]),
                element(" ", &["a"]),
                element(" ", &["big element"]),
            ]
        };
        assert_eq!(line(bar(), "ab", 18), "keep a big element");
        assert_eq!(line(bar(), "ab", 17), "keep big element");
        // Even at six columns, don't restore `a` to fill the gap.
        assert_eq!(line(bar(), "ab", 15), "keep");
        assert_eq!(line(bar(), "ab", 6), "keep");
    }

    /// Ignore steps for an omitted element and for one with no form left.
    #[test]
    fn steps_for_absent_elements_change_nothing() {
        let bar = || {
            vec![
                element("", &["keep"]),
                Element {
                    key: 'x',
                    sep: " ",
                    forms: Vec::new(),
                },
                element(" ", &["a"]),
                element(" ", &["b"]),
            ]
        };
        assert_eq!(line(bar(), "xaaab", 8), "keep a b");
        assert_eq!(line(bar(), "xaaab", 7), "keep b");
        assert_eq!(line(bar(), "xaaab", 5), "keep");
    }

    /// Omit the separator only before the first visible element.
    #[test]
    fn the_first_visible_element_has_no_gap() {
        let bar = || {
            vec![
                element("    ", &["first"]),
                element("  ", &["second"]),
                element(" · ", &["third"]),
            ]
        };
        assert_eq!(line(bar(), "fs", 21), "first  second · third");
        assert_eq!(line(bar(), "fs", 20), "second · third");
        assert_eq!(line(bar(), "fs", 13), "third");
    }

    /// Return each element's key with its text, including the separator.
    #[test]
    fn pieces_carry_the_key_of_their_element() {
        let bar = vec![
            element("", &["name"]),
            element("   ", &["tally"]),
            element(" · ", &["position"]),
        ];
        assert_eq!(
            fit(bar, &['n'], None, 18),
            vec![('t', "tally".to_string()), ('p', " · position".to_string())]
        );
    }

    /// Shorten the title to 12 columns before dropping the hint. Then use the
    /// space we freed to show more of the title.
    #[test]
    fn the_elastic_element_gives_up_width_first_and_gets_it_back() {
        let fitted = |title: &str, width| {
            let bar = vec![
                element("", &["[tag]"]),
                element(" ", &[title]),
                element("  ", &["hint"]),
            ];
            let key = title.chars().next();
            join(&fit(bar, &['h', key.unwrap()], key, width))
        };
        let long = "a title of 24 columns ok";
        for (width, want) in [
            (36, "[tag] a title of 24 columns ok  hint"),
            (35, "[tag] a title of 24 columns …  hint"),
            (34, "[tag] a title of 24 columns…  hint"),
            (24, "[tag] a title of …  hint"),
            (23, "[tag] a title of 24 co…"),
            (18, "[tag] a title of …"),
            (17, "[tag]"),
        ] {
            assert_eq!(fitted(long, width), want, "width {width}");
        }
        // Keep a short title whole or drop it entirely.
        assert_eq!(fitted("a title", 19), "[tag] a title  hint");
        assert_eq!(fitted("a title", 18), "[tag] a title");
        assert_eq!(fitted("a title", 12), "[tag]");
    }

    /// Truncate the last element only after exhausting `shed`.
    #[test]
    fn the_last_element_is_cut_when_wider_than_the_bar() {
        let bar = || vec![element("", &["tag"]), element("  ", &["message"])];
        for (width, want) in [
            (12, "tag  message"),
            (11, "message"),
            (7, "message"),
            (6, "messa…"),
            (1, "…"),
            (0, ""),
        ] {
            assert_eq!(line(bar(), "t", width), want, "width {width}");
        }
    }

    /// With several elements left after the last step, truncate at the right
    /// edge. Leave any spare column blank.
    #[test]
    fn what_is_left_after_the_last_step_is_cut_from_the_right() {
        let bar = || vec![element("", &["日本語"]), element(" ", &["b"])];
        assert_eq!(line(bar(), "", 8), "日本語 b");
        assert_eq!(line(bar(), "", 7), "日本語…");
        // Use three columns for `日…` and leave the fourth blank.
        assert_eq!(line(bar(), "", 4), "日…");
    }

    /// Measure `\r\n` as two spaces after replacing control characters.
    #[test]
    fn control_characters_are_measured_as_drawn() {
        let bar = || vec![element("", &["tag"]), element(" ", &["a\r\nb"])];
        assert_eq!(line(bar(), "t", 8), "tag a  b");
        assert_eq!(line(bar(), "t", 7), "a  b");
    }

    /// Check the width of the complete line. With some Unicode sequences, we
    /// can miscount columns by counting characters or summing their widths.
    #[test]
    fn the_total_never_exceeds_the_width() {
        let texts = [
            "",
            "plain text that is long enough to cut",
            "日本語のタイトルがここに続いています",
            "\u{26A0}\u{FE0F}\u{26A0}\u{FE0F} warning \u{26A0}\u{FE0F}",
            "\u{FE0F}\u{20E3}1\u{FE0F}\u{20E3} keycaps",
            "\u{231A}\u{FE0E}\u{231A}\u{FE0E}",
            "\u{200D}\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}",
            "line\r\nbreak\tand tab\u{1b}[31m",
        ];
        let bar = |a: &str, b: &str, c: &str| {
            [('a', "", a), ('b', " ", b), ('c', " · ", c)]
                .map(|(key, sep, text)| Element {
                    key,
                    sep,
                    forms: vec![text.to_string(), truncate(text, 5)],
                })
                .into()
        };
        for a in texts {
            for b in texts {
                for shed in ["", "ccb", "abcabc"] {
                    let steps: Vec<char> = shed.chars().collect();
                    for elastic in [None, Some('b')] {
                        for width in 0..=60 {
                            let got = join(&fit(bar(a, b, a), &steps, elastic, width));
                            assert!(
                                got.width() <= width,
                                "width {width}, shed {shed:?}, elastic {elastic:?}: {got:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
