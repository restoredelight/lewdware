-- Z-index: overlapping windows with different `z_index` values, to check stacking on a real
-- desktop. Each window's title says its letter and z_index; the expected order, bottom to top,
-- is printed in the first window and updated as things change.
--
-- The script (on by default) mirrors the stacking probe used on the VMs (2026-11-22):
--   0 s   A(2) B(0) C(1) D(0)    expect bottom → top: B D C A
--   6 s   B → 3                  expect D C A B
--   12 s  A → -1                 expect A D C B
--   18 s  spawn E(1)             expect A D C E B
-- Then click windows: a click may lift a window above its equals, never above a higher z_index.
-- Each window also has buttons to move its own z_index up or down.
--
-- The "Crowd" option replaces all that with that many small grey windows at random places, with
-- z_index 0 up to "Crowd z-index levels" - 1 (darker = higher). Clicking around them checks that
-- no lighter window ever shows above a darker one, even for a moment.
--
-- Uses no media, so it runs against any pack.

local config = lewdware.config

---@cast config { scripted: boolean, crowd: integer, crowd_levels: integer }

local COLORS = {
	A = "#d03030",
	B = "#30a040",
	C = "#3050d0",
	D = "#e0c020",
	E = "#c040c0",
}

---@type { name: string, window: DialogWindow, z: integer, shown_at: integer }[]
local windows = {}
local next_shown = 0

--- The order the engine should be showing, bottom to top: by z_index, then by when each window
--- was last put on top of its group (spawned, set, or clicked).
local function expected()
	local open = {}
	for _, entry in ipairs(windows) do
		if not entry.window.closed then table.insert(open, entry) end
	end
	table.sort(open, function(a, b)
		if a.z ~= b.z then return a.z < b.z end
		return a.shown_at < b.shown_at
	end)
	local names = {}
	for _, entry in ipairs(open) do table.insert(names, entry.name .. "(" .. entry.z .. ")") end
	return table.concat(names, " ")
end

local function bump(entry)
	next_shown = next_shown + 1
	entry.shown_at = next_shown
end

local function refresh()
	local order = "Expected, bottom to top: " .. expected()
	print(order)
	for _, entry in ipairs(windows) do
		entry.window:set_title(entry.name .. "  z_index = " .. entry.z)
		entry.window:update("order", { text = order })
	end
end

local function set_z(entry, z)
	entry.z = z
	bump(entry)
	entry.window:set_z_index(z)
	refresh()
end

local function spawn(name, z)
	local index = string.byte(name) - string.byte("A")
	local window = lewdware.popup.dialog({
		x = 120 + index * 90,
		y = 100 + index * 70,
		width = 340,
		height = 200,
		z_index = z,
		title = name .. "  z_index = " .. z,
		background_color = COLORS[name],
		monitor = lewdware.monitors.primary(),
		elements = {
			{ type = "text", id = "order", text = "" },
			{
				type = "buttons",
				options = {
					{ id = "up", label = "z + 1" },
					{ id = "down", label = "z - 1" },
				},
			},
		},
	})
	local entry = { name = name, window = window, z = z, shown_at = 0 }
	bump(entry)
	table.insert(windows, entry)

	window:on_select(function(id)
		if id == "up" then set_z(entry, entry.z + 1) end
		if id == "down" then set_z(entry, entry.z - 1) end
	end)
	-- A click lifts a window above its equals (see PopupOpts.z_index).
	window:on_click(function()
		bump(entry)
		refresh()
	end)
	window:on_close(refresh)
	refresh()
	return entry
end

local CROWD_GREYS = { "#e0e0e0", "#b0b0b0", "#808080", "#505050", "#202020" }

for i = 1, config.crowd do
	local z = (i - 1) % config.crowd_levels
	local window = lewdware.popup.dialog({
		x = math.random(20, 1000),
		y = math.random(20, 560),
		width = 220,
		height = 130,
		z_index = z,
		title = "#" .. i .. "  z_index = " .. z,
		background_color = CROWD_GREYS[z + 1],
		-- Random clicks over the crowd shouldn't close any of it.
		closeable = false,
		monitor = lewdware.monitors.primary(),
		elements = { { type = "text", text = "z_index " .. z } },
	})
	window:on_click(function() end)
end

if config.crowd > 0 then return end

local a = spawn("A", 2)
local b = spawn("B", 0)
spawn("C", 1)
spawn("D", 0)

if config.scripted then
	lewdware.after(6000, function() set_z(b, 3) end)
	lewdware.after(12000, function() set_z(a, -1) end)
	lewdware.after(18000, function() spawn("E", 1) end)
end
