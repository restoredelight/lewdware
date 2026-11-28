use std::sync::Arc;
use std::time::{Duration, Instant};

use mlua::{Lua, LuaSerdeExt};
use winit::dpi::PhysicalSize;

use super::*;
use crate::lua::Anchor;

fn spec(source: &str) -> LayerSpec {
    let lua = Lua::new();
    let value: mlua::Value = lua.load(source).eval().unwrap();
    lua.from_value(value).unwrap()
}

/// A media window whose 400x300 image is shown at 200x150: layer space is half-scale.
fn half_scale() -> Mapping {
    Mapping::new(Some((400.0, 300.0)), PhysicalSize::new(200, 150), 1.0)
}

fn content_rect(width: u32, height: u32) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width,
        height,
    }
}

/// Rasterise one layer and report where it went.
fn placed(source: &str, mapping: Mapping) -> Placement {
    let mut stack = LayerStack::default();
    stack.add(1, spec(source));
    stack.prepare(mapping);
    stack.placement(1).expect("the layer has something to draw")
}

// ── Mapping ─────────────────────────────────────────────────────────────────────────────────

#[test]
fn media_space_scales_positions_and_sizes() {
    let placement = placed(
        r##"{ type = "rect", color = "#ff0000", x = 100, y = 60, width = 80, height = 40 }"##,
        half_scale(),
    );
    assert_eq!(
        placement,
        Placement {
            x: 50,
            y: 30,
            width: 40,
            height: 20
        }
    );
}

#[test]
fn percentages_are_of_layer_space() {
    let placement = placed(
        r##"{ type = "rect", color = "#ff0000", x = { percent = 50 }, y = { percent = 100 },
             width = { percent = 25 }, height = { percent = 10 }, anchor = "bottom-center" }"##,
        half_scale(),
    );
    // 25% of 400 = 100 units = 50px wide, centred on x = 100px; 10% of 300 = 30 units = 15px tall,
    // its bottom on the bottom edge.
    assert_eq!(
        placement,
        Placement {
            x: 75,
            y: 135,
            width: 50,
            height: 15
        }
    );
}

#[test]
fn unsized_rect_covers_the_content() {
    let placement = placed(r##"{ type = "rect", color = "#ff0000" }"##, half_scale());
    assert_eq!(
        placement,
        Placement {
            x: 0,
            y: 0,
            width: 200,
            height: 150
        }
    );
}

#[test]
fn windows_without_media_use_logical_content_pixels() {
    // A 2x display: 400x300 physical is 200x100... 200x150 logical, so 10 units is 20 pixels.
    let mapping = Mapping::new(None, PhysicalSize::new(400, 300), 2.0);
    let placement = placed(
        r##"{ type = "rect", color = "#ff0000", x = 10, y = 10, width = 10, height = 10 }"##,
        mapping,
    );
    assert_eq!(
        placement,
        Placement {
            x: 20,
            y: 20,
            width: 20,
            height: 20
        }
    );
}

#[test]
fn degenerate_space_falls_back_to_the_content() {
    let mapping = Mapping::new(Some((0.0, 0.0)), PhysicalSize::new(100, 50), 1.0);
    assert_eq!(mapping.sx(), 1.0);
    assert_eq!(mapping.sy(), 1.0);
}

#[test]
fn unaxed_lengths_use_the_smaller_scale() {
    // Stretched to twice as wide as tall, relative to the media.
    let mapping = Mapping::new(Some((100.0, 100.0)), PhysicalSize::new(200, 100), 1.0);
    assert_eq!(mapping.s(), 1.0);
}

#[test]
fn every_anchor_places_the_box_around_the_point() {
    let mapping = Mapping::new(Some((100.0, 100.0)), PhysicalSize::new(100, 100), 1.0);
    let cases = [
        ("top-left", 50, 50),
        ("top-center", 40, 50),
        ("top-right", 30, 50),
        ("center-left", 50, 45),
        ("center", 40, 45),
        ("center-right", 30, 45),
        ("bottom-left", 50, 40),
        ("bottom-center", 40, 40),
        ("bottom-right", 30, 40),
    ];
    for (anchor, x, y) in cases {
        let placement = placed(
            &format!(
                r##"{{ type = "rect", color = "#ff0000", x = 50, y = 50, width = 20, height = 10,
                       anchor = "{anchor}" }}"##
            ),
            mapping,
        );
        assert_eq!((placement.x, placement.y), (x, y), "anchor {anchor}");
    }
}

