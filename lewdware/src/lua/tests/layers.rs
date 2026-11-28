//! The layer API (`design/layers.md`) as a mode sees it: spawn-time layers, `Window:add_layer()`,
//! `Window:layer()`, and the `Layer` handle's methods and dead-object rules.

use super::harness::*;
use crate::lua::{LayerKind, LayerOp};

fn run(source: &str) -> Harness {
    let mut harness = Harness::new(&[("main.lua", source)], true);
    harness.run_entrypoint("main.lua").unwrap();
    harness
}

fn layer_ops(harness: &Harness) -> Vec<(u64, LayerOp, bool)> {
    harness
        .recorded()
        .into_iter()
        .filter_map(|recorded| match recorded {
            Recorded::Layer {
                layer, op, applied, ..
            } => Some((layer, op, applied)),
            _ => None,
        })
        .collect()
}

#[test]
fn spawn_time_layers_are_sent_with_the_spawn_and_reachable_by_id() {
    run_test(async {
        let harness = run(r##"
            local image = lewdware.media.get_image("pic.avif")
            local window = lewdware.popup.image(image, {
                layers = {
                    { type = "rect", color = "#ff000080" },
                    { type = "text", id = "caption", text = "Obey.", y = { percent = 90 } },
                },
            })

            local caption = window:layer("caption")
            assert(caption ~= nil, "named spawn-time layers are reachable")
            assert(caption.id == "caption")
            assert(caption.removed == false)
            assert(window:layer("caption") == caption, "the same handle every time")
            assert(window:layer("nothing") == nil)
        "##);

        let spawned: Vec<_> = harness
            .recorded()
            .into_iter()
            .filter_map(|recorded| match recorded {
                Recorded::SpawnLayer { layer, spec, .. } => Some((layer, spec)),
                _ => None,
            })
            .collect();
        assert_eq!(spawned.len(), 2);
        assert_eq!(spawned[0].0, 0);
        assert!(matches!(spawned[0].1.kind, LayerKind::Rect(_)));
        assert_eq!(spawned[1].0, 1);
        assert_eq!(spawned[1].1.id.as_deref(), Some("caption"));
    });
}

#[test]
fn duplicate_spawn_time_ids_are_an_error_at_the_call() {
    run_test(async {
        let mut harness = Harness::new(
            &[(
                "main.lua",
                r##"
                    local image = lewdware.media.get_image("pic.avif")
                    local ok, err = pcall(lewdware.popup.image, image, {
                        layers = {
                            { type = "rect", id = "a" },
                            { type = "rect", id = "a" },
                        },
                    })
                    assert(not ok, "expected an error")
                    assert(tostring(err):find("two layers have the id", 1, true), tostring(err))
                "##,
            )],
            true,
        );
        harness.run_entrypoint("main.lua").unwrap();
        assert!(
            !harness
                .recorded()
                .iter()
                .any(|recorded| matches!(recorded, Recorded::SpawnImage { .. })),
            "no window is spawned"
        );
    });
}

#[test]
fn invalid_specs_raise_errors() {
    run_test(async {
        run(r##"
            local image = lewdware.media.get_image("pic.avif")
            local window = lewdware.popup.image(image)
            assert(not pcall(window.add_layer, window, { type = "sparkles" }))
            assert(not pcall(window.add_layer, window, { type = "rect", color = "red" }))
            assert(not pcall(window.add_layer, window, { type = "text" }), "text needs text")
            assert(not pcall(lewdware.popup.image, image, { layers = { { type = "nope" } } }))
        "##);
    });
}

#[test]
fn added_layers_continue_after_the_spawn_time_ids() {
    run_test(async {
        let harness = run(r##"
            local image = lewdware.media.get_image("pic.avif")
            local window = lewdware.popup.image(image, { layers = { { type = "rect" } } })
            local layer = window:add_layer{ type = "rect", id = "bar", color = "#00ff00" }
            assert(layer.removed == false)
            assert(window:layer("bar") == layer)

            local ok, err = pcall(window.add_layer, window, { type = "rect", id = "bar" })
            assert(not ok and tostring(err):find("already has a layer", 1, true), tostring(err))
        "##);

        let ops = layer_ops(&harness);
        assert_eq!(ops.len(), 1, "the duplicate was never sent");
        let (layer, LayerOp::Add(spec), true) = &ops[0] else {
            panic!("expected an applied add, got {:?}", ops[0]);
        };
        assert_eq!(*layer, 1);
        assert_eq!(spec.id.as_deref(), Some("bar"));
    });
}

#[test]
fn update_merges_into_the_current_spec() {
    run_test(async {
        let harness = run(r##"
            local image = lewdware.media.get_image("pic.avif")
            local window = lewdware.popup.image(image)
            local layer = window:add_layer{
                type = "text", text = "One", x = 10, color = "#ff0000", font = "display",
            }
            assert(layer:update{ text = "Two", y = { percent = 50 } } == true)

            assert(not pcall(layer.update, layer, { type = "rect" }), "type cannot change")
            assert(not pcall(layer.update, layer, { id = "x" }), "id cannot change")
            assert(not pcall(layer.update, layer, { x = "left" }), "the merge is validated")

            -- A failed update leaves the spec as it was, so this still merges onto "Two".
            assert(layer:update{ bold = true } == true)
        "##);

        let replaced: Vec<_> = layer_ops(&harness)
            .into_iter()
            .filter_map(|(_, op, _)| match op {
                LayerOp::Replace(spec) => Some(spec),
                _ => None,
            })
            .collect();
        assert_eq!(replaced.len(), 2);

        let LayerKind::Text(text) = &replaced[1].kind else {
            panic!("still a text layer");
        };
        assert_eq!(text.text, "Two");
        assert!(text.style.bold);
        assert_eq!(text.style.font, crate::lua::TextFont::Display);
        assert!(text.style.color.is_some(), "untouched fields carry over");
        assert_eq!(
            replaced[1].geometry.x,
            Some(crate::lua::LayerCoord::Value(10.0))
        );
        assert_eq!(
            replaced[1].geometry.y,
            Some(crate::lua::LayerCoord::Percent { percent: 50.0 })
        );
    });
}

#[test]
fn set_opacity_and_set_z_index_send_their_ops() {
    run_test(async {
        let harness = run(r##"
            local image = lewdware.media.get_image("pic.avif")
            local window = lewdware.popup.image(image)
            local layer = window:add_layer{ type = "rect" }
            assert(layer:set_opacity(2) == true)
            assert(layer:set_z_index(-3) == true)
            -- Opacity and z_index set this way are part of the spec update() merges onto.
            assert(layer:update{ color = "#000000" } == true)
        "##);

        let ops = layer_ops(&harness);
        assert_eq!(ops[1].1, LayerOp::SetOpacity(1.0), "clamped to 0..1");
        assert_eq!(ops[2].1, LayerOp::SetZIndex(-3));
        let LayerOp::Replace(spec) = &ops[3].1 else {
            panic!("expected a replace");
        };
        assert_eq!(spec.geometry.opacity, 1.0);
        assert_eq!(spec.geometry.z_index, -3);
    });
}

#[test]
fn removed_layers_are_dead() {
    run_test(async {
        let harness = run(r##"
            local image = lewdware.media.get_image("pic.avif")
            local window = lewdware.popup.image(image)
            local layer = window:add_layer{ type = "rect", id = "box" }

            assert(layer:remove() == true)
            assert(layer.removed == true)
            assert(window:layer("box") == nil, "a removed layer can't be found")

            assert(layer:remove() == false)
            assert(layer:update{ color = "#ffffff" } == false)
            assert(layer:set_opacity(0.5) == false)
            assert(layer:set_z_index(1) == false)

            -- Its id is free again.
            local again = window:add_layer{ type = "rect", id = "box" }
            assert(again.removed == false)
        "##);

        let ops = layer_ops(&harness);
        // add, remove, add: nothing for the calls on the dead handle.
        assert_eq!(ops.len(), 3);
        assert_eq!(ops[1].1, LayerOp::Remove);
        assert!(ops[1].2);
    });
}

#[test]
fn closing_the_window_kills_its_layers() {
    run_test(async {
        let harness = run(r##"
            local image = lewdware.media.get_image("pic.avif")
            local window = lewdware.popup.image(image, {
                layers = { { type = "text", id = "caption", text = "Hi" } },
            })
            local caption = window:layer("caption")
            local added = window:add_layer{ type = "rect" }
            window:close()

            assert(caption.removed == true)
            assert(added.removed == true)
            assert(window:layer("caption") == nil)
            assert(caption:update{ text = "Bye" } == false)
            assert(added:remove() == false)

            -- Adding to a closed window hands back a layer that is already dead.
            local late = window:add_layer{ type = "rect" }
            assert(late.removed == true)
            assert(late:set_opacity(0.5) == false)
        "##);

        assert_eq!(
            layer_ops(&harness).len(),
            1,
            "only the add before the close"
        );
    });
}

#[test]
fn layers_work_on_every_window_type() {
    run_test(async {
        let harness = run(r##"
            local layer = { type = "rect", color = "#ff0000" }
            local text = lewdware.popup.text("Hello", { layers = { layer } })
            local dialog = lewdware.popup.dialog{
                elements = { { type = "text", text = "Hi" } },
                layers = { layer },
            }
            assert(text:add_layer(layer).removed == false)
            assert(dialog:add_layer(layer).removed == false)
        "##);

        let spawned = harness
            .recorded()
            .into_iter()
            .filter(|recorded| matches!(recorded, Recorded::SpawnLayer { .. }))
            .count();
        assert_eq!(spawned, 2);
        assert!(layer_ops(&harness).iter().all(|(_, _, applied)| *applied));
    });
}
