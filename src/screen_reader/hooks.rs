use super::{Error, Result, ScreenReader};
use crate::{keymap::InputMode, table::TableState, view::View};
use mlua::{Function, Lua, RegistryKey, Value};
use std::{borrow::Cow, sync::Arc};

impl ScreenReader {
    pub(crate) fn lua_binding_context(&self, lua: &Lua) -> Result<&std::rc::Rc<Lua>> {
        if !self.owns_lua_context(lua) {
            return Err(Error::InvalidLuaBindingContext);
        }
        self.lua_ctx.as_ref().ok_or(Error::InvalidLuaBindingContext)
    }

    pub(crate) fn owns_lua_context(&self, lua: &Lua) -> bool {
        self.owns_lua_generation(&lua.weak())
    }

    pub(crate) fn owns_lua_generation(&self, lua: &mlua::WeakLua) -> bool {
        self.lua_ctx_weak
            .as_ref()
            .is_some_and(|context| context == lua)
    }

    pub fn set_hook(&mut self, lua: &Lua, name: &str, value: Value) -> Result<()> {
        match value {
            Value::Nil => {
                let Some(slot) = self.lua_hooks.slot_mut(name) else {
                    return Err(Error::UnknownHook(name.into()));
                };
                if let Some(key) = slot.take() {
                    lua.remove_registry_value(key).map_err(Error::lua)?;
                }
                Ok(())
            }
            Value::Function(func) => {
                self.ensure_lua_hook_context(lua)?;
                let Some(slot) = self.lua_hooks.slot_mut(name) else {
                    return Err(Error::UnknownHook(name.into()));
                };
                if let Some(key) = slot.take() {
                    lua.remove_registry_value(key).map_err(Error::lua)?;
                }
                let key = lua.create_registry_value(func).map_err(Error::lua)?;
                *slot = Some(key);
                Ok(())
            }
            _ => Err(Error::InvalidHookValue),
        }
    }

    pub fn get_hook(&self, lua: &Lua, name: &str) -> Result<Value> {
        let Some(slot) = self.lua_hooks.slot(name) else {
            return Err(Error::UnknownHook(name.into()));
        };
        let Some(key) = slot else {
            return Ok(Value::Nil);
        };
        self.ensure_lua_hook_context(lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        Ok(Value::Function(func))
    }

    pub fn hook_on_startup(&mut self, config_path: &str) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_startup else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let tbl = lua.create_table().map_err(Error::lua)?;
        tbl.set("config_path", config_path).map_err(Error::lua)?;
        tbl.set("version", env!("CARGO_PKG_VERSION"))
            .map_err(Error::lua)?;
        tbl.set("pid", std::process::id()).map_err(Error::lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>(tbl));
        self.finish_lua_hook_call("on_startup", result, |_| Ok(()))
    }

