//! Display formatting for transit stop names and headsigns: all-caps
//! title-casing with initialisms preserved, direction-code stripping, and
//! shared station-suffix trimming.

/// Whether a string has letters and they're all capitals (Python's isupper).
fn is_upper(s: &str) -> bool {
    let mut cased = false;
    for c in s.chars() {
        if c.is_lowercase() {
            return false;
        }
        if c.is_uppercase() {
            cased = true;
        }
    }
    cased
}

/// Python's str.title: a letter after a letter is lower case, any other upper.
fn python_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev = false;
    for c in s.chars() {
        if c.is_alphabetic() {
            if prev {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
            prev = true;
        } else {
            out.push(c);
            prev = false;
        }
    }
    out
}

const ABBREVIATIONS: [&str; 16] = [
    "st", "dr", "rd", "ln", "pl", "ct", "ctr", "blvd", "pkwy", "sq", "mt", "ft", "jr", "sr", "brg", "trl",
];

/// Words with no vowel that aren't street words are initials ("TC", "MLK").
fn initials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if !word.is_empty() {
            let lower = word.to_lowercase();
            if !lower.chars().any(|c| "aeiouy".contains(c)) && !ABBREVIATIONS.contains(&lower.as_str()) {
                out.push_str(&word.to_uppercase());
            } else {
                out.push_str(word);
            }
            word.clear();
        }
    };
    for c in text.chars() {
        if c.is_ascii_alphabetic() {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// A headsign from all capitals: "RED LINE TO LAMBERT AIRPORT" reads "Red
/// Line to Lambert Airport", and "BROADWAY TAYLOR TC" keeps its "TC".
pub fn headsign(text: &str) -> String {
    let text = text.trim();
    if is_upper(text) {
        initials(&python_title(text).replace(" To ", " to "))
    } else {
        text.to_string()
    }
}

/// A stop's name: title-cased from capitals (a ledger switch), without the
/// capital title-casing gives a possessive ("Laclede'S Landing").
pub fn title(text: &str) -> String {
    let text = text.trim();
    let t: Vec<char> = if is_upper(text) { initials(&python_title(text)) } else { text.to_string() }.chars().collect();
    let mut out = String::with_capacity(t.len());
    for (i, &c) in t.iter().enumerate() {
        let possessive =
            c == 'S' && i >= 2 && matches!(t[i - 1], '\'' | '\u{2019}') && t[i - 2].is_alphanumeric() && t.get(i + 1).is_none_or(|n| !n.is_alphanumeric());
        out.push(if possessive { 's' } else { c });
    }
    out
}

/// Feed-independent stop display cleanup, after optional ledger title casing.
/// Work on characters so names in every feed remain valid Unicode.
pub fn stop(text: &str) -> String {
    fn word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }
    fn separator(c: char) -> bool {
        matches!(c, '&' | '/' | '-' | ',' | ';' | '|')
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut kept_codes = String::with_capacity(text.len());
    let mut removed = false;
    let mut i = 0;
    while i < chars.len() {
        if !word(chars[i]) {
            let c = chars[i];
            if c == '@' {
                out.push_str(" & ");
                kept_codes.push_str(" & ");
            } else {
                out.push(c);
                kept_codes.push(c);
            }
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && word(chars[i]) {
            i += 1;
        }
        // A slash is part of a direction code only in N/B, S/B, E/B, W/B.
        if i == start + 1
            && "nsewNSEW".contains(chars[start])
            && chars.get(i) == Some(&'/')
            && chars.get(i + 1).is_some_and(|c| c.eq_ignore_ascii_case(&'b'))
            && chars.get(i + 2).is_none_or(|c| !word(*c))
        {
            i += 2;
        }
        let token: String = chars[start..i].iter().collect();
        let direction = ["NB", "SB", "EB", "WB", "N/B", "S/B", "E/B", "W/B"]
            .iter()
            .any(|s| token.eq_ignore_ascii_case(s));
        let digits = chars[start..i].iter().take_while(|c| c.is_ascii_digit()).count();
        let suffix: String = chars[start + digits..i].iter().collect();
        let token = if digits > 0 && ["st", "nd", "rd", "th"].iter().any(|s| suffix.eq_ignore_ascii_case(s)) {
            chars[start..start + digits].iter().collect::<String>() + &suffix.to_ascii_lowercase()
        } else {
            token
        };
        kept_codes.push_str(&token);
        if direction {
            removed = true;
        } else {
            out.push_str(&token);
        }
    }
    if !removed || !out.chars().any(word) {
        return kept_codes.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    // Only tidy separators after removing a code; ordinary punctuation such
    // as Amsterdam's comma, Clark/Lake and I-44 otherwise stays untouched.
    let mut tidy = String::with_capacity(out.len());
    let mut previous = None;
    for c in out.chars() {
        if !c.is_whitespace() {
            if separator(c) && previous.is_some_and(separator) {
                continue;
            }
            previous = Some(c);
        }
        tidy.push(c);
    }
    tidy.trim_matches(|c: char| c.is_whitespace() || separator(c))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The suffix every name shares (for example `"Transit Station"`), if they all
/// have one and it's the same: then it can go.
pub fn shared_suffix(names: &[&str]) -> Option<String> {
    let mut suffix: Option<String> = None;
    for n in names {
        let words: Vec<&str> = n.split_whitespace().collect();
        if words.len() < 3 || !words[words.len() - 1].eq_ignore_ascii_case("station") {
            return None;
        }
        let s = format!("{} {}", words[words.len() - 2], words[words.len() - 1]).to_lowercase();
        match &suffix {
            Some(x) if *x != s => return None,
            _ => suffix = Some(s),
        }
    }
    suffix
}

/// A name without a shared suffix (`shared_suffix`).
pub fn strip_suffix(name: &str, suffix: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    if words.len() >= 3 && format!("{} {}", words[words.len() - 2], words[words.len() - 1]).to_lowercase() == suffix {
        words[..words.len() - 2].join(" ")
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headsigns_from_capitals_are_title_cased() {
        assert_eq!(headsign("RED LINE TO SHILOH SCOTT"), "Red Line to Shiloh Scott");
        assert_eq!(headsign("TO CENTRAL WEST END TC"), "To Central West End TC");
        assert_eq!(headsign("BROADWAY TAYLOR TC"), "Broadway Taylor TC");
        assert_eq!(headsign("GRAND ST"), "Grand St");
        assert_eq!(headsign("Forest Park"), "Forest Park");
    }

    #[test]
    fn stop_ordinals_are_whole_words() {
        for (before, after) in [
            ("8TH & Pine", "8th & Pine"),
            ("42Nd, 1ST / 003rD / 11th", "42nd, 1st / 003rd / 11th"),
            ("1A 8THStreet A42Nd 8TH_St", "1A 8THStreet A42Nd 8TH_St"),
        ] {
            assert_eq!(stop(before), after);
        }
    }

    #[test]
    fn stop_intersections_and_directions() {
        for (before, after) in [
            ("Arsenal @ Morganford Eb", "Arsenal & Morganford"),
            ("Grand@Olive", "Grand & Olive"),
            ("Grand NB & Olive", "Grand & Olive"),
            ("NB Grand & Olive", "Grand & Olive"),
            ("Grand & NB & Olive", "Grand & Olive"),
            ("NB & Grand & SB", "Grand"),
            ("Grand, NB", "Grand"),
            ("Grand / N/B / Olive", "Grand / Olive"),
            ("Grand - E/B", "Grand"),
            ("NB", "NB"),
            ("n/b", "n/b"),
            ("NB & SB", "NB & SB"),
            ("NB @ EB", "NB & EB"),
            ("", ""),
            ("NB &", "NB &"),
            ("SNB NBS EB1 NB_St", "SNB NBS EB1 NB_St"),
        ] {
            assert_eq!(stop(before), after, "{before}");
        }
        for code in ["NB", "sb", "Eb", "wB", "N/B", "s/b", "E/b", "w/B"] {
            assert_eq!(stop(&format!("Grand {code} Olive")), "Grand Olive");
        }
    }

    #[test]
    fn stop_names_keep_other_languages_and_punctuation() {
        for name in [
            "Amsterdam, Centraal Station",
            "'s-Hertogenbosch, Station",
            "Düsseldorf Hbf",
            "Église d'Auteuil",
            "République – Château d’Eau",
            "東京駅",
            "Shrewsbury-Lansdowne I-44",
            "St Louis MLK TC",
            "Clark/Lake",
            "O'Fallon & Laclede’s Landing",
        ] {
            assert_eq!(stop(name), name);
        }
        assert_eq!(stop("Église@東京駅 Eb"), "Église & 東京駅");
        assert_eq!(stop("ÉB Nbé ８TH"), "ÉB Nbé ８TH");
    }

    #[test]
    fn stop_names_and_shared_suffixes() {
        assert_eq!(title("LACLEDE'S LANDING METROLINK STATION"), "Laclede's Landing Metrolink Station");
        assert_eq!(
            title("SHREWSBURY-LANSDOWNE I-44 METROLINK STATION"),
            "Shrewsbury-Lansdowne I-44 Metrolink Station"
        );
        assert_eq!(title("Lindell @ Euclid EB"), "Lindell @ Euclid EB");
        let names = ["Grand Metrolink Station", "Delmar Loop Metrolink Station"];
        let s = shared_suffix(&names).unwrap();
        assert_eq!(strip_suffix(names[1], &s), "Delmar Loop");
        assert_eq!(shared_suffix(&["Union Station", "Clark/Lake"]), None);
    }
}
