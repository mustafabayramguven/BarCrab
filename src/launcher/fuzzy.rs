//! Tiny fzf-style fuzzy matcher written from scratch (no external crates).
//!
//! - Case- and Turkish-diacritic-insensitive (`ı/İ/I → i`, `ş → s`, `ğ → g`, `ü → u`, ...)
//! - Optimal subsequence alignment in `O(query × text)` via a linear-gap DP
//! - Bonuses for prefix, word-boundary, camelCase and consecutive matches

/// Fold a character for matching (lowercase + Turkish/Latin diacritics → ASCII base).
pub fn fold_char(c: char) -> char {
    match c {
        'ı' | 'İ' | 'I' | 'î' | 'Î' | 'ï' | 'í' | 'ì' => 'i',
        'ş' | 'Ş' | 'ß' => 's',
        'ğ' | 'Ğ' => 'g',
        'ü' | 'Ü' | 'û' | 'ú' | 'ù' => 'u',
        'ö' | 'Ö' | 'ô' | 'ó' | 'ò' | 'ø' => 'o',
        'ç' | 'Ç' => 'c',
        'â' | 'Â' | 'á' | 'à' | 'ä' | 'ã' | 'å' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'É' => 'e',
        'ñ' => 'n',
        _ => {
            let mut lower = c.to_lowercase();
            lower.next().unwrap_or(c)
        }
    }
}

/// Fold a whole string for matching.
pub fn fold(s: &str) -> String {
    s.chars().map(fold_char).collect()
}

#[inline]
fn is_boundary(prev: Option<char>, cur: char) -> bool {
    match prev {
        None => true,
        Some(p) => {
            matches!(p, ' ' | '-' | '_' | '.' | '/' | ':' | '(' | '[')
                || (p.is_lowercase() && cur.is_uppercase())
                || (!p.is_alphanumeric() && cur.is_alphanumeric())
        }
    }
}

/// Result of a successful fuzzy match.
#[derive(Debug, Clone, PartialEq)]
pub struct FuzzyMatch {
    pub score: f32,
    /// Matched character indices in the *original* text (by `char` position).
    pub positions: Vec<usize>,
}

const SCORE_MATCH: f32 = 16.0;
const BONUS_FIRST: f32 = 14.0;
const BONUS_BOUNDARY: f32 = 10.0;
const BONUS_CONSECUTIVE: f32 = 11.0;
const GAP_START: f32 = 5.0;
const GAP_EXTEND: f32 = 1.0;