// ── Text ────────────────────────────────────────────────────────────────────────────────────

fn default_font() -> ab_glyph::FontArc {
    crate::text_font::chrome_font(crate::lua::TextFont::Default).unwrap()
}

#[test]
fn text_wraps_at_whitespace() {
    let font = default_font();
    let one_line = text::TextLayout::new("one two three four", &font, 20.0, None);
    assert_eq!(one_line.line_count(), 1);

    let wrapped = text::TextLayout::new(
        "one two three four",
        &font,
        20.0,
        Some(one_line.width() / 2.0),
    );
    assert!(wrapped.line_count() >= 2);
    assert!(wrapped.width() <= one_line.width() / 2.0);
}

#[test]
fn a_word_wider_than_the_line_breaks_between_characters() {
    let font = default_font();
    let natural = text::TextLayout::new("Supercalifragilistic", &font, 20.0, None);
    let broken = text::TextLayout::new(
        "Supercalifragilistic",
        &font,
        20.0,
        Some(natural.width() / 3.0),
    );
    assert!(broken.line_count() >= 3);
    assert!(broken.width() <= natural.width() / 3.0);
}

#[test]
fn explicit_newlines_are_kept() {
    let font = default_font();
    let layout = text::TextLayout::new("a\nb\n\nc", &font, 20.0, None);
    assert_eq!(layout.line_count(), 4);
}

#[test]
fn text_with_a_width_wraps_inside_that_box() {
    let wide = placed(
        r#"{ type = "text", text = "one two three four five six", font_size = 20 }"#,
        Mapping::new(Some((1000.0, 1000.0)), PhysicalSize::new(1000, 1000), 1.0),
    );
    let boxed = placed(
        r#"{ type = "text", text = "one two three four five six", font_size = 20, width = 100 }"#,
        Mapping::new(Some((1000.0, 1000.0)), PhysicalSize::new(1000, 1000), 1.0),
    );
    assert!(
        boxed.height > wide.height,
        "the boxed text wrapped onto more lines"
    );
    // The box plus its overhang margin, not the text's natural width.
    assert!(boxed.width < wide.width);
    assert!(boxed.width >= 100);
}

#[test]
fn text_is_anchored_by_its_box_not_its_margin() {
    let mapping = Mapping::new(Some((1000.0, 1000.0)), PhysicalSize::new(1000, 1000), 1.0);
    let placement = placed(
        r#"{ type = "text", text = "Hi", font_size = 40, x = 500, y = 500, width = 200,
             anchor = "center" }"#,
        mapping,
    );
    let margin = (placement.width - 200) as i32 / 2;
    assert!(margin > 0);
    // Box centred on 500 horizontally, so its left edge (inside the margin) is at 400.
    assert_eq!(placement.x + margin, 400);
}

#[test]
fn font_size_percent_follows_the_layer_space() {
    let small = placed(
        r#"{ type = "text", text = "Hi", font_size = { percent = 10 } }"#,
        Mapping::new(Some((100.0, 100.0)), PhysicalSize::new(100, 100), 1.0),
    );
    let large = placed(
        r#"{ type = "text", text = "Hi", font_size = { percent = 10 } }"#,
        Mapping::new(Some((100.0, 100.0)), PhysicalSize::new(400, 400), 1.0),
    );
    // Same layer-space spec on a window four times the size.
    let ratio = large.height as f32 / small.height as f32;
    assert!((3.5..=4.5).contains(&ratio), "ratio {ratio}");
}

#[test]
fn text_paints_its_colour() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "text", text = "MMMM", font_size = 40, color = "#ff0000" }"##),
    );
    stack.prepare(Mapping::new(
        Some((300.0, 100.0)),
        PhysicalSize::new(300, 100),
        1.0,
    ));
    let raster = stack.layers[0].raster.as_ref().unwrap();
    let solid_red = raster
        .painted
        .pixmap
        .pixels()
        .iter()
        .any(|p| p.alpha() == 255 && p.red() == 255 && p.green() == 0);
    assert!(
        solid_red,
        "some glyph interior is fully covered in the text colour"
    );
}

