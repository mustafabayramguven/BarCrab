//! Built-in wallpaper engine: BarCrab draws the wallpaper itself on a background layer
//! surface per monitor, so `swww` / `hyprpaper` / `swaybg` are no longer needed.
//!
//! - `decode`: PNG (streamed row by row) and JPEG (DCT-downscaled) straight into a
//!   monitor-sized BGRA frame, with fill / fit / center / tile placement
//! - `transition`: in-place grow (a circle opening under the crab eyes), fade and wipe
//!   steps that only touch the pixels that change; idle cost after a transition is zero

pub mod decode;
pub mod transition;

/// How an image is placed on a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Placement {
    /// Cover the whole screen, cropping the overflow (default).
    #[default]
    Fill,
    /// Show the whole image, letterboxed with the fill colour.
    Fit,
    /// Original size, centered (cropped if larger than the screen).
    Center,
    /// Original size, repeated from the top-left corner.
    Tile,
}

impl Placement {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fit" | "contain" | "sigdir" | "sığdır" => Self::Fit,
            "center" | "centre" | "ortala" => Self::Center,
            "tile" | "repeat" | "dose" | "döşe" => Self::Tile,
            _ => Self::Fill,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fill => "fill",
            Self::Fit => "fit",
            Self::Center => "center",
            Self::Tile => "tile",
        }
    }

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Fill => "Doldur",
            Self::Fit => "Sığdır",
            Self::Center => "Ortala",
            Self::Tile => "Döşe",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Fill => Self::Fit,
            Self::Fit => Self::Center,
            Self::Center => Self::Tile,
            Self::Tile => Self::Fill,
        }
    }
}

/// Animation used when the wallpaper changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransitionKind {
    /// A circle opening from under the notch (default).
    #[default]
    Grow,
    Fade,
    Wipe,
    None,
}

impl TransitionKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fade" | "solma" => Self::Fade,
            "wipe" | "silme" => Self::Wipe,
            "none" | "off" | "yok" => Self::None,
            _ => Self::Grow,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grow => "grow",
            Self::Fade => "fade",
            Self::Wipe => "wipe",
            Self::None => "none",
        }
    }

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Grow => "Daire",
            Self::Fade => "Solma",
            Self::Wipe => "Silme",
            Self::None => "Yok",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Grow => Self::Fade,
            Self::Fade => Self::Wipe,
            Self::Wipe => Self::None,
            Self::None => Self::Grow,
        }
    }
}

/// Parse `#rrggbb` into RGB, falling back to obsidian black.
pub fn parse_fill(hex: &str) -> [u8; 3] {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        ) {
            return [r, g, b];
        }
    }
    [11, 11, 13]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse_and_cycle() {
        assert_eq!(Placement::parse("FIT"), Placement::Fit);
        assert_eq!(Placement::parse("döşe"), Placement::Tile);
        assert_eq!(Placement::parse("??"), Placement::Fill);
        assert_eq!(Placement::Tile.next(), Placement::Fill);
        assert_eq!(TransitionKind::parse("solma"), TransitionKind::Fade);
        assert_eq!(TransitionKind::parse("none"), TransitionKind::None);
        assert_eq!(TransitionKind::None.next(), TransitionKind::Grow);
        assert_eq!(parse_fill("#ff8000"), [255, 128, 0]);
        assert_eq!(parse_fill("nope"), [11, 11, 13]);
    }
}
