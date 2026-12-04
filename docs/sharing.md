# Sharing

There are two kinds of link.

- **`acetate://` link** (`Ctrl+L`): a link to the track, album or artist you're looking at,
  for someone with an account. It's copied at once, with no options. It opens straight in
  their desktop app. The app registers the `acetate://` address with the system on Linux and
  Windows; Settings → General → acetate:// links says whether this app is the one that opens them.
- **Share link** (`Ctrl+Shift+L`, or right-click → Share with `Shift` held): a web link to a
  track or album that *anyone* can open, no account needed. Creating one needs the `share`
  permission. It opens a popup first.

Right-click a track or album for the Share menu.

## Copying a cover

To paste a cover into another app, copy it as an image: right-click a track or album (or any
cover) → *Copy cover*, type *Copy cover* on a track's or album's commandline, or press
`Ctrl+C` while a cover is open in full (click a big cover). What's copied is the original
image, full size, as it was uploaded: it's fetched first (from the mirror, if this computer
keeps one), and a notice says when it's on the clipboard.

## The share popup

It has its own commandline, and the same things by mouse:

| Command | |
|---|---|
| `original:yes` / `original:no` | play the original file, or (the default) a lower-quality copy. Needs `download_original` |
| `quality:64` | the copy's bitrate in kbps, one of the server's (`default` for its usual) |
| `expires:7d` | `never` (the default), `1d`, `7d`, `30d`, or any number of days (`10d`) or weeks (`2w`) |

`original:yes expires:7d` sets both. `Enter` applies what's typed; on an empty line it makes
the link and copies it. `Ctrl+Enter` does both, `Esc` closes.

## What a link plays

By default a share link plays a lower-quality copy (Opus, 128 kbps) with none of the file's
tags or cover, so the link can't be used to collect original files. With **original** the link
plays the original file. If its creator later loses `download_original`, the link goes back
to playing copies. The desktop app's Settings → Account lists the links, says which kind each is and revokes them (`GET /api/shares`, `DELETE /api/shares/{id}` for scripts).

## What someone opening a link sees

The link's page shows the cover, title and artist, a play button, and for an album its track
list (click a track to play it; the album plays on from there). `Space` plays and pauses,
the arrow keys skip 5 seconds. A link that plays copies says their quality (*Opus · 128
kbps*). On a link with **original**, tracks whose file is an og file are marked *OG*; on a
link that plays copies they aren't, as a copy of an og file isn't one.

**Download** saves what the link plays, the copy or the stored file: one file for a track,
named *Artist - Title*, and one `.zip` for an album, its files numbered as on the album (each
track can also be downloaded on its own). The library's title, artists, album, track number
and cover are written into each file's tags. Packing an album takes a moment before the
download starts.
