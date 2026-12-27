//! Patterns that once gave a different answer from PCRE2, on every engine.
//!
//! Each row is a pattern, a text, and what PCRE2 finds: the span of every match
//! and of its groups. Random patterns compared against PCRE2 turned them up, so
//! they look odd; each is the smallest one that showed its fault.

use regexr::RegexBuilder;

type Span = Option<(usize, usize)>;

#[rustfmt::skip]
const CASES: &[(&str, &str, &[&[Span]])] = &[
    // An unbounded repeat of more than one byte, with a minimum above one.
    ("世{2,}", "世世世世", &[&[Some((0, 12))]]),
    ("(?:ab){2,}", "xabababab", &[&[Some((1, 9))]]),
    ("a世{2,}", "a世世世", &[&[Some((0, 10))]]),
    // A bounded repeat whose body can be empty.
    ("(?:a?){2,}b", "aaAaaab", &[&[Some((3, 7))]]),
    ("(?:c{0,2}){2,3}a", "ccccca", &[&[Some((0, 6))]]),
    // A repeated group around a Unicode class.
    (r"(\p{L})*", "abc", &[&[Some((0, 3)), Some((2, 3))]]),
    (r"(\p{L})*x", "abcx", &[&[Some((0, 4)), Some((2, 3))]]),
    (r"[世a]+\p{Lu}", "世aB", &[&[Some((0, 5))]]),
    (r"[é-ü]*\p{Lu}", "ééA", &[&[Some((0, 5))]]),
    // An optional copy that fails after opening its group.
    (r"(\p{N}){1,3}", "a1_12", &[&[Some((1, 2)), Some((1, 2))], &[Some((3, 5)), Some((4, 5))]]),
    // Groups set inside a lookaround.
    (r"(?=.*(\d))\w+", "ab3", &[&[Some((0, 3)), Some((2, 3))]]),
    ("(?<=(a))b", "ab", &[&[Some((1, 2)), Some((0, 1))]]),
    ("(?!(a))b", "b", &[&[Some((0, 1)), None]]),
    // Backreferences into and out of lookarounds.
    (r"(a)(?=\1)", "aab", &[&[Some((0, 1)), Some((0, 1))]]),
    (r"(a)(?!\1)", "aab", &[&[Some((1, 2)), Some((1, 2))]]),
    (r"(ab)c(?<=\1c)", "abc", &[&[Some((0, 3)), Some((0, 2))]]),
    (r"(a|b)(?<!\1\1)", "aab", &[&[Some((0, 1)), Some((0, 1))], &[Some((2, 3)), Some((2, 3))]]),
    (r"(?=(a|b))\1c", "xbc", &[&[Some((1, 3)), Some((1, 2))]]),
    (r"(\w)(?!.*\1)", "abab", &[&[Some((2, 3)), Some((2, 3))], &[Some((3, 4)), Some((3, 4))]]),
    (r"(?<=a|b)(?:(x)|y)\1?", "byaxx", &[&[Some((1, 2)), None], &[Some((3, 5)), Some((3, 4))]]),
    // A lookaround is decided once: its other ways to match are not tried.
    (r"(?=(a+))\1ab", "aaab", &[]),
    // A backreference inside its own group.
    (r"(\1).", "", &[]),
    (r"(?:(a|\1b)){2}c", "aabc", &[&[Some((0, 4)), Some((1, 3))]]),
    // No match starts inside a character.
    (r"\B(\1[^\d])*?", "aß", &[&[Some((3, 3)), None]]),
    // Backreferences under `(?i)`.
    (r"(?i)(a)\1", "aA", &[&[Some((0, 2)), Some((0, 1))]]),
    (r"(?i)(é)-\1", "É-é", &[&[Some((0, 5)), Some((0, 2))]]),
    // U+212A KELVIN SIGN folds to `k` and is three bytes long.
    (r"(?i)(k)\1", "k\u{212A}", &[&[Some((0, 4)), Some((0, 1))]]),
    // Letter case under `(?i)`.
    (r"(?i)\p{Lu}\z", "aAb", &[&[Some((2, 3))]]),
    (r"(?i)\P{Lu}", "aA1", &[&[Some((2, 3))]]),
    ("(?i)[\u{100}-\u{2100}]", "s", &[&[Some((0, 1))]]),
];

#[test]
fn matches_and_groups_agree_with_pcre2() {
    let mut wrong = Vec::new();
    for &(pattern, text, expected) in CASES {
        for jit in [false, true] {
            let re = RegexBuilder::new(pattern).jit(jit).build().unwrap();
            let name = re.engine_name();

            let found: Vec<Span> = re
                .find_iter(text)
                .map(|m| Some((m.start(), m.end())))
                .filter(|m| m.is_some_and(|(s, e)| s != e) || expected.iter().any(|g| g[0] == *m))
                .collect();
            let spans: Vec<Span> = expected.iter().map(|groups| groups[0]).collect();
            if found != spans {
                wrong.push(format!("{pattern:?} on {text:?} ({name}): find {found:?}"));
            }

            let captured: Vec<Vec<Span>> = re
                .captures_iter(text)
                .map(|caps| {
                    (0..caps.len())
                        .map(|i| caps.get(i).map(|m| (m.start(), m.end())))
                        .collect::<Vec<_>>()
                })
                .filter(|g| {
                    g[0].is_some_and(|(s, e)| s != e) || expected.iter().any(|x| x[0] == g[0])
                })
                .collect();
            if captured != expected {
                wrong.push(format!(
                    "{pattern:?} on {text:?} ({name}): captures {captured:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_unicode_boundary_sees_letters_of_several_bytes() {
    let spans = |pattern: &str, text: &str, jit: bool| -> Vec<(usize, usize)> {
        let re = RegexBuilder::new(pattern).jit(jit).build().unwrap();
        re.find_iter(text).map(|m| (m.start(), m.end())).collect()
    };
    for jit in [false, true] {
        assert_eq!(
            spans(r"(?u)\b", "é-漢a", jit),
            [(0, 0), (2, 2), (3, 3), (7, 7)]
        );
        assert_eq!(spans(r"(?u)\bé\b", "é té é1 é", jit), [(0, 2), (11, 13)]);
        assert_eq!(spans(r"(?u)a\B", "aé a-", jit), [(0, 1)]);
        // Without `u` a word is ASCII, also behind a group that sets it.
        assert_eq!(spans(r"(?u:\bт)\b", "т т1", jit), [(3, 5)]);
        assert_eq!(spans(r"\ba\b", "éa a", jit), [(2, 3), (4, 5)]);
    }
}
