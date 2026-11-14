-- Video stress: open a fixed number of looping, muted video popups and hold them, so the
-- engine's steady-state cost of playing video can be measured.
--
-- A development tool, not a shipped mode -- run it with `lw mode dev` from this directory.
--
-- Built for comparing codecs: point it at two packs holding the same clips encoded differently,
-- and the only thing that differs between the runs is the decode (and whether it lands on the
-- GPU). Hence the fixed choices:
--
-- - Muted by default, so audio decode and the audio clock are out of the picture; turn on the
--   `audio` option to measure them too.
-- - Looping, so the load holds steady instead of decaying as clips end.
-- - Videos taken in pack order, cycling, so both packs put the same clip in the same window.
--
-- Then sample the engine's CPU while it runs, e.g.
--
--   pidstat -u -p $(pgrep -f lewdware-engine) 5

local config = lewdware.config

---@cast config { windows: integer, audio: boolean }

local videos = lewdware.media.list_videos()

if #videos == 0 then
	lewdware.popup.text("This pack has no videos to stress with.", {
		x = { percent = 50 },
		y = { percent = 50 },
		anchor = "center",
	})
	return
end

-- Handles are kept for the life of the run, so no window is collected out from under the load.
local windows = {}

for n = 1, config.windows do
	local video = videos[(n - 1) % #videos + 1]
	table.insert(windows, lewdware.popup.video(video, { audio = config.audio, loop = true }))
	print(string.format("video-stress: window %d of %d (%s)", n, config.windows, video.name))
end
