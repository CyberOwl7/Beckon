//! Fuzzy matching for the menu's search box.

use std::borrow::Cow;

/// Text as search compares it: lower case and without accents, so "cafe" finds
/// "Café" and "uber" finds "Über".
pub fn fold(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        return if s.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(s.to_ascii_lowercase())
        } else {
            Cow::Borrowed(s)
        };
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        match plain(c) {
            Some(p) => out.push_str(p),
            None => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// A lower-case Latin letter without its accent (which may be a character of
/// its own, as in names from a Mac). None for all others.
fn plain(c: char) -> Option<&'static str> {
    Some(match c {
        '\u{300}'..='\u{36F}' => "",
        'à'..='å' | 'ā' | 'ă' | 'ą' | 'ǎ' | 'ạ'..='ặ' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ẹ'..='ệ' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ǐ' | 'ỉ' | 'ị' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ơ' | 'ǒ' | 'ọ'..='ợ' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'þ' => "th",
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' | 'ǔ' | 'ụ'..='ự' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' | 'ỳ'..='ỹ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        _ => return None,
    })
}

/// Scores how well `query` matches `text` (case and accents don't matter).
/// Higher is better; None means no match. Prefix > word start > substring >
/// in-order letters.
pub fn score(query: &str, text: &str) -> Option<u32> {
    score_as(query, text, false)
}

/// The same for the name of an app, where the start of any word counts nearly
/// as much as the start of the name: many begin with who makes them, which
/// nobody types ("wave link" for "Elgato Wave Link").
pub fn score_app(query: &str, name: &str) -> Option<u32> {
    score_as(query, name, true)
}

fn score_as(query: &str, text: &str, app: bool) -> Option<u32> {
    let q = fold(query.trim());
    if q.is_empty() {
        return Some(1);
    }
    let t = fold(text);
    if t.starts_with(&*q) {
        return Some(1000 - t.len().min(500) as u32);
    }
    if let Some(pos) = t.find(&*q) {
        let at_word = pos == 0 || !t[..pos].chars().last().is_some_and(char::is_alphanumeric);
        if app && at_word {
            return Some(960 - pos.min(8) as u32);
        }
        let base = if at_word { 800 } else { 600 };
        return Some(base - pos.min(300) as u32);
    }
    // Every word of the query starts a word of the text ("vs code" -> "Visual Studio Code").
    let words: Vec<&str> = t
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let qwords: Vec<&str> = q.split_whitespace().collect();
    if qwords.len() > 1
        && qwords
            .iter()
            .all(|qw| words.iter().any(|w| w.starts_with(qw)))
    {
        return Some(500);
    }
    // Initials ("vsc" -> "Visual Studio Code").
    let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
    if initials.starts_with(&*q) {
        return Some(450);
    }
    // Letters in order, with a penalty for gaps.
    let mut gaps = 0u32;
    let mut it = t.chars();
    for qc in q.chars().filter(|c| !c.is_whitespace()) {
        let mut found = false;
        for tc in it.by_ref() {
            if tc == qc {
                found = true;
                break;
            }
            gaps += 1;
        }
        if !found {
            return None;
        }
    }
    // Letters scattered across a long name ("wifi" in "Golf With Your
    // Friends") are noise, not a match.
    let qlen = q.chars().filter(|c| !c.is_whitespace()).count() as u32;
    if gaps > qlen * 2 {
        return None;
    }
    Some(300u32.saturating_sub(gaps.min(250)))
}

#[cfg(test)]
mod tests {
    use super::{fold, score, score_app};

    #[test]
    fn an_app_is_found_by_any_word_of_its_name() {
        let app = score_app("wave link", "Elgato Wave Link").unwrap();
        assert!(app > score("wave link", "Elgato Wave Link").unwrap());
        // Its own start is still better, and the rest is as for other text.
        assert!(app < score_app("wave link", "Wave Link").unwrap());
        for (q, name) in [("ave", "Wave Link"), ("wl", "Wave Link"), ("wave", "Wave")] {
            assert_eq!(score_app(q, name), score(q, name));
        }
    }

    #[test]
    fn ranks_sensibly() {
        let prefix = score("fire", "Firefox").unwrap();
        let word = score("fox", "Fire fox").unwrap();
        let sub = score("efo", "Firefox").unwrap();
        let initials = score("vsc", "Visual Studio Code").unwrap();
        let fuzzy = score("ffx", "Firefox").unwrap();
        assert!(prefix > word && word > sub && sub > initials && initials > fuzzy);
        assert!(score("zzz", "Firefox").is_none());
        assert!(score("wifi", "Golf With Your Friends").is_none());
        assert!(score("vs code", "Visual Studio Code").is_some());
    }

    #[test]
    fn accents_do_not_matter() {
        assert_eq!(fold("Crème Brûlée"), "creme brulee");
        assert_eq!(
            fold("Łódź, Žižkov, Straße, İzmir"),
            "lodz, zizkov, strasse, izmir"
        );
        assert_eq!(fold("Tiếng Việt"), "tieng viet");
        // The accent as a character of its own.
        assert_eq!(fold("re\u{301}sume\u{301}"), "resume");
        assert_eq!(fold("日本語 Привет"), "日本語 привет");
        assert_eq!(score("pokemon", "Pokémon"), score("pokémon", "Pokemon"));
        assert!(score("uber", "Über uns").unwrap() > score("uber", "zuber").unwrap());
    }
}