/// Fuzzy-match `query` against `text`. Returns `None` if `query` is not a subsequence.
pub fn fuzzy_match(query: &str, text: &str) -> Option<FuzzyMatch> {
    let q: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(fold_char)
        .collect();
    if q.is_empty() {
        return Some(FuzzyMatch {
            score: 0.0,
            positions: Vec::new(),
        });
    }
    let orig: Vec<char> = text.chars().collect();
    let t: Vec<char> = orig.iter().map(|&c| fold_char(c)).collect();
    let n = t.len();
    let m = q.len();
    if m > n || n > 512 {
        return None;
    }

    // Quick subsequence rejection
    {
        let mut qi = 0;
        for &c in &t {
            if qi < m && c == q[qi] {
                qi += 1;
            }
        }
        if qi < m {
            return None;
        }
    }

    let bonus: Vec<f32> = (0..n)
        .map(|j| {
            let prev = if j == 0 { None } else { Some(orig[j - 1]) };
            if j == 0 {
                BONUS_FIRST
            } else if is_boundary(prev, orig[j]) {
                BONUS_BOUNDARY
            } else {
                0.0
            }
        })
        .collect();

    const NEG: f32 = -1.0e9;
    // dp[i][j]: best score with q[i] matched exactly at t[j]
    let mut dp = vec![NEG; m * n];
    let mut back = vec![u16::MAX; m * n];

    for j in 0..n {
        if t[j] == q[0] {
            // Penalize skipping leading characters a little (prefer early matches)
            dp[j] = SCORE_MATCH + bonus[j] - (j as f32 * 0.15).min(4.0);
        }
    }

    for i in 1..m {
        // best_gap: max over k <= j-2 of dp[i-1][k] - gap(j-k-1), maintained incrementally.
        let mut best_gap = NEG;
        let mut best_gap_k: u16 = u16::MAX;
        for j in 1..n {
            // Extend previous gap candidate by one more skipped char
            if best_gap > NEG {
                best_gap -= GAP_EXTEND;
            }
            if j >= 2 {
                let cand = dp[(i - 1) * n + (j - 2)];
                if cand > NEG && cand - GAP_START > best_gap {
                    best_gap = cand - GAP_START;
                    best_gap_k = (j - 2) as u16;
                }
            }
            if t[j] != q[i] {
                continue;
            }
            let consec = dp[(i - 1) * n + (j - 1)];
            let mut best = NEG;
            let mut from = u16::MAX;
            if consec > NEG {
                best = consec + BONUS_CONSECUTIVE;
                from = (j - 1) as u16;
            }
            if best_gap > best {
                best = best_gap;
                from = best_gap_k;
            }
            if best > NEG {
                dp[i * n + j] = best + SCORE_MATCH + bonus[j];
                back[i * n + j] = from;
            }
        }
    }

    // Best end position for the last query char
    let mut best_j = None;
    let mut best_score = NEG;
    for j in 0..n {
        let v = dp[(m - 1) * n + j];
        if v > best_score {
            best_score = v;
            best_j = Some(j);
        }
    }
    let mut j = best_j?;
    let mut positions = vec![0usize; m];
    for i in (0..m).rev() {
        positions[i] = j;
        if i > 0 {
            let prev = back[i * n + j];
            if prev == u16::MAX {
                return None;
            }
            j = prev as usize;
        }
    }

    // Whole-word / whole-prefix bonus
    let folded_text: String = t.iter().collect();
    let folded_query: String = q.iter().collect();
    let mut score = best_score;
    if folded_text.starts_with(&folded_query) {
        score += 22.0;
    }
    if folded_text == folded_query {
        score += 30.0;
    } else if folded_text.contains(&folded_query) {
        // Contiguous substring (e.g. "fir" inside "GNOME Firmware") beats scattered hits
        score += 8.0;
    }
    // Shorter texts win ties
    score -= (n as f32 * 0.05).min(3.0);

    Some(FuzzyMatch { score, positions })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_prefix_and_boundaries() {
        let a = fuzzy_match("fir", "Firefox").expect("firefox");
        assert_eq!(a.positions, vec![0, 1, 2]);
        let b = fuzzy_match("fir", "GNOME Firmware").expect("firmware");
        assert_eq!(b.positions, vec![6, 7, 8]);
        let c = fuzzy_match("fir", "File Roller").expect("file roller");
        assert!(
            a.score > b.score && b.score > c.score,
            "scores: {} {} {}",
            a.score,
            b.score,
            c.score
        );
        assert!(fuzzy_match("xyz", "Firefox").is_none());
    }

    #[test]
    fn turkish_folding_matches_both_ways() {
        assert!(fuzzy_match("gorev", "Görev Yöneticisi").is_some());
        assert!(fuzzy_match("ayar", "AYARLAR").is_some());
        assert!(fuzzy_match("sistem", "Sİstem İzleyici").is_some());
        assert!(fuzzy_match("vsc", "Visual Studio Code").is_some());
    }

    #[test]
    fn empty_query_and_long_text_are_safe() {
        assert_eq!(fuzzy_match("", "abc").map(|m| m.score), Some(0.0));
        let long = "a".repeat(2000);
        assert!(fuzzy_match("aa", &long).is_none());
        assert!(fuzzy_match("abcdef", "abc").is_none());
    }
}