#[test]
fn empty_text_draws_nothing_but_still_has_a_box() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(r#"{ type = "text", text = "" }"#));
    stack.prepare(half_scale());
    let raster = stack.layers[0].raster.as_ref().unwrap();
    assert!(
        raster
            .painted
            .pixmap
            .pixels()
            .iter()
            .all(|p| p.alpha() == 0)
    );
}

// ── Stacking and changes ────────────────────────────────────────────────────────────────────

const RED: &str = r##"{ type = "rect", color = "#ff0000" }"##;

#[test]
fn newest_is_on_top_within_a_z_index() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(RED));
    stack.add(2, spec(RED));
    stack.add(
        3,
        spec(r##"{ type = "rect", color = "#ff0000", z_index = -1 }"##),
    );
    assert_eq!(stack.order(), vec![3, 1, 2]);
}

#[test]
fn set_z_index_brings_a_layer_to_the_front_of_its_group() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(RED));
    stack.add(2, spec(RED));
    assert!(stack.set_z_index(1, 0));
    assert_eq!(stack.order(), vec![2, 1]);
    assert!(stack.set_z_index(2, -5));
    assert_eq!(stack.order(), vec![2, 1]);
    assert!(stack.set_z_index(2, 5));
    assert_eq!(stack.order(), vec![1, 2]);
}

#[test]
fn operations_on_unknown_layers_report_false() {
    let mut stack = LayerStack::default();
    assert!(!stack.remove(7));
    assert!(!stack.set_opacity(7, 0.5));
    assert!(!stack.set_z_index(7, 1));
    assert!(!stack.update(7, |_| {}));
    assert!(!stack.take_changed());
}

#[test]
fn opacity_changes_do_not_repaint() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(RED));
    assert!(stack.prepare(half_scale()));
    assert!(stack.take_changed());

    assert!(stack.set_opacity(1, 0.5));
    assert!(stack.take_changed(), "a frame is still due");
    assert!(
        !stack.prepare(half_scale()),
        "but nothing is rasterised again"
    );

    assert!(stack.update(1, |spec| spec.geometry.width =
        Some(crate::lua::LayerCoord::Value(10.0))));
    assert!(stack.prepare(half_scale()));
}

#[test]
fn a_resized_window_rasterises_again() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(RED));
    stack.prepare(half_scale());
    assert!(!stack.prepare(half_scale()));
    let larger = Mapping::new(Some((400.0, 300.0)), PhysicalSize::new(400, 300), 1.0);
    assert!(stack.prepare(larger));
    assert_eq!(stack.placement(1).unwrap().width, 400);
}

#[test]
fn unchanged_updates_are_not_changes() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(RED));
    stack.take_changed();
    assert!(stack.update(1, |_| {}));
    assert!(!stack.take_changed());
}

// ── Image layers ────────────────────────────────────────────────────────────────────────────

/// An image layer spec for a `width` by `height` pack image with media id 9, plus `extra` fields.
fn image_spec(width: u32, height: u32, extra: &str) -> LayerSpec {
    spec(&format!(
        r#"{{ type = "image", image = {{ id = 9, name = "pic", type = "image",
              width = {width}, height = {height}, transparent = false }} {extra} }}"#
    ))
}

fn solid_image(width: u32, height: u32, rgba: [u8; 4]) -> ImageData {
    ImageData::from_pixel(width, height, image::Rgba(rgba))
}

/// A stack with one image layer whose picture (solid red, `w` by `h`) has loaded.
fn loaded_image(w: u32, h: u32, extra: &str) -> LayerStack {
    let mut stack = LayerStack::default();
    stack.add(1, image_spec(w, h, extra));
    assert!(stack.set_image(1, 9, &solid_image(w, h, [255, 0, 0, 255])));
    stack
}

#[test]
fn an_image_draws_nothing_until_it_loads() {
    let mut stack = LayerStack::default();
    stack.add(1, image_spec(40, 20, ""));
    assert!(stack.is_loading());
    stack.prepare(half_scale());
    assert_eq!(stack.placement(1), None);

    assert!(stack.set_image(1, 9, &solid_image(40, 20, [255, 0, 0, 255])));
    assert!(!stack.is_loading());
    assert!(stack.prepare(half_scale()));
    assert!(stack.placement(1).is_some());
}

