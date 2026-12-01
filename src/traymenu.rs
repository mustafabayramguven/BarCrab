//! State of an open tray (DBusMenu) menu drawn inside the notch.
//!
//! The menu is a stack of levels: the root plus any submenus the user entered. Submenus
//! slide in as pages (‹ back) instead of cascading flyouts, so everything stays inside
//! the one morphing notch silhouette.

use crate::dbus::menu::MenuNode;
use crate::event::TrayIconRgba;

/// Header strip with the app icon/name (or ‹ submenu title) and the standing crab eyes.
pub const HEADER_H: f32 = 52.0;
pub const ROW_H: f32 = 34.0;
pub const SEP_H: f32 = 9.0;
pub const PAD_BOTTOM: f32 = 14.0;
/// Rows shown at once; longer menus scroll with the selection / mouse wheel.
pub const MAX_ROWS: usize = 12;
pub const MIN_WIDTH: f32 = 260.0;
pub const MAX_WIDTH: f32 = 400.0;

#[derive(Debug, Clone)]
pub struct TrayMenuState {
    /// Tray item key (`TrayItem::service`) the menu belongs to.
    pub service: String,
    pub bus_name: String,
    pub menu_path: String,
    pub title: String,
    pub icon: Option<TrayIconRgba>,
    pub root: MenuNode,
    /// Ids of the submenus entered, outermost first.
    pub stack: Vec<i32>,
    /// Index into [`TrayMenuState::rows`] of the highlighted row.
    pub selected: Option<usize>,
    /// First visible row when the level is longer than [`MAX_ROWS`].
    pub scroll: usize,
}

impl TrayMenuState {
    pub fn new(
        service: String,
        bus_name: String,
        menu_path: String,
        title: String,
        icon: Option<TrayIconRgba>,
        root: MenuNode,
    ) -> Self {
        Self {
            service,
            bus_name,
            menu_path,
            title,
            icon,
            root,
            stack: Vec::new(),
            selected: None,
            scroll: 0,
        }
    }

    /// The level currently shown (root, or the innermost entered submenu that still exists).
    pub fn level(&self) -> &MenuNode {
        self.stack
            .last()
            .and_then(|id| self.root.find(*id))
            .unwrap_or(&self.root)
    }

    pub fn rows(&self) -> Vec<&MenuNode> {
        self.level().visible_children()
    }

    pub fn selected_node(&self) -> Option<&MenuNode> {
        let rows = self.rows();
        self.selected.and_then(|i| rows.get(i).copied())
    }

    /// Title of the current submenu (`None` at the root).
    pub fn submenu_title(&self) -> Option<&str> {
        if self.stack.is_empty() {
            None
        } else {
            Some(self.level().label.as_str())
        }
    }

    /// Move the highlight by `delta`, skipping separators and disabled items, wrapping around.
    pub fn move_selection(&mut self, delta: i32) {
        let rows = self.rows();
        let n = rows.len();
        if n == 0 || delta == 0 {
            return;
        }
        let step = delta.signum();
        let mut idx = match self.selected {
            Some(i) => i as i32,
            None if step > 0 => -1,
            None => n as i32,
        };
        for _ in 0..n {
            idx = (idx + step).rem_euclid(n as i32);
            if rows[idx as usize].is_activatable() {
                self.selected = Some(idx as usize);
                self.ensure_visible();
                return;
            }
        }
    }

    /// Highlight a row by index (mouse hover); separators/disabled rows clear the highlight.
    pub fn hover(&mut self, idx: usize) {
        let ok = self.rows().get(idx).is_some_and(|n| n.is_activatable());
        self.selected = ok.then_some(idx);
    }

    /// Enter a submenu. Returns `false` if `id` is not a submenu of the current level.
    pub fn enter(&mut self, id: i32) -> bool {
        let is_sub = self
            .rows()
            .iter()
            .any(|n| n.id == id && n.submenu && n.is_activatable());
        if is_sub {
            self.stack.push(id);
            self.selected = None;
            self.scroll = 0;
            self.move_selection(1);
        }
        is_sub
    }

    /// Leave the current submenu. Returns `false` at the root.
    pub fn back(&mut self) -> bool {
        let Some(left) = self.stack.pop() else {
            return false;
        };
        self.scroll = 0;
        self.selected = self.rows().iter().position(|n| n.id == left);
        self.ensure_visible();
        true
    }

    /// Swap in a fresh layout (after `AboutToShow`), keeping the user's place when possible.
    pub fn replace_root(&mut self, root: MenuNode) {
        let sel_id = self.selected_node().map(|n| n.id);
        self.root = root;
        while let Some(id) = self.stack.last() {
            if self.root.find(*id).is_some() {
                break;
            }
            self.stack.pop();
        }
        self.selected = sel_id.and_then(|id| self.rows().iter().position(|n| n.id == id));
        let n = self.rows().len();
        self.scroll = self.scroll.min(n.saturating_sub(MAX_ROWS));
        self.ensure_visible();
    }

    pub fn scroll_by(&mut self, delta: i32) {
        let n = self.rows().len();
        let max = n.saturating_sub(MAX_ROWS) as i32;
        self.scroll = (self.scroll as i32 + delta).clamp(0, max) as usize;
    }

