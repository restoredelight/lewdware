use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::Ordering;

use winit::dpi::LogicalSize;
use winit::event_loop::ActiveEventLoop;

use crate::error::{LewdwareError, Result};
use crate::lua::{AudioAction, ItemAction, ItemId, LayerOp, LuaRequest, WindowAction};
use crate::media::{MediaError, MediaRequirement, RequirementId, ResolvedMedia};

use super::pending::{PendingItem, PendingItemOpts, RequirementState};
use super::{ItemSlot, LayerLoad, LewdwareApp};

impl LewdwareApp {
    pub(super) fn process_lua_request(
        &mut self,
        request: LuaRequest,
        event_loop: &ActiveEventLoop,
    ) -> bool {
        if !match request {
            LuaRequest::SpawnImage {
                id,
                media_id,
                window_opts,
                tx,
            } => tx
                .send(self.spawn_image(id, media_id, window_opts, event_loop))
                .is_ok(),
            LuaRequest::SpawnVideo {
                id,
                media_id,
                loop_video,
                audio,
                volume,
                window_opts,
                tx,
            } => tx
                .send(self.spawn_video(
                    id,
                    media_id,
                    loop_video,
                    audio,
                    volume,
                    window_opts,
                    event_loop,
                ))
                .is_ok(),
            LuaRequest::SpawnDialog {
                id,
                elements,
                window_opts,
                tx,
            } => tx
                .send(self.spawn_dialog(id, elements, window_opts, event_loop))
                .is_ok(),
            LuaRequest::SpawnText {
                id,
                text,
                style,
                window_opts,
                tx,
            } => tx
                .send(self.spawn_text(id, text, style, window_opts, event_loop))
                .is_ok(),
            LuaRequest::SpawnAudio {
                id,
                media_id,
                loop_audio,
                volume,
                tx,
            } => tx
                .send(self.spawn_audio(id, media_id, loop_audio, volume, event_loop))
                .is_ok(),
            LuaRequest::SetWallpaper { file, tx } => tx.send(self.set_wallpaper(file)).is_ok(),
            LuaRequest::ResetWallpaper { tx } => {
                self.reset_wallpaper();
                tx.send(())
            }
            .is_ok(),
            LuaRequest::OpenLink { url, tx } => tx.send(self.open_link(url)).is_ok(),
            LuaRequest::ShowNotification { notification, tx } => {
                tx.send(self.show_notification(notification)).is_ok()
            }
            LuaRequest::ListMonitors { tx } => tx.send(self.monitors.list(event_loop)).is_ok(),
            LuaRequest::PrimaryMonitor { tx } => tx
                .send(self.monitors.primary(event_loop).map_err(|err| err.into()))
                .is_ok(),
            LuaRequest::Exit { tx } => {
                self.mode_completed = true;
                let _ = tx.send(());
                event_loop.exit();
                return true;
            }
            LuaRequest::ItemAction {
                id,
                action: ItemAction::Window(WindowAction::Layer { tx, layer, op }),
            } => tx
                .send(self.apply_layer_op(id, layer, op, event_loop))
                .is_ok(),
            LuaRequest::ItemAction {
                id,
                action: ItemAction::Window(action),
            } => self.handle_window_action(id, action),
            LuaRequest::ItemAction {
                id,
                action: ItemAction::Audio(action),
            } => self.handle_audio_action(id, action),
        } {
            tracing::error!("Couldn't send response");
        }

        false
    }

