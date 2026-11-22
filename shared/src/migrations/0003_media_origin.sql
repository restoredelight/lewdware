-- Where a file came from, for `lw pack sync` (`design/lw-pack.md`, "`sync`"): its path relative
-- to the folder it was added from, `/`-separated. NULL for a file added any other way.
ALTER TABLE media ADD COLUMN origin TEXT;
