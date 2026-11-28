-- The text the infection shows. Each message is a dialog: `icon` picks the picture and the sound,
-- `min` is how far into the infection (0 to 1) it may first appear, and each button names an action
-- that main.lua knows how to do:
--   close     close the box
--   multiply  close it, and open two more in its place
--   spawn     close it, and open another
--   again     close it, and open the very same one somewhere else
--   dodge     run away from the mouse a few times before letting itself be closed
--   confirm   ask "are you sure?", more and more insistently
--   details   open a box of "details"

local M = {}

local OK = { { label = "OK", action = "close" } }

M.errors = {
	{ title = "Error", icon = "error", text = "Task failed successfully." },
	{ title = "Warning", icon = "warning", text = "Keyboard not found.\nPress F1 to continue." },
	{ title = "Error", icon = "error", text = "Not enough memory to display this error message." },
	{
		title = "User Account Control", icon = "question",
		text = "Do you want to allow virus.exe to make changes to your computer?",
		buttons = { { label = "Yes", action = "multiply" }, { label = "Yes, but nicely", action = "multiply" } },
	},
	{ title = "Information", icon = "info", text = "Your files have been backed up.\nTo somewhere. We're not sure where." },
	{
		title = "Fatal Error", icon = "error",
		text = "An error occurred while displaying the previous error.",
		buttons = { { label = "OK", action = "spawn" } },
	},
	{
		title = "Warning", icon = "warning",
		text = "Your computer is running low on things.\nClose some things?",
		buttons = { { label = "OK", action = "close" }, { label = "Cancel", action = "multiply" } },
	},
	{
		title = "virus.exe", icon = "info", text = "Hi! I live here now :)",
		buttons = { { label = "OK", action = "close" }, { label = "Evict", action = "dodge" } },
	},
	{
		title = "Error", icon = "error",
		text = "General failure reading drive C:",
		buttons = {
			{ label = "Abort", action = "close" },
			{ label = "Retry", action = "again" },
			{ label = "Fail", action = "close" },
		},
	},
	{
		title = "Critical Stop", icon = "bomb",
		text = "This program has performed an illegal operation and will be prosecuted.",
		buttons = { { label = "Close", action = "close" }, { label = "Details >>", action = "details" } },
	},
	{
		title = "Warning", icon = "warning", text = "Do not press the OK button.",
		buttons = { { label = "OK", action = "multiply" } },
	},
	{ title = "Error", icon = "error", text = "Error: success." },
	{
		title = "Updates", icon = "info",
		text = "Updates are ready!\nInstalling update 1 of 9,999,999.",
		buttons = { { label = "OK", action = "close" }, { label = "Later", action = "dodge" } },
	},
	{ title = "Error", icon = "error", text = "Mouse moved. Restart your computer for the change to take effect." },
	{
		title = "Confirm", icon = "question", text = "Are you sure you want to close this window?",
		buttons = { { label = "Yes", action = "confirm" }, { label = "No", action = "again" } },
	},
	{ title = "Low Disk Space", icon = "warning", text = "Low disk space.\nFreed 3 KB by deleting your homework." },
	{
		title = "Error", icon = "error", text = "Cannot delete file: the file is too comfortable.",
		buttons = { { label = "Retry", action = "again" }, { label = "Cancel", action = "close" } },
	},
	{ title = "Printer", icon = "error", text = "Printer on fire." },
	{ title = "Information", icon = "info", text = "Your PC has been infected with fun.\nNo action is required." },
	{ title = "Error", icon = "error", text = "The clipboard is full. Please empty the clipboard." },
	{ title = "Warning", icon = "warning", text = "Your free trial of reality has expired." },
	{ title = "Error", icon = "error", text = "Window not found.\nUse a door instead?" },
	{ title = "Error", icon = "error", text = "Unexpected error: an error was expected, but did not occur." },
	{
		title = "Error Reporting", icon = "question",
		text = "Would you like to send an error report about this error report?",
		buttons = { { label = "Send", action = "spawn" }, { label = "Don't send", action = "spawn" } },
	},
	{ title = "Calculator", icon = "error", text = "Calculator has stopped working.\n2 + 2 = fish." },
	{ title = "Clock", icon = "warning", text = "The time is now 25:61. Please adjust your schedule." },

	-- Later in the infection, it stops pretending.
	{ min = 0.35, title = "virus.exe", icon = "info", text = "I invited some friends. Hope that's okay!" },
	{ min = 0.35, title = "Error", icon = "error", text = "System32 has left the chat." },
	{
		min = 0.4, title = "virus.exe", icon = "question", text = "Do you want to keep your files?",
		buttons = { { label = "Yes", action = "multiply" }, { label = "No", action = "multiply" } },
	},
	{ min = 0.5, title = "Error", icon = "bomb", text = "Too many errors.\nPlease close some errors to see more errors." },
	{ min = 0.5, title = "Warning", icon = "warning", text = "The Recycle Bin is now recycling you." },
	{
		min = 0.6, title = "ERROR", icon = "error", text = "IT'S FINE. EVERYTHING IS FINE.",
		buttons = { { label = "OK", action = "again" } },
	},
	{ min = 0.6, title = "virus.exe", icon = "info", text = "Your desktop is my desktop now." },
	{ min = 0.7, title = "Fatal Error", icon = "bomb", text = "Fatal error. Even more fatal than usual." },
	{
		min = 0.8, title = "virus.exe", icon = "question", text = "Shall we play a game?",
		buttons = { { label = "Yes", action = "multiply" }, { label = "Yes", action = "multiply" } },
	},
}