#[test]
fn each_image_is_requested_once_at_a_size_covering_the_window() {
    let mut stack = LayerStack::default();
    stack.add(1, image_spec(4000, 1000, ""));
    stack.add(2, spec(RED));

    let requests = stack.take_media_requests(PhysicalSize::new(200, 150));
    // Covering 200x150 with a 4:1 picture takes 150 tall, so 600 wide.
    assert_eq!(
        requests,
        vec![MediaRequest {
            layer: 1,
            media_id: 9,
            width: 600,
            height: 150
        }]
    );
    assert!(
        stack
            .take_media_requests(PhysicalSize::new(200, 150))
            .is_empty()
    );

    // Never larger than the picture itself.
    assert_eq!(
        decode_size((100, 50), PhysicalSize::new(800, 800)),
        (100, 50)
    );
}

#[test]
fn a_stale_image_is_ignored_and_a_swap_keeps_the_old_one_meanwhile() {
    let mut stack = loaded_image(40, 20, "");
    stack.prepare(half_scale());
    assert!(stack.update(1, |spec| {
        let LayerKind::Image(image) = &mut spec.kind else {
            unreachable!()
        };
        image.image.id = 10;
    }));
    assert!(stack.is_loading());
    stack.prepare(half_scale());
    assert!(stack.placement(1).is_some(), "the old picture stays up");

    assert!(
        !stack.set_image(1, 9, &solid_image(40, 20, [0; 4])),
        "not what it wants now"
    );
    assert!(!stack.media_failed(1, 9), "nor is a failure of the old one");
    assert!(stack.media_failed(1, 10));
    assert_eq!(
        stack.order(),
        Vec::<u64>::new(),
        "a failed image removes its layer"
    );
}

#[test]
fn an_unsized_image_covers_layer_space_and_contains_its_picture() {
    // A 2:1 picture in the 4:3 half-scale space (200x150 px): contained, it is 200x100, centred.
    let mut stack = loaded_image(40, 20, "");
    stack.prepare(half_scale());
    assert_eq!(
        stack.placement(1).unwrap(),
        Placement {
            x: 0,
            y: 25,
            width: 200,
            height: 100
        }
    );
}

#[test]
fn one_dimension_follows_the_aspect_ratio() {
    let mut stack = loaded_image(40, 20, ", width = 100, x = 10, y = 10");
    stack.prepare(half_scale());
    // 100x50 units at half scale.
    assert_eq!(
        stack.placement(1).unwrap(),
        Placement {
            x: 5,
            y: 5,
            width: 50,
            height: 25
        }
    );
}

#[test]
fn cover_crops_to_the_box_and_stretch_fills_it() {
    for (fit, expected) in [
        ("cover", (40, 40)),
        ("stretch", (40, 40)),
        ("contain", (40, 20)),
    ] {
        let mut stack = loaded_image(
            40,
            20,
            &format!(r#", width = 80, height = 80, fit = "{fit}""#),
        );
        stack.prepare(half_scale());
        let placement = stack.placement(1).unwrap();
        assert_eq!((placement.width, placement.height), expected, "{fit}");
    }
}

#[test]
fn an_image_composites_its_pixels() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        image_spec(
            2,
            2,
            r#", x = 3, y = 4, width = 4, height = 4, fit = "stretch""#,
        ),
    );
    assert!(stack.set_image(1, 9, &solid_image(2, 2, [0, 0, 255, 255])));
    let pixels = composite(&mut stack, content_rect(10, 10), (10.0, 10.0));
    assert_eq!(pixels[5 * 10 + 4], 0x0000_00FF);
    assert_eq!(pixels[3 * 10 + 3], 0x0080_8080, "above the image");
}

#[test]
fn straight_alpha_is_premultiplied_on_load() {
    let pixmap = premultiplied_pixmap(&solid_image(1, 1, [255, 255, 255, 128])).unwrap();
    let pixel = pixmap.pixel(0, 0).unwrap();
    assert_eq!((pixel.red(), pixel.alpha()), (128, 128));
}

// ── Moves and fades ─────────────────────────────────────────────────────────────────────────

fn move_opts(source: &str) -> crate::lua::LayerMoveOpts {
    let lua = Lua::new();
    let value: mlua::Value = lua.load(source).eval().unwrap();
    lua.from_value(value).unwrap()
}

fn fade_opts(opacity: f32, duration: u64) -> crate::lua::FadeOpts {
    crate::lua::FadeOpts {
        opacity,
        duration,
        easing: crate::lua::Easing::Linear,
    }
}

