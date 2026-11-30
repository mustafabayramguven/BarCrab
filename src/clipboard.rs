//! In-memory clipboard ring (last 25 text copies, never written to disk).
//!
//! The Wayland side (`ext-data-control-v1` / `zwlr_data_control_v1`) lives in `app.rs`;
//! this module only stores, dedupes and searches entries.

use std::collections::VecDeque;
use std::time::Instant;

/// Maximum number of entries kept (pinned entries count toward the limit).
pub const MAX_ENTRIES: usize = 25;
/// Maximum bytes stored per entry (longer copies are truncated on a char boundary).
pub const MAX_ENTRY_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ClipEntry {
    pub text: String,
    pub at: Instant,
    pub pinned: bool,
}

impl ClipEntry {
    /// Single-line preview (whitespace collapsed, max ~120 chars).
    pub fn preview(&self) -> String {
        let mut out = String::with_capacity(120);
        let mut last_space = false;
        for c in self.text.chars() {
            let c = if c.is_whitespace() { ' ' } else { c };
            if c == ' ' {
                if last_space {
                    continue;
                }
                last_space = true;
            } else {
                last_space = false;
            }
            out.push(c);
            if out.chars().count() >= 120 {
                out.push('…');
                break;
            }
        }
        out.trim().to_string()
    }

    pub fn looks_like_link(&self) -> bool {
        let t = self.text.trim_start();
        t.starts_with("http://") || t.starts_with("https://") || t.starts_with("file://")
    }

    pub fn looks_like_command(&self) -> bool {
        let t = self.text.trim_start();
        !t.contains('\n')
            && [
                "git ",
                "cargo ",
                "sudo ",
                "cd ",
                "ls",
                "barcrab ",
                "systemctl ",
                "pacman ",
                "yay ",
                "paru ",
            ]
            .iter()
            .any(|p| t.starts_with(p))
    }

    pub fn looks_like_hash(&self) -> bool {
        let t = self.text.trim();
        t.len() >= 16 && t.len() <= 128 && t.chars().all(|c| c.is_ascii_hexdigit())
    }
}

/// Human Turkish "time ago" label.
pub fn ago(at: Instant) -> String {
    let s = at.elapsed().as_secs();
    if s < 45 {
        "şimdi".into()
    } else if s < 3600 {
        format!("{} dk", (s / 60).max(1))
    } else if s < 86_400 {
        format!("{} sa", s / 3600)
    } else {
        format!("{} g", s / 86_400)
    }
}

#[derive(Debug, Default)]
pub struct ClipboardRing {
    entries: VecDeque<ClipEntry>,
    /// Text we set ourselves (ignored when it echoes back as a new selection).
    pub last_self_set: Option<String>,
}

impl ClipboardRing {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, idx: usize) -> Option<&ClipEntry> {
        self.entries.get(idx)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ClipEntry> {
        self.entries.iter()
    }

    /// Record a new copy. Returns `true` if the ring changed.
    pub fn push(&mut self, text: String) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        let mut text = text;
        if text.len() > MAX_ENTRY_BYTES {
            let mut cut = MAX_ENTRY_BYTES;
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
        }
        if let Some(pos) = self.entries.iter().position(|e| e.text == text) {
            if let Some(mut e) = self.entries.remove(pos) {
                e.at = Instant::now();
                self.entries.push_front(e);
            }
            return pos != 0;
        }
        self.entries.push_front(ClipEntry {
            text,
            at: Instant::now(),
            pinned: false,
        });
        while self.entries.len() > MAX_ENTRIES {
            // Evict the oldest unpinned entry
            if let Some(pos) = self.entries.iter().rposition(|e| !e.pinned) {
                self.entries.remove(pos);
            } else {
                self.entries.pop_back();
            }
        }
        true
    }

    /// Move an entry to the front (after re-copying it) and return its text.
    pub fn promote(&mut self, idx: usize) -> Option<String> {
        let mut e = self.entries.remove(idx)?;
        e.at = Instant::now();
        let text = e.text.clone();
        self.entries.push_front(e);
        Some(text)
    }

    pub fn toggle_pin(&mut self, idx: usize) -> bool {
        if let Some(e) = self.entries.get_mut(idx) {
            e.pinned = !e.pinned;
            return true;
        }
        false
    }

    pub fn remove(&mut self, idx: usize) -> bool {
        self.entries.remove(idx).is_some()
    }

    /// Remove every unpinned entry.
    pub fn clear_unpinned(&mut self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.pinned);
        before - self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_dedupes_caps_and_keeps_pins() {
        let mut r = ClipboardRing::new();
        assert!(!r.push("   ".into()));
        r.push("pin me".into());
        assert!(r.toggle_pin(0));
        for i in 0..40 {
            r.push(format!("item {i}"));
        }
        assert_eq!(r.len(), MAX_ENTRIES);
        assert!(r.iter().any(|e| e.text == "pin me" && e.pinned));
        r.push("item 20".into());
        assert_eq!(r.get(0).map(|e| e.text.as_str()), Some("item 20"));
        let cleared = r.clear_unpinned();
        assert_eq!(cleared, MAX_ENTRIES - 1);
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn huge_entries_are_truncated_on_char_boundary() {
        let mut r = ClipboardRing::new();
        let big = "ş".repeat(MAX_ENTRY_BYTES);
        r.push(big);
        let e = r.get(0).expect("entry");
        assert!(e.text.len() <= MAX_ENTRY_BYTES);
        assert!(e.preview().chars().count() <= 121);
    }
}
