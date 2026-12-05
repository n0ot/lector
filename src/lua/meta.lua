local callbacks = ...

-- LuaJIT 2.1 builds without 5.2 compat ignore __pairs in stock pairs(), so
-- wrap global pairs() while leaving next() raw for proxy tables.
local orig_pairs = pairs
local orig_getmetatable = getmetatable
local rawequal = rawequal
local rawget = rawget
local select = select
local type = type
local tbl_lector_symbols_mt
local tbl_lector_symbols

local function resolve_pairs_metamethod(value)
    local value_type = type(value)
    if value_type ~= "table" and value_type ~= "userdata" then
        return nil
    end
    local visible_mt = orig_getmetatable(value)
    if visible_mt == nil then
        return nil
    end
    if rawequal(value, tbl_lector_symbols) and rawequal(visible_mt, tbl_lector_symbols_mt) then
        return rawget(tbl_lector_symbols_mt, "__pairs")
    end
    local metamethod, check_visible_ud_mt = callbacks.get_pairs_metamethod(value)
    if metamethod ~= nil then
        return metamethod
    end
    if check_visible_ud_mt and type(visible_mt) == "table" then
        return rawget(visible_mt, "__pairs")
    end
    return nil
end

local function pairs_with_metamethod(...)
    if select("#", ...) == 0 then
        return orig_pairs()
    end
    local value = ...
    local metamethod = resolve_pairs_metamethod(value)
    if metamethod ~= nil then
        return metamethod(value)
    end
    return orig_pairs(...)
end
pairs = pairs_with_metamethod