fn x_of(stack: &LayerStack, id: u64) -> f32 {
    stack.spec(id).unwrap().geometry.x.unwrap().resolve(0.0)
}

/// A 40x20 rect at (100, 60) in the half-scale space, already rasterised.
fn box_stack() -> LayerStack {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#ff0000", x = 100, y = 60, width = 40, height = 20 }"##),
    );
    stack.prepare(half_scale());
    stack.take_changed();
    stack
}

#[test]
fn a_move_steps_the_position_without_repainting() {
    let mut stack = box_stack();
    let start = Instant::now();
    assert!(stack.start_move(1, 7, move_opts("{ x = 300, duration = 1000 }")));
    assert!(stack.is_animating());

    assert!(stack.tick(start, half_scale()).is_empty());
    assert_eq!(x_of(&stack, 1), 100.0, "starts where it is");
    assert!(
        stack
            .tick(start + Duration::from_millis(500), half_scale())
            .is_empty()
    );
    assert_eq!(x_of(&stack, 1), 200.0, "linear by default");
    assert!(stack.take_changed());
    assert!(!stack.prepare(half_scale()), "a move only places");
    assert_eq!(stack.placement(1).unwrap().x, 100);

    let events = stack.tick(start + Duration::from_millis(1000), half_scale());
    assert_eq!(
        events,
        vec![LayerEvent::MoveFinished {
            layer: 1,
            move_id: 7
        }]
    );
    assert_eq!(x_of(&stack, 1), 300.0);
    assert!(!stack.is_animating());
}

