//! The `Layer` handle Lua holds for one layer of a window (`design/layers.md`), and the per-window
//! registry of them.
//!
//! A handle keeps the layer's current spec, so that `Layer:update()` can merge a partial table on
//! this side — validating the result exactly as a fresh spec is validated — and send the main
//! thread a whole spec to swap in.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use mlua::{
    ExternalResult, FromLua, Lua, LuaSerdeExt, UserData, UserDataFields, UserDataMethods,
    serde::SerializeOptions,
};

use crate::{
    app::EventPoster,
    lua::{LayerOp, LayerSpec, dev_log::log_noop, request::WindowRequestSender},
};

impl FromLua for LayerSpec {
    fn from_lua(value: mlua::Value, lua: &Lua) -> mlua::Result<Self> {
        lua.from_value(value)
    }
}

pub struct LayerHandle<T: EventPoster> {
    /// The engine's id for the layer, unique within its window.
    id: u64,
    state: RefCell<LayerState>,
    request_sender: WindowRequestSender<T>,
    dev_mode: bool,
}

struct LayerState {
    spec: LayerSpec,
    removed: bool,
}

impl<T: EventPoster> LayerHandle<T> {
    fn new(
        id: u64,
        spec: LayerSpec,
        removed: bool,
        request_sender: WindowRequestSender<T>,
        dev_mode: bool,
    ) -> Self {
        Self {
            id,
            state: RefCell::new(LayerState { spec, removed }),
            request_sender,
            dev_mode,
        }
    }

    fn name(&self) -> Option<String> {
        self.state.borrow().spec.id.clone()
    }

    fn is_removed(&self) -> bool {
        self.state.borrow().removed
    }

    fn mark_removed(&self) {
        self.state.borrow_mut().removed = true;
    }

    /// Send `op` for this layer, unless it is already dead. Marks it dead if the main thread no
    /// longer knows it (its window closed). Returns whether it was applied.
    fn send(&self, lua: &Lua, what: &str, op: LayerOp) -> mlua::Result<bool> {
        let applied =
            !self.is_removed() && self.request_sender.layer(self.id, op).into_lua_err()?;
        if !applied {
            self.mark_removed();
            if self.dev_mode {
                log_noop(lua, what);
            }
        }
        Ok(applied)
    }
}

impl<T: EventPoster> UserData for LayerHandle<T> {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(this.name()));
        fields.add_field_method_get("removed", |_, this| Ok(this.is_removed()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("update", |lua, this, props: mlua::Table| {
            if this.is_removed() {
                if this.dev_mode {
                    log_noop(lua, "Layer:update()");
                }
                return Ok(false);
            }
            let spec = merge(lua, &this.state.borrow().spec, props)?;
            let applied = this.send(lua, "Layer:update()", LayerOp::Replace(spec.clone()))?;
            if applied {
                this.state.borrow_mut().spec = spec;
            }
            Ok(applied)
        });

        methods.add_method("set_opacity", |lua, this, opacity: f32| {
            let opacity = opacity.clamp(0.0, 1.0);
            let applied = this.send(lua, "Layer:set_opacity()", LayerOp::SetOpacity(opacity))?;
            if applied {
                this.state.borrow_mut().spec.geometry.opacity = opacity;
            }
            Ok(applied)
        });

        methods.add_method("set_z_index", |lua, this, z_index: i32| {
            let applied = this.send(lua, "Layer:set_z_index()", LayerOp::SetZIndex(z_index))?;
            if applied {
                this.state.borrow_mut().spec.geometry.z_index = z_index;
            }
            Ok(applied)
        });

        methods.add_method("remove", |lua, this, _: ()| {
            let applied = this.send(lua, "Layer:remove()", LayerOp::Remove)?;
            this.mark_removed();
            Ok(applied)
        });
    }
}