local function set_symbol(symbol, replacement_def)
    if type(symbol) ~= "string" then
        error("symbol name must be a string", 2)
    end
    -- replacement_def can be nil to remove a symbol, or a table to set/update it.
    if replacement_def ~= nil and (type(replacement_def) ~= 'table' or #replacement_def < 4) then
        error("replacement_def must be a table {replacement, level, include_original, repeat} or nil to remove", 2)
    end
    callbacks.set_symbol(symbol, replacement_def)
end

local function set_binding(key, binding_def)
    if type(key) ~= "string" then
        error("binding key must be a string", 2)
    end
    if binding_def ~= nil then
        local t = type(binding_def)
        if t ~= "table" and t ~= "string" then
            error("binding value must be a string, table, or nil", 2)
        end
        if t == "table" then
            local help = binding_def.help or binding_def[1]
            local fn = binding_def.fn or binding_def[2]
            if type(help) ~= "string" or type(fn) ~= "function" then
                error("binding table must be {help, fn} or {help=..., fn=...}", 2)
            end
        end
    end
    if callbacks.set_binding == nil then
        error("bindings are not available in this context", 2)
    end
    callbacks.set_binding(key, binding_def)
end

tbl_lector_symbols_mt = {
    __index = function(_, k)
        if type(k) ~= "string" then
            error("symbol name must be a string for indexing", 2)
        end
        return callbacks.get_symbol(k)
    end,
    __newindex = function(_, k, v)
        return set_symbol(k, v)
    end,
    __pairs = function(_)
        return orig_pairs(callbacks.get_symbols_snapshot())
    end,
}
tbl_lector_symbols = setmetatable({}, tbl_lector_symbols_mt)

local tbl_lector_bindings_mt = {
    __index = function(_, k)
        if type(k) ~= "string" then
            error("binding key must be a string for indexing", 2)
        end
        if callbacks.get_binding == nil then
            error("bindings are not available in this context", 2)
        end
        return callbacks.get_binding(k)
    end,
    __newindex = function(_, k, v)
        return set_binding(k, v)
    end,
}
local tbl_lector_bindings = setmetatable({}, tbl_lector_bindings_mt)

local function clipboard_namespace(name, internal)
    local namespace = {}
    return setmetatable(namespace, {
        __index = function(_, k)
            if k == 'text' then
                return callbacks.get_clipboard_text(name)
            elseif internal and k == 'entries' then
                return callbacks.get_clipboard_entries()
            elseif internal and k == 'index' then
                return callbacks.get_clipboard_index()
            end
            error("unknown " .. name .. " clipboard property: " .. tostring(k), 2)
        end,
        __newindex = function(_, k, v)
            if k == 'text' then
                if v == nil then
                    callbacks.clear_clipboard(name)
                elseif type(v) == 'string' then
                    callbacks.set_clipboard_text(name, v)
                else
                    error("clipboard text must be a string or nil", 2)
                end
                return
            elseif internal and k == 'index' then
                if type(v) ~= 'number' or v % 1 ~= 0 then
                    error("internal clipboard index must be an integer", 2)
                end
                callbacks.set_clipboard_index(v)
                return
            end
            error("cannot assign " .. name .. " clipboard property: " .. tostring(k), 2)
        end,
    })
end

local tbl_lector_clipboard_internal = clipboard_namespace('internal', true)
local tbl_lector_clipboard_system = clipboard_namespace('system', false)
local tbl_lector_clipboard = setmetatable({}, {
    __index = function(_, k)
        if k == 'internal' then
            return tbl_lector_clipboard_internal
        elseif k == 'system' then
            return tbl_lector_clipboard_system
        end
        error("unknown clipboard namespace: " .. tostring(k), 2)
    end,
    __newindex = function(_, k, _)
        error("assign clipboard text via lector.clipboard." .. tostring(k) .. ".text", 2)
    end,
})

local tbl_lector_o_speech = setmetatable({}, {
    __index = function(_, k)
        if k ~= 'server' and k ~= 'rate' and k ~= 'pitch' and k ~= 'volume' and k ~= 'voice' and k ~= 'voices' and k ~= 'paragraph_pause_ms' then
            error("unknown speech option: " .. tostring(k), 2)
        end
        return callbacks.get_option('speech.' .. k)
    end,
    __newindex = function(_, k, v)
        if k == 'voices' then
            error("lector.o.speech.voices is read-only", 2)
        elseif k ~= 'server' and k ~= 'rate' and k ~= 'pitch' and k ~= 'volume' and k ~= 'voice' and k ~= 'paragraph_pause_ms' then
            error("unknown speech option: " .. tostring(k), 2)
        end
        callbacks.set_option('speech.' .. k, v)
    end,
})

local tbl_lector_o_clipboard = setmetatable({}, {
    __index = function(_, k)
        if k ~= 'default_register' and k ~= 'system_provider' then
            error("unknown clipboard option: " .. tostring(k), 2)
        end
        return callbacks.get_option('clipboard.' .. k)
    end,
    __newindex = function(_, k, v)
        if k ~= 'default_register' and k ~= 'system_provider' then
            error("unknown clipboard option: " .. tostring(k), 2)
        end
        callbacks.set_option('clipboard.' .. k, v)
    end,
})

local tbl_lector_o_mt = {
    __index = function(_, k)
        if type(k) ~= "string" then
            error("option name must be a string for indexing", 2)
        end
        if k == 'speech' then
            return tbl_lector_o_speech
        elseif k == 'clipboard' then
            return tbl_lector_o_clipboard
        end
        return callbacks.get_option(k)
    end,
    __newindex = function(_, k, v)
        if type(k) ~= "string" then
            error("option name must be a string for assignment", 2)
        end
        if k == 'speech' then
            error("assign individual speech options via lector.o.speech[name] = value", 2)
        elseif k == 'clipboard' then
            error("assign individual clipboard options via lector.o.clipboard[name] = value", 2)
        end
        callbacks.set_option(k, v)
    end,
}
local tbl_lector_o = setmetatable({}, tbl_lector_o_mt)

local function set_hook(name, fn)
    if type(name) ~= "string" then
        error("hook name must be a string", 2)
    end
    if fn ~= nil and type(fn) ~= "function" then
        error("hook value must be a function or nil", 2)
    end
    callbacks.set_hook(name, fn)
end

local tbl_lector_hooks_mt = {
    __index = function(_, k)
        if type(k) ~= "string" then
            error("hook name must be a string for indexing", 2)
        end
        return callbacks.get_hook(k)
    end,
    __newindex = function(_, k, v)
        return set_hook(k, v)
    end,
}
local tbl_lector_hooks = setmetatable({}, tbl_lector_hooks_mt)

-- Event-loop-backed APIs deliberately use coroutines internally. To a script
-- these calls are sequential and blocking; Lector continues servicing the
-- terminal and speech host while the coroutine is suspended.
local function automation_request(kind, fields)
    if not coroutine.isyieldable() then
        error("this Lector API must be called from a Lua key binding", 3)
    end
    fields = fields or {}
    fields.__lector_request = kind
    return coroutine.yield(fields)
end

local view_methods = {}
view_methods.__index = view_methods

function view_methods:line(row)
    if type(row) ~= "number" or row % 1 ~= 0 or row < 0 or row >= self.rows then
        error("view row is outside the visible screen", 2)
    end
    return self.lines[row + 1]
end

function view_methods:top()
    return {row = 0, col = 0}
end

function view_methods:bottom()
    return {row = self.rows - 1, col = self.cols}
end

function view_methods:same_content(other)
    if getmetatable(other) ~= view_methods then
        error("view:same_content requires another Lector view", 2)
    end
    if self.rows ~= other.rows or self.cols ~= other.cols then
        return false
    end
    for row = 1, self.rows do
        if self.lines[row] ~= other.lines[row] or
            self.wrapped[row] ~= other.wrapped[row] then
            return false
        end
    end
    return true
end

local receipt_methods = {}
receipt_methods.__index = receipt_methods

local function wrap_view(view)
    if type(view) ~= "table" then
        error("Lector did not return a view", 3)
    end
    return setmetatable(view, view_methods)
end

function receipt_methods:wait_for_stable_screen()
    if self.waited then
        error("an input receipt can only be waited on once", 2)
    end
    self.waited = true
    local response = automation_request("wait_for_stable_screen", {
        receipt = self.receipt,
    })
    if type(response) ~= "table" or type(response.effects) ~= "table" then
        error("Lector returned an invalid screen response", 2)
    end
    response.view = wrap_view(response.view)
    return response
end

function view_methods:send_keys(keys)
    if type(keys) ~= "string" then
        error("keys must be a string", 2)
    end
    local result = automation_request("send_keys", {
        view = self.token,
        keys = keys,
    })
    if result.error then
        error(result.error, 2)
    end
    return setmetatable(result, receipt_methods)
end

function view_methods:send_text(text)
    if type(text) ~= "string" then
        error("text must be a string", 2)
    end
    local result = automation_request("send_text", {
        view = self.token,
        text = text,
    })
    if result.error then
        error(result.error, 2)
    end
    return setmetatable(result, receipt_methods)
end

local reader_methods = {}
reader_methods.__index = reader_methods

function reader_methods:read(view, first, last)
    if self.closed then
        error("reader is closed", 2)
    end
    if getmetatable(view) ~= view_methods then
        error("reader:read requires a Lector view", 2)
    end
    local result = automation_request("reader_read", {
        reader = self.reader,
        view = view.token,
        first = first,
        last = last,
    })
    if result.error then
        error(result.error, 2)
    end
    return result
end

function reader_methods:close()
    if not self.closed then
        self.closed = true
        automation_request("reader_close", {reader = self.reader})
    end
end

lector.api.view = function()
    return wrap_view(automation_request("current_view"))
end

lector.api.reader = function()
    local result = automation_request("reader_acquire")
    if result.error then
        error(result.error, 2)
    end
    result.closed = false
    return setmetatable(result, reader_methods)
end

local tbl_lector_mt = {
    __index = function(t, k)
        if k == 'config_dir' then
            return callbacks.get_config_dir()
        elseif k == 'o' then
            return tbl_lector_o
        elseif k == 'symbols' then
            return tbl_lector_symbols
        elseif k == 'bindings' then
            return tbl_lector_bindings
        elseif k == 'hooks' then
            return tbl_lector_hooks
        elseif k == 'clipboard' then
            return tbl_lector_clipboard
        else
            return rawget(t, k)
        end
    end,
    __newindex = function(_, k, v)
        if k == "symbols" then
            if type(v) ~= "table" then
                error("lector.symbols must be assigned a table", 2)
            end
            if rawequal(v, tbl_lector_symbols) then
                return
            end

            local entries = v
            local iter, state, init
            local metamethod = resolve_pairs_metamethod(v)
            if metamethod ~= nil then
                entries = {}
                iter, state, init = metamethod(v)
            else
                iter, state, init = orig_pairs(v)
            end

            for symbol, replacement_def in iter, state, init do
                if type(symbol) ~= "string" then
                    error("lector.symbols table keys must be strings. Found key of type: " .. type(symbol), 2)
                end
                if type(replacement_def) ~= 'table' or #replacement_def < 4 then
                    error(
                        "lector.symbols table values must be tables of format {replacement, level, include_original, repeat}. Error at key: '" ..
                        tostring(symbol) .. "'", 2)
                end
                if not rawequal(entries, v) then
                    entries[symbol] = {
                        replacement_def[1],
                        replacement_def[2],
                        replacement_def[3],
                        replacement_def[4],
                    }
                end
            end

            callbacks.replace_symbols(entries)
        elseif k == "bindings" then
            error("assign individual bindings via lector.bindings[key] = value", 2)
        elseif k == "hooks" then
            error("assign individual hooks via lector.hooks[name] = value", 2)
        elseif k == "clipboard" then
            error("assign clipboard contents through the internal or system namespace", 2)
        else
            error("cannot assign to arbitrary keys on the lector table", 2)
        end
    end,
}
setmetatable(lector, tbl_lector_mt)
