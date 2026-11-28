-- Layers: paint attached to windows (design/layers.md), to check it on a real desktop.
--
-- The showcase opens:
--   * an image popup (the pack's first image, if it has one) with spawn-time layers: a tint, a
--     speech bubble near its top-left, and an outlined caption at the bottom that changes every
--     two seconds. Two overlapping squares swap their z_index every three seconds, and a stamp
--     pulses with chained fades. A sticker (an image layer of a second picture) slides back and
--     forth with chained moves, and every four seconds a small copy of the picture is added at
--     runtime, fades in, slides off the right edge unclamped, and removes itself. Positions are in
--     the image's own pixels, so the composition looks the same however large the popup is shown.
--   * a text popup and a dialog, each with a badge layer, since layers work on every window type.
--     The text popup also has a faint image layer over it, cropped to cover it.
--   * a second image popup of the same image at twice the size: its layers should scale with it.
--
-- The "Crowd" option replaces all that with that many image popups, each with a caption and a
-- tint, for measuring the cost of layers across many windows.

local config = lewdware.config

---@cast config { crowd: integer }

local image = lewdware.media.random_image()
local sticker_image = lewdware.media.random_image() or image

local CAPTIONS = { "Good.", "Obey.", "Keep looking.", "A much longer caption that has to wrap onto a second line" }

local function caption_layer(text)
	return {
		type = "text",
		id = "caption",
		text = text,
		x = { percent = 50 },
		y = { percent = 96 },
		anchor = "bottom-center",
		width = { percent = 90 },
		font = "display",
		font_size = { percent = 9 },
		color = "#ffffff",
		outline_color = "#000000",
		outline_width = 3,
	}
end

local function crowd(count)
	if image == nil then
		print("The crowd needs a pack with images.")
		return
	end
	for i = 1, count do
		lewdware.popup.image(image, {
			scale = 0.5,
			title = "#" .. i,
			layers = {
				{ type = "rect", color = "#ff00ff30" },
				caption_layer(CAPTIONS[(i % #CAPTIONS) + 1]),
			},
		})
	end
end

local function showcase()
	if image ~= nil then
		local w, h = image.width, image.height
		local window = lewdware.popup.image(image, {
			title = "Layers (image space " .. w .. " x " .. h .. ")",
			x = 40,
			y = 40,
			layers = {
				{ type = "rect", color = "#3050d020" },
				{
					type = "text",
					text = "Speech bubble",
					x = w * 0.05,
					y = h * 0.05,
					width = w * 0.4,
					background_color = "#ffffffe8",
					corner_radius = h * 0.02,
					font_size = { percent = 5 },
					color = "#202020",
					align = "left",
				},
				caption_layer(CAPTIONS[1]),
				{
					type = "rect", id = "red", color = "#d03030", outline_color = "#000000",
					x = w * 0.6, y = h * 0.25, width = w * 0.2, height = w * 0.2,
				},
				{
					type = "rect", id = "blue", color = "#3050d0", outline_color = "#000000",
					x = w * 0.7, y = h * 0.3, width = w * 0.2, height = w * 0.2, corner_radius = w * 0.03,
				},
				{
					type = "text", id = "stamp", text = "APPROVED", font = "display",
					font_size = { percent = 8 }, color = "#20a040", outline_color = "#ffffff",
					x = w * 0.25, y = h * 0.5, anchor = "center",
				},
			},
		})

		local caption_index = 1
		lewdware.every(2000, function()
			caption_index = caption_index % #CAPTIONS + 1
			local caption = window:layer("caption")
			if caption then caption:update{ text = CAPTIONS[caption_index] } end
		end)

		local red_on_top = false
		lewdware.every(3000, function()
			red_on_top = not red_on_top
			local red, blue = window:layer("red"), window:layer("blue")
			if red and blue then
				red:set_z_index(red_on_top and 1 or 0)
				blue:set_z_index(red_on_top and 0 or 1)
			end
		end)

		-- A pulse made of fades, each started from the last one's callback.
		local function pulse(opacity)
			local stamp = window:layer("stamp")
			if stamp then
				stamp:fade({ opacity = opacity, duration = 700, easing = "ease-in-out" }, function()
					pulse(opacity == 1 and 0.15 or 1)
				end)
			end
		end
		pulse(0.15)

		-- An image layer of another picture, sliding between the right and left edges.
		local sticker = window:add_layer{
			type = "image", image = sticker_image, width = w * 0.3, fit = "contain",
			x = w * 0.97, y = h * 0.6, anchor = "top-right",
		}
		local function slide(to_left)
			sticker:move({
				x = to_left and w * 0.03 or w * 0.97,
				anchor = to_left and "top-left" or "top-right",
				duration = 2000,
				easing = "ease-in-out",
			}, function() slide(not to_left) end)
		end
		slide(true)

		-- A picture slammed on at runtime: it loads, fades in, slides off the edge, and goes.
		lewdware.every(4000, function()
			local slam = window:add_layer{
				type = "image", image = image, width = w * 0.25, opacity = 0, z_index = 5,
				x = { percent = 50 }, y = { percent = 40 }, anchor = "center",
			}
			slam:fade({ opacity = 1, duration = 300 }, function()
				slam:move({ x = w * 1.2, duration = 900, easing = "ease-in", clamp = false }, function()
					slam:remove()
				end)
			end)
		end)

		-- The same composition at twice the size: everything should scale with the image.
		lewdware.popup.image(image, {
			title = "Same layers, scaled",
			scale = 2,
			x = { percent = 100 },
			y = 40,
			anchor = "top-right",
			layers = {
				{ type = "rect", color = "#3050d020" },
				caption_layer("Scaled with the image"),
			},
		})
	else
		print("This pack has no images; showing the text and dialog windows only.")
	end

	local text = lewdware.popup.text("A text popup", {
		x = 40,
		y = { percent = 70 },
		background_color = "#202020",
		color = "#ffffff",
	})
	if sticker_image then
		text:add_layer{ type = "image", image = sticker_image, fit = "cover", opacity = 0.25 }
	end
	text:add_layer{
		type = "text", text = "NEW", font_size = 14, color = "#ffffff", background_color = "#d03030",
		corner_radius = 4, x = { percent = 100 }, y = 0, anchor = "top-right",
	}

	local dialog = lewdware.popup.dialog{
		x = { percent = 50 },
		y = { percent = 70 },
		title = "A dialog",
		elements = {
			{ type = "text", text = "Layers sit over the widgets, and never block clicks." },
			{ type = "buttons", options = { { id = "close", label = "Close" } } },
		},
		layers = {
			{
				type = "rect", color = "#ffd00040", outline_color = "#d0a000",
				x = { percent = 5 }, y = { percent = 10 }, width = { percent = 30 },
				height = { percent = 80 }, corner_radius = 8,
			},
		},
	}
	dialog:on_select(function(id)
		if id == "close" then dialog:close() end
	end)
end

if config.crowd > 0 then
	crowd(config.crowd)
else
	showcase()
end