    fn ensure_visible(&mut self) {
        if let Some(i) = self.selected {
            if i < self.scroll {
                self.scroll = i;
            } else if i >= self.scroll + MAX_ROWS {
                self.scroll = i + 1 - MAX_ROWS;
            }
        }
    }

    /// Rows currently on screen: `(row index, node)`.
    pub fn visible_window(&self) -> Vec<(usize, &MenuNode)> {
        self.rows()
            .into_iter()
            .enumerate()
            .skip(self.scroll)
            .take(MAX_ROWS)
            .collect()
    }

    /// Height of the open menu (logical px) for the notch spring target.
    pub fn content_height(&self) -> f32 {
        let body: f32 = self
            .visible_window()
            .iter()
            .map(|(_, n)| if n.separator { SEP_H } else { ROW_H })
            .sum();
        HEADER_H + body.max(ROW_H) + PAD_BOTTOM
    }

    /// Width from the longest label (+ toggle gutter, shortcut and chevron room).
    pub fn content_width(&self) -> f32 {
        let longest = self
            .rows()
            .iter()
            .map(|n| n.label.chars().count() as f32 * 7.4 + n.shortcut.chars().count() as f32 * 6.6)
            .fold(0.0_f32, f32::max);
        let title = self.title.chars().count() as f32 * 7.4 * 2.0 + 90.0;
        (longest + 118.0).max(title).clamp(MIN_WIDTH, MAX_WIDTH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i32, label: &str) -> MenuNode {
        MenuNode {
            id,
            label: label.into(),
            ..MenuNode::default()
        }
    }

    fn sample() -> TrayMenuState {
        let mut disabled = item(4, "Güncellemeleri denetle");
        disabled.enabled = false;
        let mut status = item(3, "Durum");
        status.submenu = true;
        status.children = vec![item(31, "Çevrimiçi"), item(32, "Meşgul")];
        let root = MenuNode {
            children: vec![
                item(1, "Pencereyi göster"),
                MenuNode {
                    id: 2,
                    separator: true,
                    ..MenuNode::default()
                },
                status,
                disabled,
                item(5, "Çık"),
            ],
            ..MenuNode::default()
        };
        TrayMenuState::new(
            "svc".into(),
            ":1.5".into(),
            "/MenuBar".into(),
            "Yeşil".into(),
            None,
            root,
        )
    }

    #[test]
    fn keyboard_skips_separators_and_disabled_and_wraps() {
        let mut m = sample();
        m.move_selection(1);
        assert_eq!(m.selected_node().map(|n| n.id), Some(1));
        m.move_selection(1);
        assert_eq!(m.selected_node().map(|n| n.id), Some(3));
        m.move_selection(1);
        assert_eq!(m.selected_node().map(|n| n.id), Some(5));
        m.move_selection(1);
        assert_eq!(m.selected_node().map(|n| n.id), Some(1));
        m.move_selection(-1);
        assert_eq!(m.selected_node().map(|n| n.id), Some(5));
        m.hover(1);
        assert_eq!(m.selected, None);
    }

    #[test]
    fn submenus_push_and_pop_like_pages() {
        let mut m = sample();
        assert!(!m.enter(1));
        assert!(m.enter(3));
        assert_eq!(m.submenu_title(), Some("Durum"));
        assert_eq!(m.selected_node().map(|n| n.id), Some(31));
        assert!(m.back());
        assert_eq!(m.selected_node().map(|n| n.id), Some(3));
        assert!(!m.back());
    }

    #[test]
    fn replace_root_keeps_place_and_drops_vanished_submenus() {
        let mut m = sample();
        m.enter(3);
        m.move_selection(1);
        let mut fresh = sample().root;
        fresh.children[2].children.push(item(33, "Görünmez"));
        m.replace_root(fresh);
        assert_eq!(m.stack, vec![3]);
        assert_eq!(m.rows().len(), 3);
        assert_eq!(m.selected_node().map(|n| n.id), Some(32));

        let gone = MenuNode {
            children: vec![item(1, "Pencereyi göster")],
            ..MenuNode::default()
        };
        m.replace_root(gone);
        assert!(m.stack.is_empty());
        assert_eq!(m.selected, None);
        assert!(m.content_height() >= HEADER_H + ROW_H);
        let w = m.content_width();
        assert!((MIN_WIDTH..=MAX_WIDTH).contains(&w));
    }

    #[test]
    fn long_menus_scroll_with_selection() {
        let root = MenuNode {
            children: (0..30).map(|i| item(i + 1, "Öğe")).collect(),
            ..MenuNode::default()
        };
        let mut m = TrayMenuState::new("s".into(), "b".into(), "/m".into(), "T".into(), None, root);
        for _ in 0..20 {
            m.move_selection(1);
        }
        assert_eq!(m.selected, Some(19));
        assert_eq!(m.scroll, 19 + 1 - MAX_ROWS);
        assert_eq!(m.visible_window().len(), MAX_ROWS);
        m.scroll_by(100);
        assert_eq!(m.scroll, 30 - MAX_ROWS);
    }
}
