-- Infection: a harmless fake computer virus, made for the "System Error" pack.
--
-- It opens as an innocent screensaver installer. Once that "finishes", an infection level runs from
-- 0 to 1 over the chosen duration, and everything scales with it: how often something happens, and
-- what can happen (error boxes first; then progress bars, wandering viruses, glitches, trails of
-- errors, videos, and a fake antivirus that clears some windows if you type its code). The wallpaper
-- turns at 40% and 75%, a background hum creeps in, a shutdown countdown starts near the end, and at
-- 100% it crashes to a full-screen crash screen.
--
-- Works with other packs too, just less well: it looks media up by the System Error pack's file
-- names and tags, and skips whatever isn't there.

local messages = require("messages")

local config = lewdware.config
---@cast config { duration: number, intensity: string, max_windows: integer, theme: string, intro: boolean, sounds: boolean, volume: number, wallpaper: boolean, notifications: boolean, ending: string }

local THEME = config.theme ~= "user" and config.theme or nil
local SPEED = ({ calm = 0.6, normal = 1, chaotic = 1.8 })[config.intensity] or 1
local TOTAL_SECONDS = math.max(60, config.duration * 60)
local VOLUME = config.sounds and (config.volume or 0.6) or 0

-- ─── Media ──────────────────────────────────────────────────────────────────────

local ICONS = {
	error = lewdware.media.get_image("icon-error.png"),
	warning = lewdware.media.get_image("icon-warning.png"),
	info = lewdware.media.get_image("icon-info.png"),
	question = lewdware.media.get_image("icon-question.png"),
	bomb = lewdware.media.get_image("icon-bomb.png"),
}

local ICON_SOUNDS = {
	error = "chime-error.wav",
	warning = "chime-warning.wav",
	info = "chime-ding.wav",
	question = "chime-question.wav",
	bomb = "critical-stop.wav",
}

-- Dialogs scale an image element up to their full width, so an icon is drawn as a layer instead,
-- over an empty line of text that keeps room for it at the top of the box.
local ICON_SIZE = 40
local SPACER = { type = "text", text = " ", font_size = ICON_SIZE * 0.8 }

-- A progress bar is drawn with rect layers along the top of its box, over an empty line of text
-- that keeps room for it.
local BAR_Y, BAR_H = 12, 20
local BAR_SPACER = { type = "text", text = " ", font_size = BAR_H * 0.8 }

local function icon_layer(name)
	local image = ICONS[name]
	if not image then
		return nil
	end
	return {
		type = "image",
		image = image,
		x = { percent = 50 },
		y = 12,
		anchor = "top-center",
		width = ICON_SIZE,
		height = ICON_SIZE,
	}
end

