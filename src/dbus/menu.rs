//! Minimal `com.canonical.dbusmenu` client, written from scratch.
//!
//! Most tray apps (Electron, Qt, libappindicator: Discord, Telegram, Steam, Clash Verge…)
//! do not implement `StatusNotifierItem.ContextMenu`; they export their right-click menu
//! over DBusMenu instead. We fetch the whole layout once (`GetLayout`), tell the app the
//! menu is about to show (`AboutToShow`, `opened`/`closed` events, which lazy menus need),
//! and send `clicked` events back. BarCrab draws the menu itself inside the notch.

use std::collections::HashMap;

use zbus::names::BusName;
use zbus::{Connection, OwnedVariant, Variant};

pub const MENU_IFACE: &str = "com.canonical.dbusmenu";

/// Guard rails against hostile or broken menus (deep recursion / huge layouts).
const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 400;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToggleKind {
    #[default]
    None,
    Check,
    Radio,
}

/// One DBusMenu item, already normalized for drawing.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuNode {
    pub id: i32,
    /// Label with GTK-style mnemonics removed (`_File` → `File`, `__` → `_`).
    pub label: String,
    pub separator: bool,
    pub enabled: bool,
    pub visible: bool,
    pub toggle: ToggleKind,
    pub toggled: bool,
    /// `children-display = "submenu"` or the item already has children.
    pub submenu: bool,
    /// Human readable shortcut (`Ctrl+Q`), empty when none.
    pub shortcut: String,
    pub children: Vec<MenuNode>,
}

impl Default for MenuNode {
    fn default() -> Self {
        Self {
            id: 0,
            label: String::new(),
            separator: false,
            enabled: true,
            visible: true,
            toggle: ToggleKind::None,
            toggled: false,
            submenu: false,
            shortcut: String::new(),
            children: Vec::new(),
        }
    }
}

impl MenuNode {
    /// Depth-first lookup of an item by id.
    pub fn find(&self, id: i32) -> Option<&MenuNode> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(id))
    }

    /// Children that should be drawn (hidden items dropped, separators collapsed so the
    /// list never starts/ends with one or shows two in a row).
    pub fn visible_children(&self) -> Vec<&MenuNode> {
        let mut out: Vec<&MenuNode> = Vec::new();
        for c in self.children.iter().filter(|c| c.visible) {
            if c.separator && out.last().is_none_or(|l| l.separator) {
                continue;
            }
            out.push(c);
        }
        while out.last().is_some_and(|l| l.separator) {
            out.pop();
        }
        out
    }

    pub fn is_activatable(&self) -> bool {
        self.visible && self.enabled && !self.separator
    }
}