#[test]
fn a_move_targets_its_own_anchor_and_can_be_relative() {
    let mut stack = box_stack();
    let now = Instant::now();
    // The box's centre to (200, 150): its top-left goes to (180, 140).
    stack.start_move(
        1,
        0,
        move_opts(r#"{ x = 200, y = 150, anchor = "center" }"#),
    );
    stack.tick(now, half_scale());
    assert_eq!(x_of(&stack, 1), 180.0);
    assert_eq!(
        stack.spec(1).unwrap().geometry.y.unwrap().resolve(0.0),
        140.0
    );

    stack.start_move(1, 1, move_opts("{ x = -30, relative = true }"));
    stack.tick(now, half_scale());
    assert_eq!(x_of(&stack, 1), 150.0);
}

#[test]
fn a_clamped_move_keeps_the_layer_inside_and_an_unclamped_one_need_not() {
    let mut stack = box_stack();
    let now = Instant::now();
    stack.start_move(1, 0, move_opts("{ x = 1000 }"));
    stack.tick(now, half_scale());
    assert_eq!(x_of(&stack, 1), 360.0, "400 wide, less the box's 40");

    stack.start_move(1, 1, move_opts("{ x = -100, clamp = false }"));
    stack.tick(now, half_scale());
    assert_eq!(x_of(&stack, 1), -100.0);
}

#[test]
fn a_new_move_supersedes_the_old_one() {
    let mut stack = box_stack();
    let now = Instant::now();
    stack.start_move(1, 0, move_opts("{ x = 300, duration = 1000 }"));
    stack.tick(now, half_scale());
    stack.start_move(1, 1, move_opts("{ x = 0, duration = 0 }"));
    let events = stack.tick(now + Duration::from_millis(2000), half_scale());
    assert_eq!(
        events,
        vec![LayerEvent::MoveFinished {
            layer: 1,
            move_id: 1
        }]
    );
}

#[test]
fn an_update_keeps_an_animated_position_unless_it_sets_one() {
    let mut stack = box_stack();
    stack.start_move(1, 0, move_opts("{ x = 300 }"));
    stack.tick(Instant::now(), half_scale());

    // Lua's copy of the spec still says x = 100.
    let stale =
        spec(r##"{ type = "rect", color = "#00ff00", x = 100, y = 60, width = 40, height = 20 }"##);
    assert!(stack.apply(
        1,
        LayerOp::Replace {
            spec: stale.clone(),
            position: false,
            opacity: false,
        }
    ));
    assert_eq!(x_of(&stack, 1), 300.0);

    stack.start_move(1, 1, move_opts("{ x = 50, duration = 1000 }"));
    assert!(stack.apply(
        1,
        LayerOp::Replace {
            spec: stale,
            position: true,
            opacity: false,
        }
    ));
    assert_eq!(x_of(&stack, 1), 100.0);
    assert!(!stack.is_animating(), "setting the position stops the move");
}

#[test]
fn a_fade_steps_opacity_and_set_opacity_stops_it() {
    let mut stack = box_stack();
    let start = Instant::now();
    stack.start_fade(1, 3, fade_opts(0.0, 100));
    stack.tick(start, half_scale());
    stack.tick(start + Duration::from_millis(25), half_scale());
    assert_eq!(stack.spec(1).unwrap().geometry.opacity, 0.75);
    assert!(!stack.prepare(half_scale()), "a fade never repaints");

    let events = stack.tick(start + Duration::from_millis(100), half_scale());
    assert_eq!(
        events,
        vec![LayerEvent::FadeFinished {
            layer: 1,
            fade_id: 3
        }]
    );
    assert_eq!(stack.spec(1).unwrap().geometry.opacity, 0.0);

    stack.start_fade(1, 4, fade_opts(1.0, 100));
    stack.set_opacity(1, 0.5);
    assert!(!stack.is_animating());
}

#[test]
fn a_text_move_uses_its_laid_out_box() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r#"{ type = "text", text = "Hi", font_size = 20, x = 0 }"#),
    );
    let mapping = Mapping::new(None, PhysicalSize::new(200, 100), 1.0);
    stack.prepare(mapping);
    let width = stack.layers[0].raster.as_ref().unwrap().painted.box_size.0 as f32;
    stack.start_move(1, 0, move_opts(r#"{ x = 200, anchor = "top-right" }"#));
    stack.tick(Instant::now(), mapping);
    assert_eq!(x_of(&stack, 1), 200.0 - width);
}

// ── Software compositing ────────────────────────────────────────────────────────────────────

/// Composite `stack` onto a grey 10x10 software buffer whose content area is `content`.
fn composite(stack: &mut LayerStack, content: Rect, space: (f32, f32)) -> Vec<u32> {
    let mut pixels = vec![0x0080_8080u32; 100];
    stack.prepare(Mapping::new(
        Some(space),
        PhysicalSize::new(content.width, content.height),
        1.0,
    ));
    let mut buffer = Buffer::new(&mut pixels, 10, 10);
    stack.draw_cpu(&mut buffer, content);
    pixels
}

#[test]
fn an_opaque_rect_replaces_the_content_under_it() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#ff0000", x = 2, y = 2, width = 3, height = 3 }"##),
    );
    let pixels = composite(&mut stack, content_rect(10, 10), (10.0, 10.0));
    assert_eq!(pixels[2 * 10 + 2], 0x00FF_0000);
    assert_eq!(pixels[4 * 10 + 4], 0x00FF_0000);
    assert_eq!(pixels[5 * 10 + 5], 0x0080_8080, "outside the rect");
    assert_eq!(pixels[10 + 1], 0x0080_8080, "outside the rect");
}

#[test]
fn layer_opacity_blends_with_the_content() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#ffffff", opacity = 0.5 }"##),
    );
    let pixels = composite(&mut stack, content_rect(10, 10), (10.0, 10.0));
    // Half of white over 0x80 grey.
    let expected = (255.0 * 0.5 + 128.0 * 0.5f32).round() as u32;
    assert_eq!(pixels[0], expected << 16 | expected << 8 | expected);
}

#[test]
fn translucent_colours_blend_too() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(r##"{ type = "rect", color = "#00000080" }"##));
    let pixels = composite(&mut stack, content_rect(10, 10), (10.0, 10.0));
    let channel = pixels[0] & 0xFF;
    assert!(
        (63..=65).contains(&channel),
        "about half of the grey left: {channel:#x}"
    );
}