    /// Applies one window action to the item `id` names, answering whether its reply channel was
    /// still open. An id with no item left (already closed, or never spawned) is not an error --
    /// Lua holds handles that outlive their windows -- so it answers `true` and does nothing.
    pub(super) fn handle_window_action(&mut self, id: ItemId, action: WindowAction) -> bool {
        // Restacking needs the other windows too, so it can't hold `entry` below.
        if let WindowAction::SetZIndex { tx, z_index } = action {
            if self.set_shown_z_index(id, z_index) {
                return tx.send(()).is_ok();
            }
            if let Some(ItemSlot::Pending(item)) = self.items.get_mut(&id)
                && let Some(pending) = item.opts.window_mut()
            {
                // Not shown yet: it is placed with this number when it is.
                pending.window.popup_opts.z_index = z_index;
                return tx.send(()).is_ok();
            }
            // No such window: dropping `tx` tells Lua so, as for every other action.
            return true;
        }

        if let Entry::Occupied(mut entry) = self.items.entry(id) {
            match action {
                WindowAction::CloseWindow { tx } => {
                    self.remove_item(id);
                    tx.send(()).is_ok()
                }
                WindowAction::PauseVideo { tx } => tx
                    .send(match entry.get_mut() {
                        ItemSlot::Window(popup) => {
                            if popup.pause() {
                                Ok(())
                            } else {
                                Err(LewdwareError::Internal("Invalid window type"))
                            }
                        }
                        ItemSlot::Pending(PendingItem {
                            opts: PendingItemOpts::Video { paused, .. },
                            ..
                        }) => {
                            *paused = true;
                            Ok(())
                        }
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok(),
                WindowAction::PlayVideo { tx } => tx
                    .send(match entry.get_mut() {
                        ItemSlot::Window(popup) => {
                            if popup.play() {
                                Ok(())
                            } else {
                                Err(LewdwareError::Internal("Invalid window type"))
                            }
                        }
                        ItemSlot::Pending(PendingItem {
                            opts: PendingItemOpts::Video { paused, .. },
                            ..
                        }) => {
                            *paused = false;
                            Ok(())
                        }
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok(),
                WindowAction::SetVideoVolume { tx, volume } => {
                    let volume = volume * self.config.volume.video;
                    tx.send(match entry.get_mut() {
                        ItemSlot::Window(popup) => {
                            if popup.set_volume(volume) {
                                Ok(())
                            } else {
                                Err(LewdwareError::Internal("Invalid window type"))
                            }
                        }
                        ItemSlot::Pending(PendingItem {
                            opts:
                                PendingItemOpts::Video {
                                    volume: pending_volume,
                                    pending_volume_fade,
                                    ..
                                },
                            ..
                        }) => {
                            *pending_volume = volume;
                            *pending_volume_fade = None;
                            Ok(())
                        }
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok()
                }
                WindowAction::FadeVideoVolume { tx, id, opts } => {
                    let opts = opts.map(|mut opts| {
                        opts.volume *= self.config.volume.video;
                        opts
                    });
                    tx.send(match entry.get_mut() {
                        ItemSlot::Window(popup) => popup
                            .start_volume_fade(id, opts)
                            .then_some(())
                            .ok_or(LewdwareError::Internal("Invalid window type")),
                        ItemSlot::Pending(PendingItem {
                            opts:
                                PendingItemOpts::Video {
                                    pending_volume_fade,
                                    ..
                                },
                            ..
                        }) => {
                            *pending_volume_fade = opts.map(|opts| (id, opts));
                            Ok(())
                        }
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok()
                }
                WindowAction::SetVideoLoop { tx, loop_video } => tx
                    .send(match entry.get_mut() {
                        ItemSlot::Window(popup) => {
                            if popup.set_loop(loop_video) {
                                Ok(())
                            } else {
                                Err(LewdwareError::Internal("Invalid window type"))
                            }
                        }
                        ItemSlot::Pending(PendingItem {
                            opts:
                                PendingItemOpts::Video {
                                    loop_video: pending,
                                    ..
                                },
                            ..
                        }) => {
                            pending.store(loop_video, Ordering::Relaxed);
                            Ok(())
                        }
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok(),
                WindowAction::AddVideoCue { tx, cue_id, time } => tx
                    .send(match entry.get_mut() {
                        ItemSlot::Window(popup) => popup
                            .add_cue(cue_id, time)
                            .then_some(())
                            .ok_or(LewdwareError::Internal("Invalid window type")),
                        ItemSlot::Pending(PendingItem {
                            opts: PendingItemOpts::Video { pending_cues, .. },
                            ..
                        }) => {
                            pending_cues.push((cue_id, time));
                            Ok(())
                        }
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok(),
                WindowAction::Move { id, tx, opts } => tx
                    .send(match entry.get_mut() {
                        ItemSlot::Window(popup) => popup.state.start_move(id, opts),
                        ItemSlot::Pending(item) => item
                            .opts
                            .window_mut()
                            .map(|pending| pending.pending_move = Some((id, opts)))
                            .ok_or(LewdwareError::Internal("Invalid window type")),
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok(),
                WindowAction::SetText { tx, text } => tx
                    .send(match entry.get_mut() {
                        ItemSlot::Window(popup) => match text {
                            Some(text) => {
                                if popup.set_text(text) {
                                    Ok(())
                                } else {
                                    Err(LewdwareError::Internal("Invalid window type"))
                                }
                            }
                            None => {
                                Err(LewdwareError::Internal("Text windows require non-nil text"))
                            }
                        },
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    })
                    .is_ok(),
                WindowAction::UpdateDialogElement { tx, id, props } => {
                    let updated = match entry.get_mut() {
                        ItemSlot::Window(popup) => popup.update_element(&id, props),
                        _ => false,
                    };
                    tx.send(updated).is_ok()
                }
                WindowAction::GetDialogValues { tx } => {
                    let values = match entry.get() {
                        ItemSlot::Window(popup) => popup.values(),
                        _ => HashMap::new(),
                    };
                    tx.send(values).is_ok()
                }
                WindowAction::GetDialogValue { id, tx } => {
                    let value = match entry.get() {
                        ItemSlot::Window(popup) => popup.value(&id),
                        _ => None,
                    };
                    tx.send(value).is_ok()
                }
                WindowAction::Layer { .. } => unreachable!("handled by apply_layer_op"),
                WindowAction::SetTitle { tx, title } => {
                    match entry.get_mut() {
                        ItemSlot::Window(popup) => popup.state.set_title(title),
                        ItemSlot::Pending(item) => {
                            if let Some(pending) = item.opts.window_mut() {
                                pending.title = title;
                            }
                        }
                        _ => {}
                    }
                    tx.send(()).is_ok()
                }
                WindowAction::SetOpacity { tx, opacity } => {
                    let result = match entry.get_mut() {
                        ItemSlot::Window(popup) => {
                            if opacity != 1.0 && !popup.state.transparent() {
                                Err(LewdwareError::Internal(
                                    "Cannot change opacity on a non-transparent window. \
                                     Ensure the window is created with transparency \
                                     enabled: use media that has an alpha channel, set \
                                     `opacity` to a value below 1.0, or set \
                                     `transparent = true`.",
                                ))
                            } else {
                                popup.state.set_opacity(opacity);
                                Ok(())
                            }
                        }
                        ItemSlot::Pending(item) => match item.opts.window_mut() {
                            Some(pending)
                                if opacity != 1.0 && !pending.window.popup_opts.transparent =>
                            {
                                Err(LewdwareError::Internal(
                                    "Cannot change opacity on a non-transparent window. \
                                     Ensure the window is created with transparency \
                                     enabled: use media that has an alpha channel, set \
                                     `opacity` to a value below 1.0, or set \
                                     `transparent = true`.",
                                ))
                            }
                            Some(pending) => {
                                pending.opacity = opacity;
                                Ok(())
                            }
                            None => Err(LewdwareError::Internal("Invalid window type")),
                        },
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    };
                    tx.send(result).is_ok()
                }
                WindowAction::Fade { id, tx, opts } => {
                    let result = match entry.get_mut() {
                        ItemSlot::Window(popup) => {
                            if !popup.state.transparent() {
                                Err(LewdwareError::Internal(
                                    "Cannot fade a non-transparent window. Ensure the \
                                     window is created with transparency enabled: use \
                                     media that has an alpha channel, set `opacity` to \
                                     a value below 1.0, or set `transparent = true`.",
                                ))
                            } else {
                                popup.state.start_fade(id, opts)
                            }
                        }
                        ItemSlot::Pending(item) => match item.opts.window_mut() {
                            Some(pending) if !pending.window.popup_opts.transparent => {
                                Err(LewdwareError::Internal(
                                    "Cannot fade a non-transparent window. Ensure the \
                                     window is created with transparency enabled: use \
                                     media that has an alpha channel, set `opacity` to \
                                     a value below 1.0, or set `transparent = true`.",
                                ))
                            }
                            Some(pending) => {
                                pending.pending_fade = Some((id, opts));
                                Ok(())
                            }
                            None => Err(LewdwareError::Internal("Invalid window type")),
                        },
                        _ => Err(LewdwareError::Internal("Invalid window type")),
                    };
                    tx.send(result).is_ok()
                }
                WindowAction::SetZIndex { .. } => unreachable!("handled above"),
            }
        } else {
            true
        }
    }

    /// The audio counterpart of [`Self::handle_window_action`], with the same "an id with no item
    /// is not an error" rule.
    pub(super) fn handle_audio_action(&mut self, id: ItemId, action: AudioAction) -> bool {
        if let Entry::Occupied(mut entry) = self.items.entry(id) {
            match action {
                AudioAction::Pause { tx } => {
                    match entry.get_mut() {
                        ItemSlot::Audio(player) => player.pause(),
                        ItemSlot::Pending(PendingItem {
                            opts: PendingItemOpts::Audio { paused, .. },
                            ..
                        }) => *paused = true,
                        _ => {}
                    }
                    tx.send(()).is_ok()
                }
                AudioAction::Play { tx } => {
                    match entry.get_mut() {
                        ItemSlot::Audio(player) => player.play(),
                        ItemSlot::Pending(PendingItem {
                            opts: PendingItemOpts::Audio { paused, .. },
                            ..
                        }) => *paused = false,
                        _ => {}
                    }
                    tx.send(()).is_ok()
                }
                AudioAction::SetVolume { tx, volume } => {
                    let volume = volume * self.config.volume.audio;
                    match entry.get_mut() {
                        ItemSlot::Audio(player) => player.set_volume(volume),
                        ItemSlot::Pending(PendingItem {
                            opts:
                                PendingItemOpts::Audio {
                                    volume: pending_volume,
                                    pending_volume_fade,
                                    ..
                                },
                            ..
                        }) => {
                            *pending_volume = volume;
                            *pending_volume_fade = None;
                        }
                        _ => {}
                    }
                    tx.send(()).is_ok()
                }
                AudioAction::FadeVolume { tx, id, opts } => {
                    let opts = opts.map(|mut opts| {
                        opts.volume *= self.config.volume.audio;
                        opts
                    });
                    match entry.get_mut() {
                        ItemSlot::Audio(player) => player.start_volume_fade(id, opts),
                        ItemSlot::Pending(PendingItem {
                            opts:
                                PendingItemOpts::Audio {
                                    pending_volume_fade,
                                    ..
                                },
                            ..
                        }) => *pending_volume_fade = opts.map(|opts| (id, opts)),
                        _ => {}
                    }
                    tx.send(()).is_ok()
                }
                AudioAction::AddCue { tx, cue_id, time } => {
                    match entry.get_mut() {
                        ItemSlot::Audio(player) => player.add_cue(cue_id, time),
                        ItemSlot::Pending(PendingItem {
                            opts: PendingItemOpts::Audio { pending_cues, .. },
                            ..
                        }) => pending_cues.push((cue_id, time)),
                        _ => {}
                    }
                    tx.send(()).is_ok()
                }
                AudioAction::Stop { tx } => {
                    match entry.get_mut() {
                        ItemSlot::Audio(player) => player.stop(),
                        ItemSlot::Pending(_) => {}
                        _ => {}
                    }

                    self.remove_item(id);
                    tx.send(()).is_ok()
                }
            }
        } else {
            true
        }
    }

    pub(super) fn process_lua_requests(&mut self, event_loop: &ActiveEventLoop) {
        while let Ok(request) = self.lua_request_rx.try_recv() {
            if self.process_lua_request(request, event_loop) {
                return;
            }
        }
    }

    /// Apply a layer operation to a window, live or pending, and ask for any image it now needs.
    /// Returns whether the layer was there to apply it to.
    pub(super) fn apply_layer_op(
        &mut self,
        id: ItemId,
        layer: u64,
        op: LayerOp,
        event_loop: &ActiveEventLoop,
    ) -> bool {
        let applied = match self.items.get_mut(&id) {
            Some(ItemSlot::Window(popup)) => popup.layers_mut().apply(layer, op),
            Some(ItemSlot::Pending(item)) => item
                .opts
                .window_mut()
                .is_some_and(|pending| pending.layers.apply(layer, op)),
            _ => false,
        };
        if applied {
            self.request_layer_media(id, event_loop);
        }
        applied
    }

    /// Ask the media manager for the images the window's layers need and nobody has asked for.
    pub(super) fn request_layer_media(&mut self, id: ItemId, event_loop: &ActiveEventLoop) {
        let requests = match self.items.get_mut(&id) {
            Some(ItemSlot::Window(popup)) => {
                let bound = popup.state.inner_size();
                popup.layers_mut().take_media_requests(bound)
            }
            Some(ItemSlot::Pending(item)) => match item.opts.window_mut() {
                Some(pending) => {
                    let opts = &pending.window.popup_opts;
                    let bound = LogicalSize::new(opts.width, opts.height)
                        .to_physical::<u32>(pending.window.monitor.scale_factor);
                    pending.layers.take_media_requests(bound)
                }
                None => return,
            },
            _ => return,
        };

        for request in requests {
            let requirement = self.new_requirement(MediaRequirement::Image {
                media_id: request.media_id,
                width: request.width,
                height: request.height,
            });
            let load = LayerLoad {
                item: id,
                layer: request.layer,
                media_id: request.media_id,
            };
            let RequirementState::Pending(media) = requirement.state else {
                continue;
            };
            self.layer_loads.insert(requirement.id, load);
            if let Err(err) = self.media_manager.resolve(requirement.id, media) {
                self.layer_loads.remove(&requirement.id);
                self.layer_media_failed(load, err, event_loop);
            }
        }
    }

    /// A layer's image arrived (or failed to).
    fn handle_layer_media(
        &mut self,
        load: LayerLoad,
        result: Result<ResolvedMedia, MediaError>,
        event_loop: &ActiveEventLoop,
    ) {
        let image = match result {
            Ok(ResolvedMedia::Image(image)) => image,
            Ok(_) => {
                return self.layer_media_failed(load, "the media was not an image", event_loop);
            }
            Err(err) => return self.layer_media_failed(load, err, event_loop),
        };

        match self.items.get_mut(&load.item) {
            Some(ItemSlot::Window(popup)) => {
                popup
                    .layers_mut()
                    .set_image(load.layer, load.media_id, &image);
            }
            Some(ItemSlot::Pending(item)) => {
                if let Some(pending) = item.opts.window_mut() {
                    pending.layers.set_image(load.layer, load.media_id, &image);
                }
            }
            _ => {}
        }
        self.try_finalize_item(event_loop, load.item);
    }

    /// A layer whose image can't be loaded is removed; its window carries on without it.
    fn layer_media_failed(
        &mut self,
        load: LayerLoad,
        err: impl std::fmt::Display,
        event_loop: &ActiveEventLoop,
    ) {
        let removed = match self.items.get_mut(&load.item) {
            Some(ItemSlot::Window(popup)) => {
                popup.layers_mut().media_failed(load.layer, load.media_id)
            }
            Some(ItemSlot::Pending(item)) => item
                .opts
                .window_mut()
                .is_some_and(|pending| pending.layers.media_failed(load.layer, load.media_id)),
            _ => false,
        };
        if removed {
            tracing::warn!("A layer's image failed to load, so the layer was removed: {err}");
        }
        self.try_finalize_item(event_loop, load.item);
    }

    pub(super) fn handle_media_resolved(
        &mut self,
        requirement_id: RequirementId,
        result: Result<ResolvedMedia, MediaError>,
        event_loop: &ActiveEventLoop,
    ) {
        if let Some(load) = self.layer_loads.remove(&requirement_id) {
            return self.handle_layer_media(load, result, event_loop);
        }

        let Some(item_id) = self.requirement_owners.remove(&requirement_id) else {
            return;
        };

        let media = match result {
            Ok(media) => media,
            Err(err) => return self.pending_item_failed(item_id, "Failed to resolve media", err),
        };

        let resolved = match self.items.get_mut(&item_id) {
            Some(ItemSlot::Pending(item)) => item.resolve(requirement_id, media),
            _ => return,
        };
        if let Err(err) = resolved {
            return self.pending_item_failed(item_id, "Failed to resolve media", err);
        }

        self.try_finalize_item(event_loop, item_id);
    }
}