local function pick(list)
	return list[math.random(#list)]
end

local function lerp(a, b, t)
	return a + (b - a) * t
end

local function play(name, volume, opts)
	if VOLUME <= 0 then
		return nil
	end
	local audio = lewdware.media.get_audio(name)
	if not audio then
		return nil
	end
	opts = opts or {}
	opts.volume = (volume or 1) * VOLUME
	return lewdware.play_audio(audio, opts)
end

-- ─── State ──────────────────────────────────────────────────────────────────────

local elapsed = 0 -- seconds since the infection started
local running = false -- whether the infection is spreading
local level = 0 -- 0 to 1
local next_event = nil ---@type Timer?
local ticker = nil ---@type Interval?
local milestones = {}
local antivirus_open = false
local countdown_open = false
local ambience = nil ---@type AudioHandle?

-- Every window the infection has open, so it can count them, quarantine them and close them all.
local live = {}
local live_count = 0

---@generic W : Window
---@param window W
---@return W
local function track(window)
	if window.closed then
		return window
	end
	live[window.id] = window
	live_count = live_count + 1
	window:on_close(function()
		if live[window.id] then
			live[window.id] = nil
			live_count = live_count - 1
		end
	end)
	return window
end

local function room(n)
	return config.max_windows - live_count >= (n or 1)
end

local function close_all()
	local windows = {}
	for _, window in pairs(live) do
		windows[#windows + 1] = window
	end
	for _, window in ipairs(windows) do
		window:close()
	end
end

-- Popup options shared by every window: the chosen theme, plus whatever the caller adds.
local function opts(extra)
	local o = { theme = THEME }
	for k, v in pairs(extra or {}) do
		o[k] = v
	end
	return o
end

local function random_spot()
	return { percent = math.random(2, 75) }, { percent = math.random(2, 70) }
end

-- ─── Error boxes ────────────────────────────────────────────────────────────────

local spawn_error -- forward declaration

---Open an error box: an icon, some text and a row of buttons.
---@param msg table One of messages.errors (or something shaped like one).
---@param extra? table Extra popup options (position, z_index...).
---@param on_choice? fun(action: string, window: DialogWindow): boolean? Handles a button first;
---  return true to stop the usual action from running.
local function error_box(msg, extra, on_choice)
	local elements = {}
	local icon = icon_layer(msg.icon)
	if icon then
		elements[#elements + 1] = SPACER
	end
	elements[#elements + 1] = { type = "text", id = "text", text = msg.text }
	local buttons = {}
	for i, button in ipairs(msg.buttons) do
		buttons[i] = { id = tostring(i), label = button.label, default = i == 1 }
	end
	elements[#elements + 1] = { type = "buttons", id = "buttons", options = buttons }

	local window = track(lewdware.popup.dialog(opts({
		title = msg.title,
		elements = elements,
		layers = { icon },
		x = extra and extra.x,
		y = extra and extra.y,
		anchor = extra and extra.anchor,
		monitor = extra and extra.monitor,
		z_index = extra and extra.z_index,
	})))

	if not (extra and extra.silent) then
		window:on_spawn(function()
			play(ICON_SOUNDS[msg.icon] or "chime-error.wav", 0.7)
		end)
	end

	local dodges = 0
	window:on_select(function(id)
		local action = msg.buttons[tonumber(id)].action
		if on_choice and on_choice(action, window) then
			return
		end
		if action == "close" then
			window:close()
		elseif action == "multiply" then
			window:close()
			spawn_error()
			spawn_error()
		elseif action == "spawn" then
			window:close()
			spawn_error()
		elseif action == "again" then
			window:close()
			error_box(msg)
		elseif action == "dodge" then
			dodges = dodges + 1
			if dodges >= #messages.taunts then
				window:close()
			else
				local x, y = random_spot()
				window:move({ x = x, y = y, duration = 160, easing = "ease-out" })
				window:update("text", { text = messages.taunts[dodges] })
				play("glitch.wav", 0.6)
			end
		elseif action == "confirm" then
			window:close()
			local depth = (msg.depth or 0) + 1
			local last = depth >= #messages.confirms
			error_box({
				title = "Confirm",
				icon = last and "info" or "question",
				text = messages.confirms[depth],
				depth = depth,
				buttons = last and { { label = "OK", action = "close" } }
					or { { label = "Yes", action = "confirm" }, { label = "No", action = "again" } },
			}, { x = window.x, y = window.y })
		elseif action == "details" then
			error_box({
				title = msg.title,
				icon = "info",
				text = pick(messages.details),
				buttons = { { label = "Close", action = "close" } },
			})
		end
	end)
	return window
end

function spawn_error()
	if not room() then
		return
	end
	local choices = {}
	for _, msg in ipairs(messages.errors) do
		if msg.min <= level then
			choices[#choices + 1] = msg
		end
	end
	error_box(pick(choices))
end

-- ─── Progress bars ──────────────────────────────────────────────────────────────

---A progress box that fills up, cannot really be cancelled, and calls `done` at 100%.
local function progress_box(title, task, done)
	local percent = 0
	local speed = 1
	local window = track(lewdware.popup.dialog(opts({
		title = title,
		elements = {
			BAR_SPACER,
			{ type = "text", id = "task", text = task },
			{ type = "text", id = "percent", text = "0% complete" },
			{ type = "buttons", id = "buttons", options = { { id = "cancel", label = "Cancel" } } },
		},
		layers = {
			{
				type = "rect", x = { percent = 5 }, y = BAR_Y, width = { percent = 90 }, height = BAR_H,
				color = "#ffffff", outline_color = "#808080", outline_width = 2,
			},
			{
				type = "rect", id = "fill", x = { percent = 6 }, y = BAR_Y + 3, width = 1,
				height = BAR_H - 6, color = "#000080",
			},
		},
	})))
	local interval
	interval = lewdware.every(220, function()
		percent = math.min(100, percent + math.random(0, 4) * speed)
		local fill = window:layer("fill")
		if fill then
			fill:update({ width = { percent = math.max(0.1, 88 * percent / 100) } })
		end
		window:update("percent", { text = percent .. "% complete" })
		if percent >= 100 then
			interval:stop()
			window:close()
			if done then
				done()
			end
		end
	end)
	window:on_close(function()
		if not interval.stopped then
			interval:stop()
		end
	end)
	window:on_select(function()
		speed = 3
		window:update("task", { text = "Cancelling... just kidding!" })
		window:update("buttons", { options = { { id = "cancel", label = "Cancel harder" } } })
		play("chime-warning.wav", 0.6)
	end)
	return window
end

local function spawn_progress()
	if not room() then
		return
	end
	local task = pick(messages.tasks)
	play("disk-grind.wav", 0.4)
	progress_box("Please wait", task[1], function()
		error_box({ title = "Done", icon = "info", text = task[2], buttons = { { label = "OK", action = "close" } } })
	end)
end

-- ─── Wandering viruses ──────────────────────────────────────────────────────────

local function wander(window)
	local x, y = random_spot()
	window:move({ x = x, y = y, duration = math.random(1200, 3200), easing = "ease-in-out" }, function()
		wander(window)
	end)
end

local spawn_mascot

---@param name? string Which mascot; random if omitted.
---@param where? table { x, y } to start from.
function spawn_mascot(name, where)
	if not room() then
		return
	end
	name = name
		or pick(level > 0.6 and { "virus.png", "virus-angry.png", "worm.png", "skull.png" }
			or { "virus.png", "worm.png", "floppy.png", "hourglass.png" })
	local image = lewdware.media.get_image(name)
	if not image then
		return
	end
	local x, y = random_spot()
	local window = track(lewdware.popup.image(image, {
		decorations = false,
		scale = lerp(0.5, 0.9, math.random()),
		x = where and where.x or x,
		y = where and where.y or y,
		z_index = 5,
	}))
	wander(window)
	lewdware.after(math.random(15000, 30000), function()
		window:close()
	end)
	window:on_click(function()
		local spot = { x = window.x, y = window.y }
		window:close()
		if (name == "virus.png" or name == "virus-angry.png") and level > 0.5 then
			-- Late on, squashing a virus only makes more of them.
			play("glitch.wav", 0.8)
			spawn_mascot("virus-angry.png", spot)
			spawn_mascot("virus-angry.png", spot)
		else
			play("chime-ding.wav", 0.6)
		end
	end)
end

-- ─── Glitches and videos ────────────────────────────────────────────────────────

local function spawn_glitch()
	if not room() then
		return
	end
	local image = lewdware.media.random_image({ tags = { "glitch" } })
	if not image then
		return
	end
	local window = track(lewdware.popup.image(image, opts({
		scale = lerp(0.6, 1.4, math.random()),
		decorations = math.random() < 0.5,
		title = pick({ "????????", "Error", "C:\\WINDOWS\\???", "Not responding" }),
		click_through = true,
		z_index = 3,
	})))
	window:on_spawn(function()
		play("glitch.wav", 0.8)
	end)
	lewdware.after(math.random(600, 2500), function()
		window:close()
	end)
end

local function spawn_video()
	if not room() then
		return
	end
	local video = lewdware.media.random_video({ tags = { "video" } })
	if not video then
		return
	end
	local window = track(lewdware.popup.video(video, opts({
		title = pick({ "screensaver.scr", "Media Player", "worm.avi", "Not responding" }),
		loop = true,
		volume = 0.25 * VOLUME,
		audio = VOLUME > 0,
	})))
	lewdware.after(math.random(5000, 12000), function()
		window:close()
	end)
end

-- ─── Error trails ───────────────────────────────────────────────────────────────

-- The same error box, drawn again and again along a path, like a window dragged across a
-- desktop that has stopped redrawing.
local function spawn_trail()
	local monitor = lewdware.monitors.primary()
	local count = math.min(math.floor(lerp(8, 30, level)), config.max_windows - live_count)
	if count < 3 then
		return
	end
	local msg = pick({
		{ title = "Error", icon = "error", text = "This program has performed an illegal operation." },
		{ title = "Not responding", icon = "warning", text = "The program is not responding." },
		{ title = "virus.exe", icon = "info", text = "wheeeeeeee" },
	})
	msg.buttons = { { label = "OK", action = "close" } }
	local x = math.random(0, math.floor(monitor.width * 0.4))
	local y = math.random(0, math.floor(monitor.height * 0.25))
	local dx = math.random(18, 36) * (math.random() < 0.5 and -1 or 1)
	local dy = math.random(14, 28)
	if dx < 0 then
		x = monitor.width - x
	end
	for i = 0, count - 1 do
		lewdware.after(i * 55, function()
			if running then
				error_box(msg, {
					monitor = monitor,
					x = x + dx * i,
					y = y + dy * i,
					anchor = dx < 0 and "top-right" or "top-left",
					silent = i % 6 ~= 0,
				})
			end
		end)
	end
end

-- ─── Antivirus ──────────────────────────────────────────────────────────────────

-- The way to fight back: type the code and some windows get "quarantined".
local function quarantine(count, except)
	local victims = {}
	for _, window in pairs(live) do
		if window ~= except then
			victims[#victims + 1] = window
		end
	end
	local closed = 0
	while closed < count and #victims > 0 do
		table.remove(victims, math.random(#victims)):close()
		closed = closed + 1
	end
	return closed
end

local function spawn_antivirus()
	if antivirus_open or not room() then
		return
	end
	antivirus_open = true
	local code = tostring(math.random(1000, 9999))
	local window = track(lewdware.popup.dialog(opts({
		title = "SuperShield Antivirus 3000",
		z_index = 10,
		layers = { icon_layer("warning") },
		elements = {
			SPACER,
			{ type = "text", id = "text", text = "Infection detected!\nType this code to quarantine it:" },
			{ type = "text", id = "code_text", text = code, bold = true, font_size = 22 },
			{ type = "input", id = "code", placeholder = "Code" },
			{
				type = "buttons",
				options = {
					{ id = "quarantine", label = "Quarantine", default = true },
					{ id = "ignore", label = "Ignore" },
				},
			},
		},
	})))
	window:on_spawn(function()
		play("chime-warning.wav", 0.8)
	end)
	window:on_close(function()
		antivirus_open = false
	end)
	window:on_select(function(id, values)
		if id == "ignore" then
			window:close()
			spawn_error()
			spawn_error()
			return
		end
		local typed = (values.code or ""):gsub("%s", "")
		if typed == code then
			local n = quarantine(math.floor(lerp(6, 15, level)), window)
			window:close()
			play("chime-ding.wav", 1)
			error_box({
				title = "SuperShield Antivirus 3000",
				icon = "info",
				text = ("Quarantined %d threats.\n%s remain."):format(n, pick({ "9,999", "Several", "Most", "Uh oh. All of them" })),
				buttons = { { label = "OK", action = "close" } },
			}, { z_index = 10 })
		else
			code = tostring(math.random(1000, 9999))
			window:update("text", { text = "Wrong code! The virus changed it.\nType the new one:" })
			window:update("code_text", { text = code })
			play("critical-stop.wav", 0.6)
		end
	end)
end

-- ─── Notifications ──────────────────────────────────────────────────────────────

local function notify()
	if config.notifications then
		lewdware.show_notification(pick(messages.notifications))
	end
end

-- ─── The infection ──────────────────────────────────────────────────────────────

-- What can happen, and how likely it is at a given level.
local EVENTS = {
	{ spawn_error, function(t) return 10 end },
	{ spawn_progress, function(t) return t > 0.12 and 2.5 or 0 end },
	{ spawn_mascot, function(t) return t > 0.08 and 2 + 3 * t or 0 end },
	{ notify, function(t) return config.notifications and 1.5 or 0 end },
	{ spawn_antivirus, function(t) return t > 0.25 and 1.2 or 0 end },
	{ spawn_glitch, function(t) return t > 0.3 and 2 + 8 * t or 0 end },
	{ spawn_trail, function(t) return t > 0.35 and 1.2 or 0 end },
	{ spawn_video, function(t) return t > 0.45 and 1.5 or 0 end },
}

local function fire_event()
	local total = 0
	local weights = {}
	for i, event in ipairs(EVENTS) do
		weights[i] = event[2](level)
		total = total + weights[i]
	end
	local roll = math.random() * total
	for i, event in ipairs(EVENTS) do
		roll = roll - weights[i]
		if roll <= 0 then
			event[1]()
			return
		end
	end
end

local function schedule()
	-- From one thing every ~7 seconds to several a second.
	local delay = lerp(7000, 450, level ^ 1.2) / SPEED
	delay = delay * lerp(0.6, 1.4, math.random())
	next_event = lewdware.after(math.floor(delay), function()
		if not running then
			return
		end
		fire_event()
		schedule()
	end)
end

local function set_wallpaper(name)
	if not config.wallpaper then
		return
	end
	local image = lewdware.media.get_image(name)
	if image then
		lewdware.wallpaper.set(image, { mode = "crop" })
	end
end

local function set_ambience(name, volume)
	if ambience then
		local old = ambience
		old:fade_volume({ volume = 0, duration = 3000 }, function()
			old:stop()
		end)
	end
	ambience = play(name, 0, { loop = true })
	if ambience then
		ambience:fade_volume({ volume = volume * VOLUME, duration = 5000 })
	end
end

local crash -- forward declaration

local function shutdown_countdown()
	if countdown_open then
		return
	end
	countdown_open = true
	local function text()
		local left = math.max(0, TOTAL_SECONDS - elapsed)
		return ("Your system will shut down in %d seconds.\nPlease save all work.\n\n(You can't.)"):format(left)
	end
	local window = track(lewdware.popup.dialog(opts({
		title = "System Shutdown",
		x = { percent = 50 },
		y = { percent = 40 },
		anchor = "center",
		closeable = false,
		z_index = 20,
		layers = { icon_layer("bomb") },
		elements = {
			SPACER,
			{ type = "text", id = "text", text = text() },
			{ type = "buttons", options = { { id = "cancel", label = "Cancel shutdown" } } },
		},
	})))
	local interval = lewdware.every(1000, function()
		window:update("text", { text = text() })
	end)
	window:on_close(function()
		interval:stop()
	end)
	window:on_select(function()
		window:update("text", { text = "Cancel denied." })
		play("critical-stop.wav", 0.8)
		local x, y = random_spot()
		window:move({ x = x, y = y, duration = 200 })
	end)
end

local function at(fraction, key, fn)
	if level >= fraction and not milestones[key] then
		milestones[key] = true
		fn()
	end
end

local function tick()
	if not running then
		return
	end
	elapsed = elapsed + 1
	level = math.min(1, elapsed / TOTAL_SECONDS)

	at(0.3, "hum", function() set_ambience("hum.wav", 0.35) end)
	at(0.4, "wallpaper1", function()
		set_wallpaper("wallpaper-infected.png")
		play("modem.wav", 0.5)
	end)
	at(0.7, "hum2", function() set_ambience("hum-sick.wav", 0.6) end)
	at(0.75, "wallpaper2", function() set_wallpaper("wallpaper-hex.png") end)

	if config.ending ~= "endless" then
		local warning = math.min(30, TOTAL_SECONDS * 0.15)
		if TOTAL_SECONDS - elapsed <= warning then
			shutdown_countdown()
		end
		if level >= 1 then
			crash()
		end
	end
end

local function start_infection()
	running = true
	elapsed = 0
	level = 0
	milestones = {}
	countdown_open = false
	ticker = lewdware.every(1000, tick)
	spawn_error()
	schedule()
end

local function stop_infection()
	running = false
	if next_event then
		next_event:stop()
	end
	if ticker then
		ticker:stop()
	end
end

-- ─── The installer ──────────────────────────────────────────────────────────────

local function installer()
	local started = false
	local function begin()
		if not started then
			started = true
			lewdware.after(2500, start_infection)
		end
	end
	local install = function()
		local window = progress_box(messages.installer.title, messages.installer.installing, function()
			error_box({
				title = messages.installer.title,
				icon = "info",
				text = messages.installer.done,
				buttons = { { label = "Finish", action = "close" } },
			}):on_close(begin)
		end)
		-- Closing the installer early doesn't save anyone.
		window:on_close(begin)
	end
	error_box({
		title = messages.installer.title,
		icon = "info",
		text = messages.installer.welcome,
		buttons = { { label = "Next >", action = "close" }, { label = "Cancel", action = "close" } },
	}, { x = { percent = 50 }, y = { percent = 45 }, anchor = "center" }, function(action, window)
		window:close()
		return true
	end):on_close(install)
end

-- ─── The crash ──────────────────────────────────────────────────────────────────

local function boot()
	if config.intro then
		installer()
	else
		start_infection()
	end
end

function crash()
	stop_infection()
	close_all()
	if ambience then
		ambience:stop()
		ambience = nil
	end
	play("crash.wav", 1)

	local name = THEME == "fluent" and "crash-modern.png" or "crash-classic.png"
	local image = lewdware.media.get_image(name) or lewdware.media.random_image({ tags = { "screens" } })
	if not image then
		lewdware.exit()
		return
	end

	local screens = {}
	local done = false
	local function continue()
		if done then
			return
		end
		done = true
		for _, screen in ipairs(screens) do
			screen:close()
		end
		if config.ending == "reboot" then
			lewdware.wallpaper.reset()
			lewdware.after(1500, boot)
		else
			lewdware.exit()
		end
	end

	lewdware.after(800, function()
		for _, monitor in ipairs(lewdware.monitors.list()) do
			local screen = lewdware.popup.image(image, {
				monitor = monitor,
				x = 0,
				y = 0,
				width = monitor.width,
				height = monitor.height,
				decorations = false,
				transparent = false,
				z_index = 1000,
				layers = {
					{
						type = "text",
						text = config.ending == "reboot" and "Click anywhere to restart" or "Click anywhere to exit",
						x = { percent = 50 },
						y = { percent = 94 },
						anchor = "bottom-center",
						font = "mono",
						font_size = { percent = 3 },
						color = "#ffffff",
					},
				},
			})
			screen:on_click(continue)
			screens[#screens + 1] = screen
		end
	end)
end

boot()