    pub fn hook_on_reload(&mut self, config_path: &str) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_reload else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let tbl = lua.create_table().map_err(Error::lua)?;
        tbl.set("config_path", config_path).map_err(Error::lua)?;
        tbl.set("version", env!("CARGO_PKG_VERSION"))
            .map_err(Error::lua)?;
        tbl.set("pid", std::process::id()).map_err(Error::lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>(tbl));
        self.finish_lua_hook_call("on_reload", result, |_| Ok(()))
    }

    /// Whether startup must wait for a physically presented child frame
    /// before entering Lua. Most configurations do not install this hook, so
    /// their terminal input path can remain immediate.
    pub fn has_on_startup_hook(&self) -> bool {
        self.lua_hooks.on_startup.is_some()
    }

    pub fn hook_on_shutdown(&mut self, reason: &str) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_shutdown else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        crate::lua::enter(&lua, self, || func.call::<()>(reason)).map_err(Error::lua)
    }

    pub fn hook_on_error(&mut self, message: &str, context: &str) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_error else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>((message, context)));
        self.finish_lua_hook_call("on_error", result, |_| Ok(()))
    }

    pub fn hook_on_screen_update(&mut self, view: &View, overlay_active: bool) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_screen_update else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        if let Some((prev_screen, screen, _, _)) = view.full_contents_if_cached() {
            return self.call_on_screen_update(
                &lua,
                func,
                view,
                overlay_active,
                prev_screen,
                screen,
            );
        }
        let (mut prev_screen, mut screen) = self.auto_read_buffers.take_screen_scratch();
        view.prev_screen().contents_full_into(&mut prev_screen);
        view.contents_full_into(&mut screen);
        let result =
            self.call_on_screen_update(&lua, func, view, overlay_active, &prev_screen, &screen);
        self.auto_read_buffers
            .restore_screen_scratch(prev_screen, screen);
        result
    }

    pub(crate) fn hook_on_screen_update_cached(
        &mut self,
        view: &mut View,
        overlay_active: bool,
    ) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_screen_update else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        view.prepare_full_contents_cache();
        let (prev_screen, screen, _, _) = view.full_contents_from_cache();
        self.call_on_screen_update(&lua, func, view, overlay_active, prev_screen, screen)
    }

    fn call_on_screen_update(
        &mut self,
        lua: &Lua,
        func: Function,
        view: &View,
        overlay_active: bool,
        prev_screen: &str,
        screen: &str,
    ) -> Result<()> {
        let (rows, cols) = view.size();
        let (cursor_row, cursor_col) = view.screen().cursor_position();
        let (prev_cursor_row, prev_cursor_col) = view.prev_screen().cursor_position();
        let changed = self.screen_contents_changed(view, prev_screen, screen);
        let tbl = lua.create_table().map_err(Error::lua)?;
        tbl.set("rows", rows).map_err(Error::lua)?;
        tbl.set("cols", cols).map_err(Error::lua)?;
        tbl.set("cursor_row", cursor_row).map_err(Error::lua)?;
        tbl.set("cursor_col", cursor_col).map_err(Error::lua)?;
        tbl.set("prev_cursor_row", prev_cursor_row)
            .map_err(Error::lua)?;
        tbl.set("prev_cursor_col", prev_cursor_col)
            .map_err(Error::lua)?;
        tbl.set("changed", changed).map_err(Error::lua)?;
        tbl.set("overlay", overlay_active).map_err(Error::lua)?;
        tbl.set("screen", screen).map_err(Error::lua)?;
        tbl.set("prev_screen", prev_screen).map_err(Error::lua)?;
        let result = crate::lua::enter(lua, self, || func.call::<()>(tbl));
        self.finish_lua_hook_call("on_screen_update", result, |_| Ok(()))
    }

    fn screen_contents_changed(&mut self, view: &View, prev_full: &str, curr_full: &str) -> bool {
        let current = view.screen();
        let previous = view.prev_screen();
        if Arc::ptr_eq(&current.rows, &previous.rows) {
            return false;
        }
        let same_row_count = current.rows.len() == previous.rows.len();
        let mut all_cells_shared = same_row_count;
        let mut same_wrapping = same_row_count;
        let mut any_wrapped = false;
        if same_row_count {
            for (curr, prev) in current.rows.iter().zip(previous.rows.iter()) {
                any_wrapped |= curr.wrapped || prev.wrapped;
                if curr.wrapped != prev.wrapped {
                    same_wrapping = false;
                    all_cells_shared = false;
                } else if !Arc::ptr_eq(&curr.cells, &prev.cells) {
                    all_cells_shared = false;
                }
            }
        }
        if all_cells_shared {
            return false;
        }
        let hashes_match = view
            .full_contents_if_cached()
            .is_none_or(|(_, _, prev_hashes, curr_hashes)| prev_hashes == curr_hashes);
        if same_wrapping && hashes_match && prev_full == curr_full {
            let mut untrimmed_equal = true;
            for (curr, prev) in current.rows.iter().zip(previous.rows.iter()) {
                if !Arc::ptr_eq(&curr.cells, &prev.cells)
                    && !self.auto_read_buffers.rows_untrimmed_text_equal(curr, prev)
                {
                    untrimmed_equal = false;
                    break;
                }
            }
            if untrimmed_equal {
                return false;
            }
            if !any_wrapped {
                return true;
            }
        } else if same_row_count && !any_wrapped {
            return true;
        }
        self.auto_read_buffers
            .snapshot_contents_differ(current, previous)
    }

    pub fn hook_on_review_cursor_move(
        &mut self,
        old_pos: (u16, u16),
        new_pos: (u16, u16),
    ) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_review_cursor_move else {
            return Ok(());
        };
        if old_pos == new_pos {
            return Ok(());
        }
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let tbl = lua.create_table().map_err(Error::lua)?;
        tbl.set("row", new_pos.0).map_err(Error::lua)?;
        tbl.set("col", new_pos.1).map_err(Error::lua)?;
        tbl.set("prev_row", old_pos.0).map_err(Error::lua)?;
        tbl.set("prev_col", old_pos.1).map_err(Error::lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>(tbl));
        self.finish_lua_hook_call("on_review_cursor_move", result, |_| Ok(()))
    }

    pub fn hook_on_mode_change(&mut self, old: InputMode, new: InputMode) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_mode_change else {
            return Ok(());
        };
        if old == new {
            return Ok(());
        }
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result =
            crate::lua::enter(&lua, self, || func.call::<()>((old.as_str(), new.as_str())));
        self.finish_lua_hook_call("on_mode_change", result, |_| Ok(()))
    }

    pub(crate) fn hook_on_table_mode_enter(&mut self, table_state: &TableState) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_table_mode_enter else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let model = table_state.model();
        let tbl = lua.create_table().map_err(Error::lua)?;
        tbl.set("top", model.top()).map_err(Error::lua)?;
        tbl.set("bottom", model.bottom()).map_err(Error::lua)?;
        tbl.set("columns", model.column_count())
            .map_err(Error::lua)?;
        if let Some(row) = model.header_row() {
            tbl.set("header_row", row).map_err(Error::lua)?;
        } else {
            tbl.set("header_row", Value::Nil).map_err(Error::lua)?;
        }
        tbl.set("current_col", table_state.current_col())
            .map_err(Error::lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>(tbl));
        self.finish_lua_hook_call("on_table_mode_enter", result, |_| Ok(()))
    }

    pub fn hook_on_table_mode_exit(&mut self) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_table_mode_exit else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>(()));
        self.finish_lua_hook_call("on_table_mode_exit", result, |_| Ok(()))
    }

    pub fn hook_on_clipboard_change(&mut self, op: &str) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_clipboard_change else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let meta = lua.create_table().map_err(Error::lua)?;
        meta.set("op", op).map_err(Error::lua)?;
        meta.set("index", self.clipboard.index())
            .map_err(Error::lua)?;
        meta.set("size", self.clipboard.size())
            .map_err(Error::lua)?;
        let entry = match self.clipboard.get() {
            Some(value) => Value::String(lua.create_string(value).map_err(Error::lua)?),
            None => Value::Nil,
        };
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>((entry, meta)));
        self.finish_lua_hook_call("on_clipboard_change", result, |_| Ok(()))
    }

    pub fn hook_on_key_unhandled(&mut self, key: Option<&str>, mode: InputMode) -> Result<bool> {
        let Some(key_ref) = &self.lua_hooks.on_key_unhandled else {
            return Ok(false);
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(false);
        };
        let func: Function = lua.registry_value(key_ref).map_err(Error::lua)?;
        let key_value = match key {
            Some(value) => Value::String(lua.create_string(value).map_err(Error::lua)?),
            None => Value::Nil,
        };
        let result = crate::lua::enter(&lua, self, || func.call((key_value, mode.as_str())));
        let result: Value =
            self.finish_lua_hook_call("on_key_unhandled", result, |_| Ok(Value::Boolean(false)))?;
        Ok(matches!(result, Value::Boolean(true)))
    }

    pub fn hook_on_live_read(
        &mut self,
        text: &str,
        cursor_moves: usize,
        scrolled: bool,
    ) -> Result<Option<String>> {
        self.hook_on_live_read_cow(text, cursor_moves, scrolled)
            .map(|filtered| filtered.map(Cow::into_owned))
    }

    pub(crate) fn hook_on_live_read_cow<'a>(
        &mut self,
        text: &'a str,
        cursor_moves: usize,
        scrolled: bool,
    ) -> Result<Option<Cow<'a, str>>> {
        let Some(key) = &self.lua_hooks.on_live_read else {
            return Ok(Some(Cow::Borrowed(text)));
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(Some(Cow::Borrowed(text)));
        };
        let meta = lua.create_table().map_err(Error::lua)?;
        meta.set("cursor_moves", cursor_moves).map_err(Error::lua)?;
        meta.set("scrolled", scrolled).map_err(Error::lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call((text, meta)));
        let result: Value = self.finish_lua_hook_call("on_live_read", result, |lua| {
            lua.create_string(text).map(Value::String)
        })?;
        match result {
            Value::Nil | Value::Boolean(false) => Ok(None),
            Value::String(value) => match value.to_str() {
                Ok(value) => {
                    if &*value == text {
                        Ok(Some(Cow::Borrowed(text)))
                    } else {
                        Ok(Some(Cow::Owned(value.to_owned())))
                    }
                }
                Err(error) => self.finish_lua_hook_call("on_live_read", Err(error), |_| {
                    Ok(Some(Cow::Borrowed(text)))
                }),
            },
            _ => self.finish_lua_hook_call(
                "on_live_read",
                Err(mlua::Error::runtime(
                    Error::InvalidLiveReadResult.to_string(),
                )),
                |_| Ok(Some(Cow::Borrowed(text))),
            ),
        }
    }

    pub(super) fn call_hook_on_speech_start(&mut self, text: &str, interrupt: bool) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_speech_start else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let meta = lua.create_table().map_err(Error::lua)?;
        meta.set("interrupt", interrupt).map_err(Error::lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>((text, meta)));
        self.finish_lua_hook_call("on_speech_start", result, |_| Ok(()))
    }

    pub(super) fn call_hook_on_speech_end(
        &mut self,
        text: &str,
        interrupt: bool,
        ok: bool,
    ) -> Result<()> {
        let Some(key) = &self.lua_hooks.on_speech_end else {
            return Ok(());
        };
        let Some(lua) = self.lua_ctx.clone() else {
            return Ok(());
        };
        let meta = lua.create_table().map_err(Error::lua)?;
        meta.set("interrupt", interrupt).map_err(Error::lua)?;
        meta.set("ok", ok).map_err(Error::lua)?;
        let func: Function = lua.registry_value(key).map_err(Error::lua)?;
        let result = crate::lua::enter(&lua, self, || func.call::<()>((text, meta)));
        self.finish_lua_hook_call("on_speech_end", result, |_| Ok(()))
    }

    /// A callback error is recoverable only once the callback can no longer
    /// run again while its error overlay is being presented. Registry access
    /// and Lua-context failures remain fatal because they indicate that the
    /// configuration generation itself is no longer trustworthy.
    fn finish_lua_hook_call<T, F>(
        &mut self,
        name: &'static str,
        result: mlua::Result<T>,
        fallback: F,
    ) -> Result<T>
    where
        F: FnOnce(&Lua) -> mlua::Result<T>,
    {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                let lua = self
                    .lua_ctx
                    .as_ref()
                    .cloned()
                    .ok_or(Error::InvalidLuaHookContext)?;
                let slot = self
                    .lua_hooks
                    .slot_mut(name)
                    .ok_or_else(|| Error::UnknownHook(name.to_owned()))?;
                if let Some(key) = slot.take() {
                    lua.remove_registry_value(key).map_err(Error::lua)?;
                }
                let fallback = fallback(&lua).map_err(Error::lua)?;
                self.report_runtime_error("Lua hook failed", name, format!("{name}: {error}"));
                Ok(fallback)
            }
        }
    }

    fn ensure_lua_hook_context(&self, lua: &Lua) -> Result<()> {
        let Some(weak_ctx) = self.lua_ctx_weak.as_ref() else {
            return Err(Error::InvalidLuaHookContext);
        };
        if *weak_ctx != lua.weak() {
            return Err(Error::InvalidLuaHookContext);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct LuaHooks {
    on_startup: Option<RegistryKey>,
    on_reload: Option<RegistryKey>,
    on_shutdown: Option<RegistryKey>,
    on_screen_update: Option<RegistryKey>,
    on_live_read: Option<RegistryKey>,
    on_review_cursor_move: Option<RegistryKey>,
    on_mode_change: Option<RegistryKey>,
    on_table_mode_enter: Option<RegistryKey>,
    on_table_mode_exit: Option<RegistryKey>,
    on_clipboard_change: Option<RegistryKey>,
    on_speech_start: Option<RegistryKey>,
    on_speech_end: Option<RegistryKey>,
    on_key_unhandled: Option<RegistryKey>,
    on_error: Option<RegistryKey>,
}

impl LuaHooks {
    fn slot_mut(&mut self, name: &str) -> Option<&mut Option<RegistryKey>> {
        match name {
            "on_startup" => Some(&mut self.on_startup),
            "on_reload" => Some(&mut self.on_reload),
            "on_shutdown" => Some(&mut self.on_shutdown),
            "on_screen_update" => Some(&mut self.on_screen_update),
            "on_live_read" => Some(&mut self.on_live_read),
            "on_review_cursor_move" => Some(&mut self.on_review_cursor_move),
            "on_mode_change" => Some(&mut self.on_mode_change),
            "on_table_mode_enter" => Some(&mut self.on_table_mode_enter),
            "on_table_mode_exit" => Some(&mut self.on_table_mode_exit),
            "on_clipboard_change" => Some(&mut self.on_clipboard_change),
            "on_speech_start" => Some(&mut self.on_speech_start),
            "on_speech_end" => Some(&mut self.on_speech_end),
            "on_key_unhandled" => Some(&mut self.on_key_unhandled),
            "on_error" => Some(&mut self.on_error),
            _ => None,
        }
    }

    fn slot(&self, name: &str) -> Option<&Option<RegistryKey>> {
        match name {
            "on_startup" => Some(&self.on_startup),
            "on_reload" => Some(&self.on_reload),
            "on_shutdown" => Some(&self.on_shutdown),
            "on_screen_update" => Some(&self.on_screen_update),
            "on_live_read" => Some(&self.on_live_read),
            "on_review_cursor_move" => Some(&self.on_review_cursor_move),
            "on_mode_change" => Some(&self.on_mode_change),
            "on_table_mode_enter" => Some(&self.on_table_mode_enter),
            "on_table_mode_exit" => Some(&self.on_table_mode_exit),
            "on_clipboard_change" => Some(&self.on_clipboard_change),
            "on_speech_start" => Some(&self.on_speech_start),
            "on_speech_end" => Some(&self.on_speech_end),
            "on_key_unhandled" => Some(&self.on_key_unhandled),
            "on_error" => Some(&self.on_error),
            _ => None,
        }
    }
}