for _, msg in ipairs(M.errors) do
	msg.buttons = msg.buttons or OK
	msg.min = msg.min or 0
end

-- What a dodging box says each time it gets away.
M.taunts = { "Nope.", "Too slow!", "Missed me!", "Fine. You win." }

-- What a confirm box asks, in turn.
M.confirms = {
	"Are you sure?",
	"Are you really sure?",
	"Are you absolutely, positively sure?",
	"Okay, but are you SURE sure?",
	"Fine.",
}

M.details = {
	"Details: it was very illegal.",
	"VIRUS caused an invalid page fault in\nmodule FUN.DLL at 0137:BFF9A3D0.\nRegisters: lots.",
	"Exception 0x0000DEAD at address 0xC0FFEE.\nCause: vibes.",
}

-- Progress dialogs: what's "happening" and what it says when done.
M.tasks = {
	{ "Deleting C:\\Users\\You\\Homework...", "Homework deleted. You're welcome." },
	{ "Uploading browser history to the fridge...", "Upload complete. The fridge is disappointed." },
	{ "Encrypting your memes...", "Memes encrypted. They are no longer funny." },
	{ "Defragmenting your vibes...", "Vibes defragmented." },
	{ "Formatting drive C:...", "Format complete. Drive C: is now drive Q:." },
	{ "Downloading more RAM...", "Downloaded 0 KB of RAM. Please try again." },
	{ "Replacing all fonts with Comic Sans...", "Done. You'll get used to it." },
	{ "Teaching the virus to drive...", "The virus has passed its driving test." },
}

M.installer = {
	title = "FreeScreensaver 2000 Setup",
	welcome = "Welcome to FreeScreensaver 2000!\n\nThis wizard will install the best screensaver ever made.\nIt is definitely just a screensaver.",
	installing = "Installing FreeScreensaver 2000...",
	done = "Installation complete!\nEnjoy your new screensaver :)",
}

M.notifications = {
	{ summary = "Threat detected", body = "Trojan.Giggles found in your Documents folder." },
	{ summary = "Threat detected", body = "Worm.Wiggly is spreading. It seems happy." },
	{ summary = "Antivirus", body = "Your antivirus caught the virus. Your antivirus is now unwell." },
	{ summary = "Firewall", body = "Firewall is on fire. This is not what it's for." },
	{ summary = "Security alert", body = "Someone is trying to log in as you. It's you. Probably." },
	{ summary = "Disk check", body = "Bad sectors found: 7. Good sectors found: also 7." },
	{ summary = "virus.exe", body = "Don't mind me." },
}

return M
