# Listening

The desktop app's left sidebar has six sections, each on a number key:

| Key | Section | |
|---|---|---|
| `1` | Albums | |
| `2` | Artists | also leads to collectives and groupings |
| `3` | Tracks | every track in the library |
| `4` | Now playing | lyrics (synced when available), visualizer. Videos not available yet |
| `5` | Queue | |
| `6` | Review | for fixing the library: see [Review](review.md) |

Below the sections are your playlists, with **Liked songs** (your starred tracks) first.
Settings is `Ctrl+,`. It has tabs (Sound, This computer, Appearance, Account, and for admins Server and Mirror, then General); `h`/`l` or the arrows move between them.

**Theme** (Settings → Appearance, on the desktop and the phone) changes the colors of the whole app. Pick a built-in one (Amber, Ocean, Forest, Rose, Paper, High contrast), or press *New theme from this one* to make your own: a copy of the theme in use whose colors you change one by one, and can name or delete. The change shows as you make it.

## The command palette

`Ctrl+K`, from anywhere. Type to find any artist, album, track, playlist or command: letters
in order, words anywhere. `Enter` opens it (a track: plays it, then the rest of its album),
`Shift+Enter` plays it (a track: opens its album).

The line is a [commandline](searching.md): `artist:`, `album:`, `year:`, `status:` and the other
search keys filter. `go:` lists the pages (`go:albums`, `go:queue`) and `do:` the other commands
(`do:pause`, `do:shuffle`); each command shows its `go:`/`do:` form under its name. With nothing
typed, the keys are listed too. `Tab` writes the highlighted key or command in full (on anything
else it moves down), `Enter` on a key writes it and lets you keep typing. `Esc`, or `Backspace` on an
empty line, closes the palette.

## Playing

- `Space` play/pause, `Ctrl+←`/`Ctrl+→` previous/next, `Shift+←`/`Shift+→` seek 10 s.
- `r` loops the current track, `z` shuffles, `m` mutes, `9`/`0` volume.
- With shuffle on, a Play button starts at a random track of the list; double-clicking a row still starts there.
- When a list ends it starts over, but a single track played on its own stops after it. Shuffled,
  every track plays once per round, and each new round gets a new order that never starts with
  the track that just ended. All of this can be changed in **Settings → Sound → Play order**
  (start over always, or stop; shuffle fully at random, where a track can come up twice before
  another comes once; keep the same shuffled order every round). It's kept per device.
- `Shift+S` stars what's playing, and `+`/`−` change its rating by half a star. In a list, `s` stars the selected track.
- `q` queues the selected track at the end; `Shift+Q` queues it first.
- `p` adds to a playlist (typing a new name offers to create it); `Shift+P` takes it out of one
  (a list of your playlists that have it to choose from).
- Playback is gapless. Plays are counted.

## Lists

All lists work the same way: arrows or `h j k l` to move, `Enter` to open or play from
here, `i` for a track's page, and `/` to [filter](searching.md) the list.

In a track list, mark several tracks to do something to all of them: `x` or `Ctrl+click`
marks one, `Shift+click` (or `Shift+↑`/`↓`) marks everything from the track the cursor is on,
`Ctrl+A` marks all shown, `Esc` clears. While tracks are marked, `s` stars them all (or
unstars them, if all were starred), `p` adds them to a playlist, and `q` queues them (`Shift+Q`: first). With the `edit_metadata` permission, `Ctrl+E` edits them
together; [edit mode](editing/README.md) adds merging and the other editing tools.

## Playlists

Make one from the `+` in the sidebar, or with `p` on anything. Inside a playlist:
`Delete` or `Shift+P` takes a track out (all the marked tracks, if any are marked). A track taken out stays on the page, faded,
until you open it again, so you see what went; `p` on it puts it back where it was.
`Ctrl+↑`/`Ctrl+↓` reorders manual entries, `F2` renames. On Liked songs, `Shift+P` unstars the same way
(faded, `p` or `s` stars it again). Deleted playlists go
to the [trash](library/storage.md) and can be restored.

**Smart and hybrid playlists** (desktop): click **Rules…** on any playlist you own to add
`Include (OR)` rules (which add tracks matching a [search query](searching.md)) and
`Exclude (EXCEPT)` rules (which remove matching tracks from the whole playlist). A playlist
with only rules is a smart playlist; combining manual entries with rules makes a hybrid
playlist. Click **Sort…** to save a default sort order (`year desc`, `random`, `starred`,
`rating`, `plays`, …); when sorted randomly, **Reshuffle** picks a new order.

## Quality and downloads

With the `download_original` permission, you stream the original files. Without it you stream
a transcoded copy (Opus, 128 kbps by default; other bitrates if the admin lists them: `?kbps=64` on the stream, `GET /api/qualities` says which), made the first time anyone plays the track
(a few seconds, then it's kept). A copy has none of the original's tags or cover. Videos
aren't transcoded.

**Streaming quality** (desktop Settings → Sound) lets you pick one
of the server's copy qualities (for less to download), or Automatic. It applies from the next
track you play. The queue's next track is fetched again at the new quality.

**Equalizer** (desktop Settings → Sound; Android Settings): ten bands, an octave apart (31 Hz to 16 kHz),
±12 dB each; double-click a band to flatten it. It's heard at once, applies to everything
played, and is remembered. To keep a boost from clipping, the whole sound is lowered by the
largest boost (the settings say by how much).

**Loudness normalization** (desktop Settings → Sound): balances track volume to a target
loudness (`-23` to `-11 LUFS`, default `-18 LUFS`, ReplayGain 2.0) with peak limiting to avoid
clipping. Toggle it from Settings → Sound, the **ReplayGain** chip on Now playing, or
`do:loudness` in the command palette.

`GET /api/tracks/{id}/download` (needs `download_original`; the apps don't have a button for it yet) gives the original
file with the library's *current* title, artists, album, track and disc number, date, genres,
lyrics and main cover written into its tags. The stored file is never changed: the tags go
into a copy. Add `?tags=false` to the address to get the stored bytes untouched.

## Lyrics and videos

Tracks can have lyrics, synced or plain, shown on Now playing. Music videos are *extras*
linked to a track, and play in the app. Both are added in [edit mode](editing/README.md).

**Lyrics timing** (Settings → Sound) delays synced lyrics by how long the sound takes to reach your
ears (`0–2000 ms`), with one setting for Bluetooth and one for everything else, and a
**Calibrate…** tool that plays a four-beat phrase to tap along to; the delay counts when timing
lyrics in `Sync…` too. On the desktop, switch between the two with the **Bluetooth** chip on Now
playing, a track's synced lyrics or `Sync…`, in Settings → Sound, or with `do:bluetooth` in the
command palette (on Android it switches by itself when a Bluetooth headset connects).

## Working offline

The app keeps the whole library's metadata on your computer, so browsing and searching
don't touch the server. `F5` checks the library for changes (this also happens
automatically). Without the server, what's on your computer still plays, and stars, ratings,
plays and playlist additions wait to be sent: see [Offline](offline.md).