#[test]
fn layers_are_clipped_to_the_content() {
    // Content is the 6x6 square at (2, 2); a rect covering it and beyond, in every direction.
    let content = Rect {
        x: 2,
        y: 2,
        width: 6,
        height: 6,
    };
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#ff0000", x = -5, y = -5, width = 20, height = 20 }"##),
    );
    let pixels = composite(&mut stack, content, (6.0, 6.0));
    for y in 0..10 {
        for x in 0..10 {
            let inside = (2..8).contains(&x) && (2..8).contains(&y);
            let expected = if inside { 0x00FF_0000 } else { 0x0080_8080 };
            assert_eq!(pixels[y * 10 + x], expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn a_layer_entirely_outside_draws_nothing() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#ff0000", x = 50, y = 50, width = 5, height = 5 }"##),
    );
    let pixels = composite(&mut stack, content_rect(10, 10), (10.0, 10.0));
    assert!(pixels.iter().all(|&p| p == 0x0080_8080));
}

#[test]
fn higher_layers_draw_over_lower_ones() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#0000ff", z_index = 1 }"##),
    );
    stack.add(2, spec(r##"{ type = "rect", color = "#ff0000" }"##));
    let pixels = composite(&mut stack, content_rect(10, 10), (10.0, 10.0));
    assert_eq!(pixels[0], 0x0000_00FF);
}

#[test]
fn outline_is_drawn_inside_the_box() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", outline_color = "#ff0000", outline_width = 2 }"##),
    );
    let pixels = composite(&mut stack, content_rect(10, 10), (10.0, 10.0));
    assert_eq!(pixels[0], 0x00FF_0000, "the corner is outline");
    assert_eq!(pixels[5 * 10 + 5], 0x0080_8080, "the middle is untouched");
}

// ── GPU compositing ─────────────────────────────────────────────────────────────────────────

fn wgpu_state() -> Option<Arc<WgpuState>> {
    pollster::block_on(WgpuState::headless()).ok().map(Arc::new)
}

/// Draw `stack` over a cleared 10x10 offscreen target whose content area is `content`, and read
/// the pixels back. `None` without a GPU adapter, so the test skips.
fn composite_gpu(stack: &mut LayerStack, content: Rect, clear: wgpu::Color) -> Option<Vec<u8>> {
    use crate::window::target::RenderTarget;

    let Some(wgpu) = wgpu_state() else {
        eprintln!("no GPU adapter; skipping");
        return None;
    };
    let mut target = RenderTarget::offscreen(wgpu.clone(), PhysicalSize::new(10, 10), clear)
        .with_premultiplied_alpha(true);

    stack.prepare(Mapping::new(
        Some((content.width as f32, content.height as f32)),
        PhysicalSize::new(content.width, content.height),
        1.0,
    ));
    stack.prepare_gpu(&wgpu, 1.0);

    let pipeline = target.overlay_pipeline();
    target
        .draw_wgpu(|rpass| stack.draw_gpu(rpass, &pipeline, content, PhysicalSize::new(10, 10)))
        .unwrap();
    Some(target.read_back())
}

fn rgba_at(pixels: &[u8], x: usize, y: usize) -> [u8; 4] {
    let i = (y * 10 + x) * 4;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

#[test]
fn gpu_rect_is_placed_and_clipped() {
    let content = Rect {
        x: 2,
        y: 2,
        width: 6,
        height: 6,
    };
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#ff0000", x = -3, y = 1, width = 6, height = 20 }"##),
    );
    let Some(pixels) = composite_gpu(&mut stack, content, wgpu::Color::BLACK) else {
        return;
    };

    // Content-space x in -3..3, y in 1..21, clipped to the content: outer x 2..5, y 3..8.
    for y in 0..10 {
        for x in 0..10 {
            let inside = (2..5).contains(&x) && (3..8).contains(&y);
            let pixel = rgba_at(&pixels, x, y);
            if inside {
                assert_eq!(pixel[..3], [255, 0, 0], "pixel ({x}, {y})");
            } else {
                assert_eq!(pixel[..3], [0, 0, 0], "pixel ({x}, {y})");
            }
        }
    }
}

