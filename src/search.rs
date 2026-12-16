//! Fuzzy matching for the menu's search box.

/// Scores how well `query` matches `text` (case-insensitive). Higher is better;
/// None means no match. Prefix > word start > substring > in-order letters.
pub fn score(query: &str, text: &str) -> Option<u32> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(1);
    }
    let t = text.to_lowercase();
    if t.starts_with(&q) {
        return Some(1000 - t.len().min(500) as u32);
    }
    if let Some(pos) = t.find(&q) {
        let at_word = pos == 0 || !t[..pos].chars().last().is_some_and(char::is_alphanumeric);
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
    if initials.starts_with(&q) {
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
    use super::score;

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
}
