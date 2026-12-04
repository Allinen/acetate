-- Lyrics count as synced only when a line has an LRC time, `[01:23.45] text`, read as the
-- apps read one (`model::looks_synced`, which decides for lyrics written from now on).
-- Before, any line starting with "[" and a digit counted, so plain lyrics with a line like
-- `[2x]` or `[1st verse]` were marked synced: the apps looked for times in them and found
-- none, and downloaded files didn't get them in their tags.
--
-- The same rule for the lyrics stored already: a line's times come first, after any
-- `[offset:…]` or `[lang:…]` tags, and a time is mm:ss, mm:ss.xx or mm:ss.xxx, spaces
-- around the numbers allowed. Only rows whose value changes are written, so only their
-- tracks are sent again in catalog deltas (the `lyrics_log_change` trigger logs them).

UPDATE lyrics
SET is_synced = NOT is_synced
WHERE is_synced <> (body ~ '(?n)^[ \t]*(\[(offset|lang):[^]]*\])*\[[ \t]*[+-]?[0-9]+[ \t]*:[ \t]*[+-]?[0-9]+[ \t]*([.:][0-9]+)?\]');