#[test]
fn gpu_layer_opacity_blends_over_what_is_there() {
    let mut stack = LayerStack::default();
    stack.add(
        1,
        spec(r##"{ type = "rect", color = "#ffffff", opacity = 0.5 }"##),
    );
    let Some(pixels) = composite_gpu(&mut stack, content_rect(10, 10), wgpu::Color::BLACK) else {
        return;
    };
    // Half white over black, blended in linear light and stored as sRGB: about 0xBC.
    let [r, g, b, a] = rgba_at(&pixels, 5, 5);
    assert!((180..=195).contains(&r), "r = {r}");
    assert_eq!((r, g), (g, b));
    assert_eq!(a, 255);
}

#[test]
fn gpu_resources_survive_a_backend_round_trip() {
    let mut stack = LayerStack::default();
    stack.add(1, spec(RED));
    if composite_gpu(&mut stack, content_rect(10, 10), wgpu::Color::BLACK).is_none() {
        return;
    }
    stack.drop_gpu();
    let pixels = composite_gpu(&mut stack, content_rect(10, 10), wgpu::Color::BLACK).unwrap();
    assert_eq!(rgba_at(&pixels, 0, 0)[..3], [255, 0, 0]);
}

#[test]
fn anchor_is_reexported_for_specs() {
    // Guards the import above: specs deserialize their anchor with the same type windows use.
    let parsed = spec(r##"{ type = "rect", anchor = "center" }"##);
    assert_eq!(parsed.geometry.anchor, Anchor::Center);
}

/// Not a check: renders a sample of every text style to `$LAYER_PREVIEW` (a PNG path) for a
/// person to look at. Run with
/// `LAYER_PREVIEW=/tmp/layers.png cargo test -p lewdware --lib layer_preview -- --ignored`.
#[test]
#[ignore]
fn layer_preview() {
    let Ok(path) = std::env::var("LAYER_PREVIEW") else {
        return;
    };
    let mapping = Mapping::new(Some((600.0, 400.0)), PhysicalSize::new(600, 400), 1.0);
    let mut stack = LayerStack::default();
    let specs = [
        r##"{ type = "rect", color = "#3a6ea5" }"##,
        r##"{ type = "rect", color = "#ffffff40", x = 20, y = 20, width = 260, height = 160,
              corner_radius = 16, outline_color = "#ffffff", outline_width = 3 }"##,
        r##"{ type = "text", text = "Good.", font = "display", font_size = 72, color = "#ffffff",
              outline_color = "#000000", outline_width = 4, x = 300, y = 20, anchor = "top-left" }"##,
        r##"{ type = "text", text = "A caption that wraps across more than one line of text",
              width = 260, x = 30, y = 30, font_size = 22, color = "#000000", align = "left" }"##,
        r##"{ type = "text", text = "Speech bubble", background_color = "#ffffffe0",
              corner_radius = 12, font_size = 28, x = 300, y = 200, anchor = "center", color = "#202020" }"##,
        r##"{ type = "text", text = "bold mono", font = "mono", bold = true, font_size = 30,
              x = 300, y = 300, anchor = "center", color = "#ffff00" }"##,
        r##"{ type = "text", text = "OBEY", font = "display", font_size = { percent = 12 },
              x = { percent = 50 }, y = { percent = 100 }, anchor = "bottom-center",
              color = "#ff3030", outline_color = "#000000", opacity = 0.7 }"##,
    ];
    for (id, source) in specs.iter().enumerate() {
        stack.add(id as u64, spec(source));
    }

    // A 2:1 picture — a gradient with a translucent disc — in boxes of 120x120, fitted each way,
    // along the right-hand edge; the last one mid-way through a move.
    let picture = ImageData::from_fn(80, 40, |x, y| {
        let (dx, dy) = (x as f32 - 40.0, y as f32 - 20.0);
        let alpha = if dx * dx + dy * dy < 15.0 * 15.0 {
            140
        } else {
            255
        };
        image::Rgba([(x * 3) as u8, (y * 6) as u8, 160, alpha])
    });
    for (i, fit) in ["contain", "cover", "stretch"].iter().enumerate() {
        let id = 100 + i as u64;
        let extra = format!(
            r##", fit = "{fit}", x = 470, y = {}, width = 120, height = 120"##,
            10 + i * 130
        );
        stack.add(id, image_spec(80, 40, &extra));
        stack.set_image(id, 9, &picture);
    }
    stack.add(110, image_spec(80, 40, ", x = 20, y = 300, width = 100"));
    stack.set_image(110, 9, &picture);
    stack.prepare(mapping);
    let start = Instant::now();
    stack.start_move(110, 0, move_opts("{ x = 300, duration = 1000 }"));
    stack.tick(start, mapping);
    stack.tick(start + Duration::from_millis(500), mapping);
    stack.prepare(mapping);

    let mut pixels = vec![0u32; 600 * 400];
    let mut buffer = Buffer::new(&mut pixels, 600, 400);
    stack.draw_cpu(&mut buffer, content_rect(600, 400));
    let rgb: Vec<u8> = pixels
        .iter()
        .flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8])
        .collect();
    image::RgbImage::from_raw(600, 400, rgb)
        .unwrap()
        .save(path)
        .unwrap();
}
