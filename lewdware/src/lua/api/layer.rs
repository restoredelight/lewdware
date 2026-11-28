//! Layers: paint a mode attaches to a window, drawn between its content and its decorations (see
//! `design/layers.md`). These are the specs as they arrive from Lua; the engine half, which lays
//! them out and draws them, is `window::layers`.
//!
//! Every length here is in *layer space*: the popup media's own pixels on an image or video
//! window, and the content area's logical pixels on a text or dialog window. The engine maps
//! layer space onto however large the window is actually displayed.

use serde::{Deserialize, Serialize};

use super::{Anchor, Color, FontSize, TextStyle, default_outline_width};

/// A length or position in layer space: a plain number, or a percentage of the layer space along
/// the same axis.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(untagged)]
pub enum LayerCoord {
    Value(f32),
    Percent { percent: f32 },
}

impl LayerCoord {
    /// This coordinate in layer-space units, on an axis `total` units long.
    pub fn resolve(self, total: f32) -> f32 {
        match self {
            Self::Value(value) => value,
            Self::Percent { percent } => percent / 100.0 * total,
        }
    }
}

/// Where a layer sits, and how it stacks: the fields every layer type shares.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LayerGeometry {
    #[serde(default)]
    pub x: Option<LayerCoord>,
    #[serde(default)]
    pub y: Option<LayerCoord>,
    #[serde(default)]
    pub anchor: Anchor,
    #[serde(default)]
    pub width: Option<LayerCoord>,
    #[serde(default)]
    pub height: Option<LayerCoord>,
    #[serde(default = "default_opacity")]
    pub opacity: f32,
    #[serde(default)]
    pub z_index: i32,
}

impl Default for LayerGeometry {
    fn default() -> Self {
        Self {
            x: None,
            y: None,
            anchor: Anchor::default(),
            width: None,
            height: None,
            opacity: default_opacity(),
            z_index: 0,
        }
    }
}

fn default_opacity() -> f32 {
    1.0
}

/// A block of styled text, optionally on a box (a caption bar, a speech bubble).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TextLayer {
    pub text: String,
    #[serde(flatten)]
    pub style: TextStyle,
    #[serde(default)]
    pub background_color: Option<Color>,
    /// Space between the text and the edge of its box. `None` is "a quarter of the font size
    /// when there is a background to pad, and nothing otherwise".
    #[serde(default)]
    pub padding: Option<f32>,
    #[serde(default)]
    pub corner_radius: f32,
}

/// The default text-layer font size, as a percentage of the layer space's height: big enough to
/// read as a caption on a popup-sized image, which is what most text layers are.
pub const DEFAULT_LAYER_FONT_SIZE: FontSize = FontSize::Percent { percent: 6.0 };

/// A filled (and optionally outlined) box. Covers the window unless sized.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RectLayer {
    #[serde(default)]
    pub color: Option<Color>,
    #[serde(default)]
    pub outline_color: Option<Color>,
    #[serde(default = "default_outline_width")]
    pub outline_width: f32,
    #[serde(default)]
    pub corner_radius: f32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum LayerKind {
    Text(TextLayer),
    Rect(RectLayer),
}

/// One layer, as a mode wrote it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LayerSpec {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub geometry: LayerGeometry,
    #[serde(flatten)]
    pub kind: LayerKind,
}

#[cfg(test)]
mod tests {
    use mlua::{Lua, LuaSerdeExt};

    use super::*;

    fn parse(source: &str) -> mlua::Result<LayerSpec> {
        let lua = Lua::new();
        let value: mlua::Value = lua.load(source).eval()?;
        lua.from_value(value)
    }

    #[test]
    fn text_layer_with_every_field() {
        let spec = parse(
            r##"{ type = "text", id = "caption", text = "Obey.", x = { percent = 50 }, y = 20,
                 anchor = "bottom-center", width = 300, opacity = 0.5, z_index = 2,
                 font = "display", font_size = 40, color = "#ffffff", outline_color = "#000000",
                 background_color = "#00000080", padding = 8, corner_radius = 4 }"##,
        )
        .unwrap();

        assert_eq!(spec.id.as_deref(), Some("caption"));
        assert_eq!(spec.geometry.x, Some(LayerCoord::Percent { percent: 50.0 }));
        assert_eq!(spec.geometry.y, Some(LayerCoord::Value(20.0)));
        assert_eq!(spec.geometry.anchor, Anchor::BottomCenter);
        assert_eq!(spec.geometry.width, Some(LayerCoord::Value(300.0)));
        assert_eq!(spec.geometry.opacity, 0.5);
        assert_eq!(spec.geometry.z_index, 2);

        let LayerKind::Text(text) = spec.kind else {
            panic!("expected a text layer");
        };
        assert_eq!(text.text, "Obey.");
        assert_eq!(text.style.font, super::super::TextFont::Display);
        assert!(text.style.outline_color.is_some());
        assert!(text.background_color.is_some());
        assert_eq!(text.padding, Some(8.0));
        assert_eq!(text.corner_radius, 4.0);
    }

    #[test]
    fn rect_layer_defaults() {
        let spec = parse(r##"{ type = "rect", color = "#ff0000" }"##).unwrap();

        assert_eq!(spec.id, None);
        assert_eq!(spec.geometry, LayerGeometry::default());
        let LayerKind::Rect(rect) = spec.kind else {
            panic!("expected a rect layer");
        };
        assert!(rect.color.is_some());
        assert_eq!(rect.outline_width, 2.0);
    }

    #[test]
    fn unknown_type_is_an_error() {
        assert!(parse(r#"{ type = "sparkles" }"#).is_err());
        assert!(parse(r#"{ text = "no type" }"#).is_err());
    }

    #[test]
    fn coord_resolves_against_its_axis() {
        assert_eq!(LayerCoord::Value(12.0).resolve(400.0), 12.0);
        assert_eq!(LayerCoord::Percent { percent: 25.0 }.resolve(400.0), 100.0);
    }
}