/// `current` with the fields of `props` laid over it. `type` and `id` cannot change.
fn merge(lua: &Lua, current: &LayerSpec, props: mlua::Table) -> mlua::Result<LayerSpec> {
    for key in ["type", "id"] {
        if !props.get::<mlua::Value>(key)?.is_nil() {
            return Err(mlua::Error::runtime(format!(
                "Layer:update() cannot change a layer's `{key}`"
            )));
        }
    }

    let options = SerializeOptions::new().serialize_none_to_null(false);
    let merged = lua.to_value_with(current, options)?;
    let mlua::Value::Table(merged) = merged else {
        return Err(mlua::Error::runtime(
            "a layer spec did not serialise to a table",
        ));
    };
    for pair in props.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair?;
        merged.set(key, value)?;
    }
    lua.from_value(mlua::Value::Table(merged))
}

/// Every layer handle a window has given out, so `Window:layer()` can find them by name and a
/// closing window can mark them all dead.
///
/// Each handle is kept with the one Lua userdata wrapping it, so a layer is always the *same* Lua
/// value: `window:layer("a") == window:layer("a")`, and handles work as table keys.
pub struct LayerRegistry<T: EventPoster> {
    /// The next engine id. Spawn-time layers take `0..n` (see `PopupSpawnOpts::layers`).
    next_id: u64,
    handles: HashMap<u64, (Rc<LayerHandle<T>>, mlua::AnyUserData)>,
}

impl<T: EventPoster> Default for LayerRegistry<T> {
    fn default() -> Self {
        Self {
            next_id: 0,
            handles: HashMap::new(),
        }
    }
}

impl<T: EventPoster> LayerRegistry<T> {
    /// Record the layers a window was spawned with, as `PopupSpawnOpts::resolve` numbered them.
    pub fn adopt(
        &mut self,
        lua: &Lua,
        layers: Vec<(u64, LayerSpec)>,
        request_sender: &WindowRequestSender<T>,
        dev_mode: bool,
    ) -> mlua::Result<()> {
        for (id, spec) in layers {
            self.next_id = self.next_id.max(id + 1);
            let handle = Rc::new(LayerHandle::new(
                id,
                spec,
                false,
                request_sender.clone(),
                dev_mode,
            ));
            let userdata = lua.create_userdata(handle.clone())?;
            self.handles.insert(id, (handle, userdata));
        }
        Ok(())
    }

    /// The live layer the mode named `name`.
    pub fn find(&self, name: &str) -> Option<mlua::AnyUserData> {
        self.handles
            .values()
            .find(|(handle, _)| !handle.is_removed() && handle.name().as_deref() == Some(name))
            .map(|(_, userdata)| userdata.clone())
    }

    /// Add a layer to the window. On a closed window the handle comes back already removed
    /// (and nothing is sent), as `Window:add_layer()` documents.
    pub fn add(
        &mut self,
        lua: &Lua,
        spec: LayerSpec,
        closed: bool,
        request_sender: &WindowRequestSender<T>,
        dev_mode: bool,
    ) -> mlua::Result<mlua::AnyUserData> {
        if let Some(name) = &spec.id
            && self.find(name).is_some()
        {
            return Err(mlua::Error::runtime(format!(
                "the window already has a layer with id \"{name}\""
            )));
        }

        let id = self.next_id;
        self.next_id += 1;

        let applied = !closed
            && request_sender
                .layer(id, LayerOp::Add(spec.clone()))
                .into_lua_err()?;
        if !applied && dev_mode {
            log_noop(lua, "Window:add_layer()");
        }

        let handle = Rc::new(LayerHandle::new(
            id,
            spec,
            !applied,
            request_sender.clone(),
            dev_mode,
        ));
        let userdata = lua.create_userdata(handle.clone())?;
        if applied {
            self.handles.insert(id, (handle, userdata.clone()));
        }
        Ok(userdata)
    }

    /// The window closed: every layer is dead.
    pub fn close(&mut self) {
        for (handle, _) in self.handles.values() {
            handle.mark_removed();
        }
        self.handles.clear();
    }
}

/// Reject a list of spawn-time layers that reuses an id, before the window is spawned.
pub fn check_unique_ids(layers: &[LayerSpec]) -> mlua::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for name in layers.iter().filter_map(|layer| layer.id.as_deref()) {
        if !seen.insert(name) {
            return Err(mlua::Error::runtime(format!(
                "two layers have the id \"{name}\""
            )));
        }
    }
    Ok(())
}