/// Remove GTK/Qt mnemonic markers: a single `_` (or `&`) is dropped, a doubled one is literal.
pub fn strip_mnemonic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' || c == '&' {
            if chars.peek() == Some(&c) {
                out.push(c);
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// `[["Control", "q"]]` → `Ctrl+Q`; several chords are joined with `, `.
pub fn format_shortcut(chords: &[Vec<String>]) -> String {
    chords
        .iter()
        .filter(|c| !c.is_empty())
        .map(|chord| {
            chord
                .iter()
                .map(|k| match k.as_str() {
                    "Control" => "Ctrl".to_string(),
                    "Super" => "Super".to_string(),
                    "Alt" | "Shift" => k.clone(),
                    other if other.chars().count() == 1 => other.to_uppercase(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn unwrap_variant<'a>(v: &'a Variant<'a>) -> &'a Variant<'a> {
    match v {
        Variant::Variant(inner) => unwrap_variant(inner),
        other => other,
    }
}

/// Apply one `a{sv}` property to a node.
fn apply_prop(node: &mut MenuNode, key: &str, value: &Variant<'_>) {
    match (key, unwrap_variant(value)) {
        ("type", Variant::Str(s)) => node.separator = s.as_str() == "separator",
        ("label", Variant::Str(s)) => node.label = strip_mnemonic(s.as_str()),
        ("enabled", Variant::Bool(b)) => node.enabled = *b,
        ("visible", Variant::Bool(b)) => node.visible = *b,
        ("toggle-type", Variant::Str(s)) => {
            node.toggle = match s.as_str() {
                "checkmark" => ToggleKind::Check,
                "radio" => ToggleKind::Radio,
                _ => ToggleKind::None,
            }
        }
        ("toggle-state", Variant::I32(v)) => node.toggled = *v == 1,
        ("children-display", Variant::Str(s)) => node.submenu |= s.as_str() == "submenu",
        ("shortcut", Variant::Array(chords)) => {
            let parsed: Vec<Vec<String>> = chords
                .inner()
                .iter()
                .filter_map(|chord| match unwrap_variant(chord) {
                    Variant::Array(keys) => Some(
                        keys.inner()
                            .iter()
                            .filter_map(|k| match unwrap_variant(k) {
                                Variant::Str(s) => Some(s.as_str().to_string()),
                                _ => None,
                            })
                            .collect(),
                    ),
                    _ => None,
                })
                .collect();
            node.shortcut = format_shortcut(&parsed);
        }
        _ => {}
    }
}

/// Parse one `(ia{sv}av)` child structure.
fn parse_child(v: &Variant<'_>, depth: usize, budget: &mut usize) -> Option<MenuNode> {
    if depth > MAX_DEPTH || *budget == 0 {
        return None;
    }
    let Variant::Structure(st) = unwrap_variant(v) else {
        return None;
    };
    let fields = st.fields();
    let id = match fields.first().map(unwrap_variant) {
        Some(Variant::I32(id)) => *id,
        _ => return None,
    };
    *budget -= 1;
    let mut node = MenuNode {
        id,
        ..MenuNode::default()
    };
    if let Some(Variant::Dict(props)) = fields.get(1).map(unwrap_variant) {
        for (k, val) in props.iter() {
            if let Variant::Str(key) = unwrap_variant(k) {
                apply_prop(&mut node, key.as_str(), val);
            }
        }
    }
    if let Some(Variant::Array(children)) = fields.get(2).map(unwrap_variant) {
        node.children = children
            .inner()
            .iter()
            .filter_map(|c| parse_child(c, depth + 1, budget))
            .collect();
    }
    node.submenu |= !node.children.is_empty();
    Some(node)
}

/// Build the root node from a `GetLayout` reply.
pub fn parse_layout(
    id: i32,
    props: &HashMap<String, OwnedVariant>,
    children: &[OwnedVariant],
) -> MenuNode {
    let mut budget = MAX_NODES;
    let mut root = MenuNode {
        id,
        ..MenuNode::default()
    };
    for (k, v) in props {
        apply_prop(&mut root, k, v);
    }
    root.children = children
        .iter()
        .filter_map(|c| parse_child(c, 1, &mut budget))
        .collect();
    root.submenu = true;
    root
}

/// `GetLayout(parentId = 0, recursionDepth = -1, propertyNames = [])`.
pub async fn fetch_layout(conn: &Connection, bus_name: &str, menu_path: &str) -> Option<MenuNode> {
    let dest = BusName::try_from(bus_name).ok()?;
    let reply = conn
        .call_method(
            Some(dest),
            menu_path,
            Some(MENU_IFACE),
            "GetLayout",
            &(0i32, -1i32, Vec::<&str>::new()),
        )
        .await
        .ok()?;
    type Layout = (u32, (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>));
    let (_revision, (id, props, children)) = reply.body().deserialize::<Layout>().ok()?;
    Some(parse_layout(id, &props, &children))
}

/// `AboutToShow(id)`: lets lazy menus (Electron, Qt) fill a submenu before it is drawn.
pub async fn about_to_show(conn: &Connection, bus_name: &str, menu_path: &str, id: i32) {
    let Ok(dest) = BusName::try_from(bus_name) else {
        return;
    };
    let _ = conn
        .call_method(
            Some(dest),
            menu_path,
            Some(MENU_IFACE),
            "AboutToShow",
            &(id,),
        )
        .await;
}

/// `Event(id, eventId, data, timestamp)` with `eventId` = `clicked` | `opened` | `closed`.
pub async fn send_event(conn: &Connection, bus_name: &str, menu_path: &str, id: i32, event: &str) {
    let Ok(dest) = BusName::try_from(bus_name) else {
        return;
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let _ = conn
        .call_method(
            Some(dest),
            menu_path,
            Some(MENU_IFACE),
            "Event",
            &(id, event, Variant::from(0i32), ts),
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mnemonics_and_shortcuts_are_cleaned() {
        assert_eq!(strip_mnemonic("_Quit"), "Quit");
        assert_eq!(strip_mnemonic("Save __as"), "Save _as");
        assert_eq!(strip_mnemonic("&Open && Run"), "Open & Run");
        assert_eq!(
            format_shortcut(&[vec!["Control".into(), "q".into()]]),
            "Ctrl+Q"
        );
        assert_eq!(
            format_shortcut(&[
                vec!["Control".into(), "Shift".into(), "n".into()],
                vec!["F5".into()]
            ]),
            "Ctrl+Shift+N, F5"
        );
    }

    fn item(id: i32, label: &str) -> MenuNode {
        MenuNode {
            id,
            label: label.into(),
            ..MenuNode::default()
        }
    }

    fn sep(id: i32) -> MenuNode {
        MenuNode {
            id,
            separator: true,
            ..MenuNode::default()
        }
    }

    #[test]
    fn visible_children_collapse_separators_and_hidden_items() {
        let mut hidden = item(3, "Gizli");
        hidden.visible = false;
        let root = MenuNode {
            children: vec![
                sep(1),
                item(2, "Göster"),
                hidden,
                sep(4),
                sep(5),
                item(6, "Çık"),
                sep(7),
            ],
            ..MenuNode::default()
        };
        let ids: Vec<i32> = root.visible_children().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![2, 4, 6]);
        assert_eq!(root.find(6).map(|n| n.label.as_str()), Some("Çık"));
        assert!(root.find(99).is_none());
    }

    #[test]
    fn parses_nested_dbus_layout() {
        let mut leaf_props: HashMap<String, Variant<'static>> = HashMap::new();
        leaf_props.insert("label".into(), Variant::from("_Çevrimiçi"));
        leaf_props.insert("toggle-type".into(), Variant::from("radio"));
        leaf_props.insert("toggle-state".into(), Variant::from(1i32));
        let leaf = Variant::from((7i32, leaf_props, Vec::<Variant<'static>>::new()));

        let mut sub_props: HashMap<String, Variant<'static>> = HashMap::new();
        sub_props.insert("label".into(), Variant::from("Durum"));
        sub_props.insert("children-display".into(), Variant::from("submenu"));
        let sub = Variant::from((5i32, sub_props, vec![leaf]));

        let mut dis_props: HashMap<String, Variant<'static>> = HashMap::new();
        dis_props.insert("label".into(), Variant::from("Güncelle"));
        dis_props.insert("enabled".into(), Variant::from(false));
        let dis = Variant::from((9i32, dis_props, Vec::<Variant<'static>>::new()));

        let children: Vec<OwnedVariant> = [sub, dis]
            .into_iter()
            .map(|v| OwnedVariant::try_from(v).expect("owned"))
            .collect();
        let root = parse_layout(0, &HashMap::new(), &children);
        assert_eq!(root.children.len(), 2);
        let status = &root.children[0];
        assert_eq!(status.label, "Durum");
        assert!(status.submenu);
        let online = root.find(7).expect("nested radio");
        assert_eq!(online.label, "Çevrimiçi");
        assert_eq!(online.toggle, ToggleKind::Radio);
        assert!(online.toggled);
        assert!(!root.find(9).expect("disabled").is_activatable());
    }
}
